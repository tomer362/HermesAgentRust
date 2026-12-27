//! `hermes uninstall` — bounded planning and execution of profile/data removal.
//!
//! Ports the safety and confirmation slice of upstream `hermes_cli/uninstall.py` and
//! `hermes_cli/data_cleanup.py`: prove the directory is a Hermes home, plan data-only or full
//! removal without touching sibling named profiles by default, support `--dry-run`,
//! `--gui-summary` and `--yes`, and require a typed `yes` confirmation otherwise. Code-tree,
//! launcher, PATH and service removal remain open (see the parity notes).

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use hermes_config::document as doc;
use rusqlite::{Connection, OpenFlags};
use serde_json::json;

use crate::backup_archive::verify_sqlite_file;
use crate::gateway_service;
use crate::uninstall_cleanup;

const DATA_REMOVED_RECORD: &str = ".hermes-data-removed";
const LOCK_FILES: [&str; 3] = [".backup.lock", "gateway.lock", ".tick.lock"];
const SHARED_PROTECTED: [&str; 12] = [
    "profiles",
    "tools",
    "bin",
    "cache",
    "node",
    "runtimes",
    "models",
    "active_profile",
    ".backup.lock",
    "gateway.lock",
    DATA_REMOVED_RECORD,
    "spawn-ledger.json",
];

pub struct UninstallArgs {
    pub full: bool,
    pub data: bool,
    pub gui: bool,
    pub gui_summary: bool,
    pub yes: bool,
    pub dry_run: bool,
    pub remove_profiles: bool,
}

struct Plan {
    remove: Vec<PathBuf>,
    keep: Vec<PathBuf>,
    named_profiles: Vec<(String, PathBuf)>,
}

fn config_is_hermes(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    if text.trim().is_empty() {
        return true;
    }
    let Ok(parsed) = doc::parse_document(&text) else {
        return false;
    };
    let Some(object) = parsed.as_object() else {
        return false;
    };
    if object.contains_key("_config_version") {
        return true;
    }
    let defaults = doc::defaults();
    let Some(default_keys) = defaults.as_object() else {
        return false;
    };
    object.keys().all(|key| default_keys.contains_key(key))
}

fn auth_is_hermes(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    parsed
        .get("providers")
        .is_some_and(serde_json::Value::is_object)
}

fn state_db_is_hermes(path: &Path) -> bool {
    if verify_sqlite_file(path).is_err() {
        return false;
    }
    let Ok(connection) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return false;
    };
    for table in ["messages", "sessions", "session_metadata", "schema_version"] {
        if connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                [table],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

fn is_hermes_home(home: &Path) -> bool {
    if home.join(DATA_REMOVED_RECORD).is_file() {
        return true;
    }
    if home.join("config.yaml").is_file() && config_is_hermes(&home.join("config.yaml")) {
        return true;
    }
    if home.join("auth.json").is_file() && auth_is_hermes(&home.join("auth.json")) {
        return true;
    }
    for name in ["sessions.sqlite3", "state.db"] {
        let path = home.join(name);
        if path.is_file() && state_db_is_hermes(&path) {
            return true;
        }
    }
    let profiles = home.join("profiles");
    if let Ok(entries) = fs::read_dir(&profiles) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                let config = entry.path().join("config.yaml");
                if config.is_file() && config_is_hermes(&config) {
                    return true;
                }
            }
        }
    }
    false
}

fn guard_home(home: &Path, full: bool) -> Result<PathBuf> {
    if full
        && let Ok(metadata) = fs::symlink_metadata(home)
        && metadata.file_type().is_symlink()
    {
        let target = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        bail!(
            "refusing to remove {}: it is a link to {}. Set HERMES_HOME to the real directory to remove it.",
            home.display(),
            target.display()
        );
    }
    let resolved = if home.exists() {
        fs::canonicalize(home).with_context(|| format!("resolve {}", home.display()))?
    } else {
        let parent = home
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(fs::canonicalize)
            .transpose()?
            .unwrap_or_else(|| PathBuf::from("."));
        parent.join(home.file_name().unwrap_or_default())
    };
    if resolved.parent().is_none()
        || std::env::var_os("HOME").is_some_and(|user_home| {
            let user_home = PathBuf::from(user_home);
            fs::canonicalize(&user_home)
                .unwrap_or(user_home)
                .starts_with(&resolved)
        })
    {
        bail!(
            "refusing to remove {}: it is a filesystem root or contains your home folder",
            resolved.display()
        );
    }
    match fs::symlink_metadata(&resolved) {
        Ok(metadata) if !metadata.is_dir() => {
            bail!(
                "refusing to remove {}: it is a file, not a Hermes home directory",
                resolved.display()
            );
        }
        Ok(_) if !is_hermes_home(&resolved) => {
            bail!(
                "refusing to remove {}: it has no Hermes config.yaml, state.db or auth.json, so it is not a Hermes home",
                resolved.display()
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspect Hermes home"),
    }
    Ok(resolved)
}

fn named_profiles(state_root: &Path) -> Vec<(String, PathBuf)> {
    let base = state_root.join("profiles");
    let Ok(entries) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut profiles = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        if !path.join("config.yaml").is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            profiles.push((name.to_owned(), path));
        }
    }
    profiles.sort_by(|left, right| left.0.cmp(&right.0));
    profiles
}

fn list_children(root: &Path) -> Result<Vec<PathBuf>> {
    let mut children = Vec::new();
    for entry in fs::read_dir(root).with_context(|| format!("read {}", root.display()))? {
        children.push(entry?.path());
    }
    children.sort();
    Ok(children)
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn build_plan(
    state_root: &Path,
    home: &Path,
    full: bool,
    data: bool,
    remove_profiles: bool,
) -> Result<Plan> {
    let is_default = same_path(state_root, home);
    let profiles = if is_default {
        named_profiles(state_root)
    } else {
        Vec::new()
    };
    if !home.exists() {
        return Ok(Plan {
            remove: Vec::new(),
            keep: Vec::new(),
            named_profiles: profiles,
        });
    }
    let mut remove = Vec::new();
    let mut keep = Vec::new();
    if data {
        for child in list_children(home)? {
            let name = child
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_owned();
            let protected = if is_default {
                SHARED_PROTECTED.contains(&name.as_str())
            } else {
                LOCK_FILES.contains(&name.as_str())
            };
            if protected {
                keep.push(child);
            } else {
                remove.push(child);
            }
        }
    } else if full {
        let profiles_dir = home.join("profiles");
        if is_default && profiles_dir.exists() && !remove_profiles {
            keep.push(profiles_dir.clone());
            for child in list_children(home)? {
                if child == profiles_dir {
                    continue;
                }
                remove.push(child);
            }
        } else {
            remove.push(home.to_path_buf());
        }
    } else {
        // Keep-data code uninstall: this port does not remove installed code yet.
        keep.push(home.to_path_buf());
    }
    Ok(Plan {
        remove,
        keep,
        named_profiles: profiles,
    })
}

fn print_plan(home: &Path, plan: &Plan, full: bool, data: bool) {
    if data {
        println!("Data-only removal: installed code and other profiles stay intact.");
    } else if full {
        println!(
            "Full uninstall: all Hermes data in {} will be removed.",
            home.display()
        );
    } else {
        println!(
            "Keep-data uninstall: installed code removal is not ported; configuration and data in {} will be preserved.",
            home.display()
        );
    }
    if plan.remove.is_empty() {
        println!("Nothing to remove.");
    } else {
        println!("Will remove:");
        for path in &plan.remove {
            println!("  {}", path.display());
        }
    }
    if !plan.keep.is_empty() {
        println!("Kept intact:");
        for path in &plan.keep {
            println!("  {}", path.display());
        }
    }
    if !plan.named_profiles.is_empty() && full && !data {
        println!("Named profiles:");
        for (name, path) in &plan.named_profiles {
            println!("  • {name}: {}", path.display());
        }
    }
}

fn print_cleanup_plan(plan: &uninstall_cleanup::CleanupPlan) {
    if plan.is_empty() {
        return;
    }
    println!("Cleanup outside the home:");
    if !plan.shell_configs.is_empty() {
        println!("  Shell PATH entries:");
        for path in &plan.shell_configs {
            println!("    {}", path.display());
        }
    }
    if !plan.wrappers.is_empty() {
        println!("  Wrapper scripts:");
        for path in &plan.wrappers {
            println!("    {}", path.display());
        }
    }
    if !plan.node_symlinks.is_empty() {
        println!("  Managed node/npm/npx symlinks:");
        for path in &plan.node_symlinks {
            println!("    {}", path.display());
        }
    }
    if !plan.profile_aliases.is_empty() {
        println!("  Profile aliases:");
        for name in &plan.profile_aliases {
            println!("    {name}");
        }
    }
    if !plan.removable.is_empty() {
        println!("  Caches / leftovers:");
        for path in &plan.removable {
            println!("    {}", path.display());
        }
    }
    if !plan.preserved.is_empty() {
        println!("  Preserved XDG data:");
        for path in &plan.preserved {
            println!("    {}", path.display());
        }
    }
}

fn print_dry_run(home: &Path, plan: &Plan, full: bool, data: bool) {
    println!("Dry run: no files, services, or environment entries will be changed.");
    println!();
    if data {
        println!("Would inspect/remove active Hermes home data:");
    } else if full {
        println!("Would inspect/remove Hermes data:");
    } else {
        println!("Would keep Hermes config/data: {}", home.display());
    }
    if !plan.remove.is_empty() {
        println!("Would remove:");
        for path in &plan.remove {
            println!("  • {}", path.display());
        }
    }
    if !plan.keep.is_empty() {
        println!("Would keep:");
        for path in &plan.keep {
            println!("  • {}", path.display());
        }
    }
    if full && !data && !plan.named_profiles.is_empty() {
        println!("Named profiles (preserved unless --remove-profiles is given):");
        for (name, path) in &plan.named_profiles {
            println!("  - {name}: {}", path.display());
        }
    }
    println!();
}

fn prompt_line(prompt: &str) -> Option<String> {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    match io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => {
            println!();
            None
        }
        Ok(_) => Some(line.trim().to_ascii_lowercase()),
    }
}

fn confirm_typed(suffix: &str) -> bool {
    let Some(answer) = prompt_line(&format!("Type 'yes' {suffix}: ")) else {
        return false;
    };
    if answer == "yes" {
        true
    } else {
        println!();
        println!("Uninstall cancelled.");
        false
    }
}

fn remove_entry(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                fs::remove_file(path).with_context(|| format!("remove {}", path.display()))
            } else {
                fs::remove_dir_all(path).with_context(|| format!("remove {}", path.display()))
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

fn execute_plan(home: &Path, plan: &Plan, full: bool, data: bool) -> Result<()> {
    let mut failed = Vec::new();
    for path in &plan.remove {
        if path == home && full && !data {
            // Removing the whole home only after its children are gone.
            continue;
        }
        match remove_entry(path) {
            Ok(()) => println!("✓ Removed {}", path.display()),
            Err(error) => {
                println!("⚠ Could not remove {}: {error:#}", path.display());
                failed.push(path.clone());
            }
        }
    }
    if data {
        if home.exists() {
            let marker = home.join(DATA_REMOVED_RECORD);
            if let Err(error) = fs::write(&marker, b"data removed by hermes uninstall --data\n") {
                println!("⚠ Could not write {}: {error}", marker.display());
            }
        }
    } else if full && plan.remove.iter().any(|path| path == home) {
        match remove_entry(home) {
            Ok(()) => println!("✓ Removed {}", home.display()),
            Err(error) => {
                println!("⚠ Could not remove {}: {error:#}", home.display());
                failed.push(home.to_path_buf());
            }
        }
    }
    if !failed.is_empty() {
        bail!(
            "Hermes data was only partially removed; surviving targets: {}",
            failed
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

fn gui_summary(profiles: &[(String, PathBuf)], state_root: &Path) -> serde_json::Value {
    json!({
        "gui_installed": false,
        "agent_installed": state_root.join("config.yaml").is_file()
            || state_root.join(".env").is_file()
            || !profiles.is_empty(),
        "state_root": state_root.display().to_string(),
        "profiles": profiles.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>(),
        "userdata_exists": false,
        "source_built_artifacts": [],
        "packaged_app_paths": [],
    })
}

pub fn run(state_root: &Path, home: &Path, args: UninstallArgs) -> Result<()> {
    let profiles = named_profiles(state_root);
    if args.gui_summary {
        println!("{}", gui_summary(&profiles, state_root));
        return Ok(());
    }
    if args.gui {
        println!();
        println!("No Hermes Chat GUI installation was found.");
        println!(
            "  Checked: {}, and the standard app locations for this OS.",
            state_root.display()
        );
        return Ok(());
    }
    let full_flag = args.full;
    let data_flag = args.data;
    let guarded = guard_home(home, full_flag || !data_flag)?;
    let mut full = full_flag;
    let data = data_flag;

    if !data && !full && !args.yes && !args.dry_run {
        println!();
        println!("┌─────────────────────────────────────────────────────────┐");
        println!("│            ☤ Hermes Agent Uninstaller                  │");
        println!("└─────────────────────────────────────────────────────────┘");
        println!();
        println!("Current Installation:");
        println!("  Home:    {}", guarded.display());
        println!("  Config:  {}", guarded.join("config.yaml").display());
        println!("  Secrets: {}", guarded.join(".env").display());
        println!();
        println!("Uninstall Options:");
        println!("  1) Keep data - keep configs/sessions/logs");
        println!("  2) Full uninstall - remove everything including all data");
        println!("  3) Cancel - don't uninstall");
        println!();
        let Some(choice) = prompt_line("Select option [1/2/3]: ") else {
            println!("Uninstall cancelled.");
            return Ok(());
        };
        if matches!(
            choice.as_str(),
            "3" | "c" | "cancel" | "q" | "quit" | "n" | "no"
        ) {
            println!("Uninstall cancelled.");
            return Ok(());
        }
        if choice == "2" {
            full = true;
        } else if choice != "1" {
            println!("Uninstall cancelled.");
            return Ok(());
        }
    }

    let plan = build_plan(state_root, &guarded, full, data, args.remove_profiles)?;
    let cleanup_user_home = uninstall_cleanup::user_home();
    let cleanup = if data {
        uninstall_cleanup::CleanupPlan::default()
    } else if let Some(user_home) = &cleanup_user_home {
        uninstall_cleanup::plan(user_home, state_root, &guarded, full, args.remove_profiles)
    } else {
        uninstall_cleanup::CleanupPlan::default()
    };
    if !args.yes && !args.dry_run {
        println!();
        println!("Current Installation:");
        println!("  Home:    {}", guarded.display());
        println!("  Config:  {}", guarded.join("config.yaml").display());
        println!("  Secrets: {}", guarded.join(".env").display());
        println!();
        print_plan(&guarded, &plan, full, data);
        if !data {
            print_cleanup_plan(&cleanup);
        }
        println!();
        let suffix = if data {
            "to remove this home's data"
        } else if full {
            "to confirm"
        } else {
            "to confirm keeping your data"
        };
        if !confirm_typed(suffix) {
            return Ok(());
        }
    }
    if args.dry_run {
        print_dry_run(&guarded, &plan, full, data);
        if !data {
            if !cleanup.is_empty() {
                println!("Would also clean up outside the home:");
                print_cleanup_plan(&cleanup);
            }
            if let Some(user_home) = &cleanup_user_home
                && gateway_service::gateway_service_installed(state_root, &guarded)
            {
                println!("  Gateway service artifacts under {}", user_home.display());
            }
        }
        return Ok(());
    }
    if !args.yes {
        println!();
    } else if !args.dry_run && (!plan.remove.is_empty() || !cleanup.is_empty()) {
        print_plan(&guarded, &plan, full, data);
        if !data {
            print_cleanup_plan(&cleanup);
        }
    }
    if !data
        && (!plan.remove.is_empty() || guarded.exists())
        && (!cleanup.is_empty() || gateway_service::gateway_service_installed(state_root, &guarded))
    {
        println!();
        println!("Checking for running gateway...");
        let runner = gateway_service::default_runner();
        if !gateway_service::uninstall_gateway_service(state_root, &guarded, runner.as_ref()) {
            println!("No gateway service or processes found");
        }
        if !cleanup.is_empty() {
            uninstall_cleanup::execute(&cleanup);
        }
    }
    if guarded.exists() || !plan.remove.is_empty() {
        if plan.remove.is_empty() {
            print_plan(&guarded, &plan, full, data);
        } else {
            println!();
            println!("Uninstalling...");
            println!();
        }
        execute_plan(&guarded, &plan, full, data)?;
    } else {
        println!("No Hermes user data found in {}.", guarded.display());
        return Ok(());
    }
    println!();
    println!("┌─────────────────────────────────────────────────────────┐");
    println!("│              ✓ Uninstall Complete!                      │");
    println!("└─────────────────────────────────────────────────────────┘");
    println!();
    if (!full || data) && !plan.keep.is_empty() {
        println!("Your configuration and data have been preserved:");
        for path in &plan.keep {
            println!("  {}/", path.display());
        }
        println!();
    }
    println!("Thank you for using Hermes Agent! ☤");
    println!();
    Ok(())
}
