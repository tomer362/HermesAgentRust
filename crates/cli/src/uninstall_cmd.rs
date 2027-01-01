//! `hermes uninstall` — bounded planning and execution of profile/data/code/GUI removal.
//!
//! Ports the safety, cleanup and confirmation slice of upstream `hermes_cli/uninstall.py`,
//! `hermes_cli/data_cleanup.py` and `hermes_cli/gui_uninstall.py`: prove the directory is a
//! Hermes home, plan data-only or full removal without touching sibling named profiles by default,
//! remove a git checkout (refusing sealed steward trees), legacy runtime trees and desktop GUI
//! artifacts, support `--dry-run`, `--gui`, `--gui-summary`, `--yes`, and require a typed `yes`
//! confirmation otherwise. `--mode gui|lite|full|data` mirrors the non-interactive Python module
//! entrypoint.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use hermes_config::document as doc;
use rusqlite::{Connection, OpenFlags};
use serde_json::json;

use crate::backup_archive::verify_sqlite_file;
use crate::gateway_service;
use crate::gateway_service::paths::TargetOs;
use crate::uninstall_cleanup;
use crate::uninstall_gui::{self, GuiEnvironment};
use crate::uninstall_windows;
use crate::windows_env::{RegExeStore, RegistryStore};

const DATA_REMOVED_RECORD: &str = ".hermes-data-removed";
const LOCK_FILES: [&str; 3] = [".backup.lock", "gateway.lock", ".tick.lock"];
const SHARED_PROTECTED: [&str; 13] = [
    "profiles",
    "tools",
    "bin",
    "cache",
    "node",
    "runtimes",
    "models",
    "hermes-agent",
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
    pub mode: Option<String>,
    pub desktop_userdata: Option<PathBuf>,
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

/// The installed code tree this uninstall may remove: explicit `HERMES_INSTALL_ROOT`, or the
/// upstream installer layout `<state-root>/hermes-agent`. Never the running executable's directory
/// (a test or development binary must not delete its own build tree).
fn code_root(state_root: &Path) -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("HERMES_INSTALL_ROOT")
        && !explicit.is_empty()
    {
        let path = PathBuf::from(explicit);
        if fs::symlink_metadata(&path).is_ok() {
            return Some(path);
        }
        return None;
    }
    let candidate = state_root.join("hermes-agent");
    fs::symlink_metadata(&candidate).ok().map(|_| candidate)
}

fn read_install_stamp(root: &Path) -> serde_json::Value {
    fs::read_to_string(root.join("install-stamp.json"))
        .ok()
        .and_then(|text| {
            serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')).ok()
        })
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// Upstream `steward.sealed_steward`: `.git` (directory or worktree gitfile) means a checkout the
/// uninstaller may mutate; everything else is sealed under the stamped distribution or `unknown`.
fn sealed_steward(root: &Path) -> Option<String> {
    if root.join(".git").exists() {
        return None;
    }
    let distribution = read_install_stamp(root)
        .get("distribution")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    Some(distribution.unwrap_or_else(|| "unknown".to_owned()))
}

fn classify_install(root: &Path) -> (String, bool) {
    match sealed_steward(root) {
        Some(steward) => (steward, false),
        None => ("git".to_owned(), true),
    }
}

fn steward_uninstall_message(steward: &str) -> String {
    match steward {
        "docker" => [
            "✗ This Hermes runs from a Docker image.",
            "",
            "There is no code to uninstall — remove the container and image:",
            "  docker rm <container> && docker rmi nousresearch/hermes-agent",
            "",
            "To delete your Hermes data (chats, configuration, etc),",
            "run:",
            "$ hermes uninstall --data",
        ]
        .join("\n"),
        "apt-termux" => [
            "✗ This Hermes was installed by a Termux APT package.",
            "",
            "The package manager owns the code tree — uninstall it with:",
            "  pkg uninstall hermes-agent",
            "",
            "To delete your Hermes data (chats, configuration, etc),",
            "run:",
            "$ hermes uninstall --data",
        ]
        .join("\n"),
        "nix" => [
            "✗ This Hermes was installed by Nix.",
            "",
            "The store path is immutable — uninstall it the same way you",
            "installed it: remove hermes-agent from your flake / profile",
            "(e.g. `nix profile remove`), then rebuild.",
            "",
            "To delete your Hermes data (chats, configuration, etc),",
            "run:",
            "$ hermes uninstall --data",
        ]
        .join("\n"),
        "desktop-app" => {
            let platform = if cfg!(target_os = "windows") {
                "win32"
            } else if cfg!(target_os = "macos") {
                "darwin"
            } else {
                "linux"
            };
            let removal = match platform {
                "win32" => "Remove the app from Windows Settings → Apps → Installed apps.",
                "darwin" => "Quit the app and drag Hermes.app from Applications to the Trash.",
                _ => "Delete the Hermes AppImage (or app directory) from wherever you\nsaved it.",
            };
            format!(
                "✗ Hermes is managed by the desktop app.\n\n{removal}\nTo delete your Hermes data (chats, configuration, etc),\nOpen Hermes Desktop, go to Settings -> About, and delete your data from there."
            )
        }
        other => format!(
            "✗ Hermes is managed by {other}.\n\nThe tree has no git checkout, so the uninstaller will not remove it.\nRemove it with the tool that installed it.\n\nTo delete your Hermes data (chats, configuration, etc),\nrun:\n$ hermes uninstall --data"
        ),
    }
}

fn refuse_sealed_code_root(state_root: &Path) -> Result<()> {
    let Some(root) = code_root(state_root) else {
        return Ok(());
    };
    if let Some(steward) = sealed_steward(&root) {
        bail!(steward_uninstall_message(&steward));
    }
    Ok(())
}

/// Managed runtime trees a pre-split install left under HERMES_HOME: `node/` and `bin/uv(.exe)`.
/// Profile data and user scripts in `bin/` are never touched.
fn legacy_runtime_trees(home: &Path) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    let node = home.join("node");
    if let Ok(metadata) = fs::symlink_metadata(&node)
        && (metadata.file_type().is_symlink() || metadata.is_dir())
    {
        targets.push(node);
    }
    for name in ["uv", "uv.exe"] {
        let uv = home.join("bin").join(name);
        if let Ok(metadata) = fs::symlink_metadata(&uv)
            && (metadata.file_type().is_symlink() || metadata.is_file())
        {
            targets.push(uv);
        }
    }
    targets
}

fn push_unique(targets: &mut Vec<PathBuf>, path: PathBuf) {
    if !targets.contains(&path) {
        targets.push(path);
    }
}

fn path_is_covered(remove: &[PathBuf], target: &Path) -> bool {
    remove.iter().any(|path| {
        path == target || (path.is_dir() && target.starts_with(path)) || (same_path(path, target))
    })
}

fn guard_desktop_userdata(
    userdata: &Path,
    state_root: &Path,
    home: &Path,
    user_home: Option<&Path>,
) -> Result<()> {
    let resolved = fs::canonicalize(userdata).unwrap_or_else(|_| userdata.to_path_buf());
    let contains_state = fs::canonicalize(state_root)
        .unwrap_or_else(|_| state_root.to_path_buf())
        .starts_with(&resolved);
    let contains_home = fs::canonicalize(home)
        .unwrap_or_else(|_| home.to_path_buf())
        .starts_with(&resolved);
    let is_user_home = user_home.is_some_and(|user_home| {
        fs::canonicalize(user_home).unwrap_or_else(|_| user_home.to_path_buf()) == resolved
    });
    if is_user_home || contains_state || contains_home {
        bail!(
            "desktop data directory must not contain the Hermes or user home: {}",
            userdata.display()
        );
    }
    Ok(())
}

struct PlanRequest<'a> {
    state_root: &'a Path,
    home: &'a Path,
    full: bool,
    data: bool,
    remove_profiles: bool,
    code_root: Option<&'a Path>,
    platform: TargetOs,
    desktop_userdata: Option<&'a Path>,
    user_home: Option<&'a Path>,
}

fn build_plan(request: &PlanRequest<'_>) -> Result<Plan> {
    let PlanRequest {
        state_root,
        home,
        full,
        data,
        remove_profiles,
        code_root,
        platform,
        desktop_userdata,
        user_home,
    } = *request;
    let is_default = same_path(state_root, home);
    let profiles = if is_default {
        named_profiles(state_root)
    } else {
        Vec::new()
    };
    let mut remove = Vec::new();
    let mut keep = Vec::new();
    if home.exists() {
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
            keep.push(home.to_path_buf());
        }
    }
    if data {
        if is_default && let Some(userdata) = desktop_userdata {
            guard_desktop_userdata(userdata, state_root, home, user_home)?;
            let inside_home = userdata.starts_with(home) || same_path_prefix(userdata, home);
            if !inside_home && fs::symlink_metadata(userdata).is_ok() {
                push_unique(&mut remove, userdata.to_path_buf());
            }
        }
    } else if !full {
        // Keep-data uninstall: remove installed code and managed runtime tooling only.
        if let Some(code_root) = code_root {
            push_unique(&mut remove, code_root.to_path_buf());
        }
        if home.exists() {
            for target in legacy_runtime_trees(home) {
                push_unique(&mut remove, target);
            }
            for target in uninstall_windows::portable_tooling_dirs(home, platform) {
                push_unique(&mut remove, target);
            }
        }
    } else {
        if let Some(code_root) = code_root
            && !path_is_covered(&remove, code_root)
        {
            push_unique(&mut remove, code_root.to_path_buf());
        }
    }
    remove.sort();
    keep.sort();
    Ok(Plan {
        remove,
        keep,
        named_profiles: profiles,
    })
}

fn same_path_prefix(candidate: &Path, base: &Path) -> bool {
    let candidate = fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
    let base = fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
    candidate.starts_with(base)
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
            "Keep-data uninstall: installed code and managed runtimes will be removed; configuration and data in {} will be preserved.",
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
    if !plan.windows.is_empty() {
        if !plan.windows.removed_path_entries.is_empty() {
            println!("  Windows User PATH entries:");
            for entry in &plan.windows.removed_path_entries {
                println!("    {entry}");
            }
        }
        if !plan.windows.env_vars_removed.is_empty() {
            println!("  Windows User environment variables:");
            for name in &plan.windows.env_vars_removed {
                println!("    {name}");
            }
        }
        if let Some(dir) = &plan.windows.launcher_dir {
            println!("  Windows managed launchers:");
            println!("    {}", dir.display());
        }
    }
}

fn print_gui_plan(paths: &[PathBuf], userdata_kept: Option<&Path>) {
    if !paths.is_empty() {
        println!("  Desktop Chat GUI artifacts:");
        for path in paths {
            println!("    {}", path.display());
        }
    }
    if let Some(path) = userdata_kept
        && fs::symlink_metadata(path).is_ok()
    {
        println!("  Preserved desktop app data:");
        println!("    {}", path.display());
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
    match uninstall_cleanup::remove_path_force(path) {
        Ok(_) => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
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

fn normalize_args(mut args: UninstallArgs) -> Result<UninstallArgs> {
    if let Some(mode) = args.mode.as_deref() {
        if args.full || args.data || args.gui {
            bail!("--mode cannot be combined with --full, --data or --gui");
        }
        match mode.trim().to_ascii_lowercase().as_str() {
            "full" => args.full = true,
            "data" => args.data = true,
            "gui" => args.gui = true,
            "lite" => {}
            other => bail!("invalid --mode {other:?}: expected gui, lite, full or data"),
        }
        // Python `python -m hermes_cli.uninstall --mode ...` is always non-interactive.
        args.yes = true;
    }
    if args.desktop_userdata.is_some() && !args.data {
        bail!("--desktop-userdata requires --mode data or --data");
    }
    Ok(args)
}

fn gui_summary(
    profiles: &[(String, PathBuf)],
    state_root: &Path,
    gui_env: Option<&GuiEnvironment>,
) -> serde_json::Value {
    let profile_names: Vec<String> = profiles.iter().map(|(name, _)| name.clone()).collect();
    let (steward, allowed) = classify_install(&state_root.join("hermes-agent"));
    let fallback;
    let env = match gui_env {
        Some(env) => env,
        None => {
            fallback = GuiEnvironment::from_environment(state_root);
            &fallback
        }
    };
    uninstall_gui::summary_json(state_root, env, &profile_names, &steward, allowed)
}

fn run_gui_mode(
    state_root: &Path,
    args: &UninstallArgs,
    gui_env: Option<&GuiEnvironment>,
) -> Result<()> {
    refuse_sealed_code_root(state_root)?;
    let Some(env) = gui_env else {
        bail!("cannot locate the user home directory for desktop GUI cleanup");
    };
    let summary = uninstall_gui::discover(state_root, env);
    println!();
    println!("┌─────────────────────────────────────────────────────────┐");
    println!("│         ☤ Hermes Chat GUI Uninstaller                  │");
    println!("└─────────────────────────────────────────────────────────┘");
    println!();
    if !summary.gui_installed {
        println!("No Hermes Chat GUI installation was found.");
        println!(
            "  Checked: {}, and the standard app locations for this OS.",
            state_root.display()
        );
        return Ok(());
    }
    let paths = uninstall_gui::uninstall_paths(state_root, env, true);
    println!("This removes the Chat GUI only. The Hermes agent stays installed.");
    println!();
    println!("Will remove:");
    for path in &paths {
        if *path == summary.userdata_dir {
            println!("  • {}  (desktop app data)", path.display());
        } else if *path == summary.install_record {
            println!("  • {}  (desktop install record)", path.display());
        } else {
            println!("  • {}", path.display());
        }
    }
    if uninstall_gui::agent_artifacts_installed(state_root)
        || state_root.join("config.yaml").is_file()
        || state_root.join(".env").is_file()
    {
        println!();
        println!("Kept intact:");
        println!(
            "  • The Hermes agent at {}",
            state_root.join("hermes-agent").display()
        );
        println!(
            "  • Your config, sessions, and secrets under {}",
            state_root.display()
        );
        let shared_modules = state_root.join("hermes-agent").join("node_modules");
        if shared_modules.exists() {
            println!(
                "  • Shared workspace dependencies at {}",
                shared_modules.display()
            );
        }
        println!();
    }
    if args.dry_run {
        println!("Dry run: no files or processes changed.");
        return Ok(());
    }
    if !args.yes && !confirm_typed("to remove the Chat GUI") {
        return Ok(());
    }
    println!();
    println!("Uninstalling Chat GUI...");
    println!();
    uninstall_gui::execute_with_runner(&paths, env.platform, &gateway_service::SystemCommandRunner);
    if env.platform == crate::gateway_service::paths::TargetOs::Linux {
        println!(
            "If you installed the desktop via a .deb / .rpm package, remove it with your package manager \
             (e.g. 'sudo apt remove hermes' or 'sudo dnf remove hermes'). AppImage builds are a single file \
             you can delete from wherever you saved it."
        );
    }
    println!();
    println!("┌─────────────────────────────────────────────────────────┐");
    println!("│            ✓ Chat GUI Uninstalled!                      │");
    println!("└─────────────────────────────────────────────────────────┘");
    println!();
    println!("The Hermes agent is still installed. Run 'hermes' to use the CLI,");
    println!("or 'hermes uninstall' to remove the agent too.");
    println!();
    Ok(())
}

pub fn run(state_root: &Path, home: &Path, args: UninstallArgs) -> Result<()> {
    let args = normalize_args(args)?;
    let profiles = named_profiles(state_root);
    let cleanup_user_home = uninstall_cleanup::user_home();
    let gui_env = cleanup_user_home
        .as_ref()
        .map(|user_home| GuiEnvironment::from_environment(user_home));
    if args.gui_summary {
        println!("{}", gui_summary(&profiles, state_root, gui_env.as_ref()));
        return Ok(());
    }
    if args.gui {
        return run_gui_mode(state_root, &args, gui_env.as_ref());
    }
    if !args.data {
        refuse_sealed_code_root(state_root)?;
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

    let platform = TargetOs::detect();
    let registry = RegExeStore;
    let selected_code_root = if data { None } else { code_root(state_root) };
    let desktop_userdata = if data {
        args.desktop_userdata
            .clone()
            .or_else(|| gui_env.as_ref().map(GuiEnvironment::userdata_dir))
    } else {
        None
    };
    let plan = build_plan(&PlanRequest {
        state_root,
        home: &guarded,
        full,
        data,
        remove_profiles: args.remove_profiles,
        code_root: selected_code_root.as_deref(),
        platform,
        desktop_userdata: desktop_userdata.as_deref(),
        user_home: cleanup_user_home.as_deref(),
    })?;
    let cleanup = if data {
        uninstall_cleanup::CleanupPlan::default()
    } else if let Some(user_home) = &cleanup_user_home {
        uninstall_cleanup::plan_with(
            user_home,
            state_root,
            &guarded,
            full,
            args.remove_profiles,
            platform,
            &registry as &dyn RegistryStore,
        )
    } else {
        uninstall_cleanup::CleanupPlan::default()
    };
    let gui_paths = if data {
        Vec::new()
    } else if let Some(env) = &gui_env {
        uninstall_gui::uninstall_paths(state_root, env, full)
    } else {
        Vec::new()
    };
    let gui_userdata_kept = if !data && !full {
        gui_env.as_ref().map(GuiEnvironment::userdata_dir)
    } else {
        None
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
            print_gui_plan(&gui_paths, gui_userdata_kept.as_deref());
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
            if !cleanup.is_empty() || !gui_paths.is_empty() {
                println!("Would also clean up outside the home:");
                print_cleanup_plan(&cleanup);
                print_gui_plan(&gui_paths, gui_userdata_kept.as_deref());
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
    } else if !args.dry_run
        && (!plan.remove.is_empty() || !cleanup.is_empty() || !gui_paths.is_empty())
    {
        print_plan(&guarded, &plan, full, data);
        if !data {
            print_cleanup_plan(&cleanup);
            print_gui_plan(&gui_paths, gui_userdata_kept.as_deref());
        }
    }
    if !data
        && (!plan.remove.is_empty() || guarded.exists())
        && (!cleanup.is_empty()
            || !gui_paths.is_empty()
            || gateway_service::gateway_service_installed(state_root, &guarded))
    {
        println!();
        println!("Checking for running gateway...");
        let runner = gateway_service::default_runner();
        if !gateway_service::uninstall_gateway_service(state_root, &guarded, runner.as_ref()) {
            println!("No gateway service or processes found");
        }
        if !cleanup.is_empty() {
            uninstall_cleanup::execute_with(&cleanup, platform, &registry as &dyn RegistryStore);
        }
        if !gui_paths.is_empty() {
            uninstall_gui::execute_with_runner(
                &gui_paths,
                platform,
                &gateway_service::SystemCommandRunner,
            );
            if platform == crate::gateway_service::paths::TargetOs::Linux {
                println!(
                    "If you installed the desktop via a .deb / .rpm package, remove it with your package manager \
                     (e.g. 'sudo apt remove hermes' or 'sudo dnf remove hermes')."
                );
            }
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
