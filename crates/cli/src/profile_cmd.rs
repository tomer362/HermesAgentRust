//! `hermes profile` handlers (`hermes_cli/profile_cmd.py`). Output text and the `Error:` /
//! exit-code conventions follow upstream, including `_die` printing to stdout unless told
//! otherwise.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use hermes_config::document as doc;
use hermes_config::profile_alias;
use hermes_config::profile_config::{
    AGENTS_FILE, SOUL_FILE, read_identity_text, write_identity_text,
};
use hermes_config::profile_create::CreateOptions;
use hermes_config::profile_meta::{format_label, read_meta};
use hermes_config::profile_provision;
use hermes_config::profile_remove::{GatewayStop, gateway_running, stop_gateway};
use hermes_config::profile_transfer;
use serde_json::Value;

use crate::profiles::Profiles;

/// `_die`: print the message and exit.
pub fn die(message: &str, code: i32, to_stderr: bool) -> ! {
    if to_stderr {
        eprintln!("{message}");
    } else {
        println!("{message}");
    }
    std::process::exit(code);
}

/// Run a handler; any error becomes upstream's `Error: ...` line and exit 1.
pub fn guard<T>(result: Result<T>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => die(&format!("Error: {error}"), 1, false),
    }
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// `_read_config_model`: `(model, provider)` read raw from the profile's config.yaml.
pub fn read_model(dir: &Path) -> (Option<String>, Option<String>) {
    let Ok(source) = hermes_config::profiles::read_config(dir) else {
        return (None, None);
    };
    let Ok(config) = doc::parse_document(&source) else {
        return (None, None);
    };
    match config.get("model") {
        Some(Value::String(model)) if !model.trim().is_empty() => (Some(model.clone()), None),
        Some(model @ Value::Object(_)) => (
            str_field(model, "default")
                .or_else(|| str_field(model, "model"))
                .map(str::to_owned),
            str_field(model, "provider").map(str::to_owned),
        ),
        _ => (None, None),
    }
}

/// `_read_distribution_meta`: `(name, version, source)`.
fn read_distribution(dir: &Path) -> (Option<String>, Option<String>, Option<String>) {
    let Some(manifest) = std::fs::read_to_string(dir.join("distribution.yaml"))
        .ok()
        .and_then(|text| doc::parse_document(text.trim_start_matches('\u{feff}')).ok())
    else {
        return (None, None, None);
    };
    let text = |key: &str| match manifest.get(key) {
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(Value::Number(value)) => Some(value.to_string()),
        _ => None,
    };
    (text("name"), text("version"), text("source"))
}

fn exists(profiles: &Profiles, name: &str) -> bool {
    profiles.meta_dir(name).is_ok()
}

pub fn use_profile(profiles: &Profiles, name: &str) {
    guard(profiles.set_active(name));
    if name.trim().eq_ignore_ascii_case("default") {
        println!("Switched to: default (~/.hermes)");
    } else {
        println!("Switched to: {name}");
    }
}

pub fn list(profiles: &Profiles, explicit: Option<&str>) -> Result<()> {
    let listed = profiles.list(explicit)?;
    println!(
        "\n {:<16} {:<28} {:<12} {:<12} Distribution",
        "Profile", "Model", "Gateway", "Alias"
    );
    println!(
        " {}    {}    {}    {}    {}",
        "\u{2500}".repeat(15),
        "\u{2500}".repeat(27),
        "\u{2500}".repeat(11),
        "\u{2500}".repeat(11),
        "\u{2500}".repeat(20)
    );
    let aliases = profile_alias::build_alias_map();
    for (name, active) in listed {
        let dir = profiles.meta_dir(&name)?;
        let meta = read_meta(&dir);
        let label = format_label(&name, &meta.display_name);
        let model: String = read_model(&dir)
            .0
            .unwrap_or_else(|| "\u{2014}".to_owned())
            .chars()
            .take(26)
            .collect();
        let gateway = if gateway_running(&dir) {
            "running"
        } else {
            "stopped"
        };
        let alias = if name == "default" {
            "\u{2014}".to_owned()
        } else {
            aliases
                .get(&name)
                .cloned()
                .unwrap_or_else(|| "\u{2014}".to_owned())
        };
        let distribution: String = match read_distribution(&dir) {
            (Some(dist), version, _) => format!("{dist}@{}", version.as_deref().unwrap_or("?"))
                .chars()
                .take(30)
                .collect(),
            _ => "\u{2014}".to_owned(),
        };
        let annotation =
            if hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(&dir).is_some() {
                " [runs elsewhere]"
            } else {
                ""
            };
        println!(
            "{}{label:<15} {model:<28} {gateway:<12} {alias:<12} {distribution}{annotation}",
            if active { " \u{25c6}" } else { "  " }
        );
    }
    println!();
    Ok(())
}

pub struct CreateArgs {
    pub name: String,
    pub clone: bool,
    pub clone_all: bool,
    pub clone_from: Option<String>,
    pub clone_channels: bool,
    pub sync_imports: bool,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub mcp_servers: Vec<String>,
    pub keep_skills: Vec<String>,
    pub no_alias: bool,
    pub no_skills: bool,
    pub description: Option<String>,
    pub isolated_auth: bool,
    pub no_credentials: bool,
}

fn parse_mcp_server_args(raw: &[String]) -> Result<Vec<Value>, String> {
    let mut servers = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        let text = if let Some(path) = trimmed.strip_prefix('@') {
            std::fs::read_to_string(path)
                .map_err(|error| format!("read MCP server file {path}: {error}"))?
        } else if trimmed.starts_with('{')
            || trimmed.starts_with('[')
            || !std::path::Path::new(trimmed).is_file()
        {
            trimmed.to_owned()
        } else {
            std::fs::read_to_string(trimmed)
                .map_err(|error| format!("read MCP server file {trimmed}: {error}"))?
        };
        let value: Value = serde_json::from_str(&text)
            .map_err(|error| format!("invalid --mcp-server JSON: {error}"))?;
        match value {
            Value::Object(_) => servers.push(value),
            Value::Array(items) => {
                for item in items {
                    if !item.is_object() {
                        return Err("--mcp-server JSON array entries must be objects".to_owned());
                    }
                    servers.push(item);
                }
            }
            _ => return Err("--mcp-server requires a JSON object or array of objects".to_owned()),
        }
    }
    Ok(servers)
}

fn provider_known(profiles: &Profiles, target: &Path, provider: &str) -> bool {
    let trimmed = provider.trim();
    if trimmed.is_empty() {
        return false;
    }
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "auto" | "custom" | "local" | "moa"
    ) {
        return true;
    }
    let normalized = hermes_providers::catalog::normalize_provider(trimmed);
    if hermes_providers::registry::profile(trimmed).is_some()
        || hermes_providers::registry::route_profile(trimmed).is_some()
        || hermes_providers::registry::profile(&normalized).is_some()
        || hermes_providers::registry::route_profile(&normalized).is_some()
    {
        return true;
    }
    let builtin = hermes_providers::registry::is_builtin_name(
        &hermes_config::providers::normalize_name(trimmed),
    );
    for root in [profiles.state_root().to_path_buf(), target.to_path_buf()] {
        let Ok(raw) = hermes_config::profile_config::read_config(&root) else {
            continue;
        };
        let Ok(config) = hermes_config::model::ModelConfig::parse(&raw) else {
            continue;
        };
        if config.custom_providers.find(trimmed, builtin).is_some() {
            return true;
        }
    }
    false
}

pub fn create(profiles: &Profiles, selected: Option<&str>, args: CreateArgs) {
    if args
        .clone_from
        .as_deref()
        .is_some_and(|from| from.trim().is_empty())
    {
        die("Error: profile name cannot be empty", 1, false);
    }
    let clone_config = args.clone || args.clone_from.is_some();
    let cloned = clone_config || args.clone_all;
    if cloned && args.no_credentials {
        die(
            "Error: --no-credentials cannot be combined with --clone / --clone-from / --clone-all (a clone copies the source's keys); create without cloning instead.",
            1,
            false,
        );
    }
    if args.clone_channels && !cloned {
        die(
            "Error: --clone-channels only applies to a clone (--clone, --clone-from or --clone-all).",
            1,
            false,
        );
    }
    let mcp_servers = match parse_mcp_server_args(&args.mcp_servers) {
        Ok(servers) => servers,
        Err(message) => die(&format!("Error: {message}"), 1, false),
    };
    let source: Option<(PathBuf, String)> = if cloned {
        let source_name = args.clone_from.clone();
        let dir = guard(profiles.select(source_name.as_deref().or(selected)));
        let label = source_name
            .or_else(|| hermes_gateway::api_server::selected_profile_name(&dir))
            .unwrap_or_else(|| "default".to_owned());
        Some((dir, label))
    } else {
        None
    };
    let launch_home = profiles.select(selected).ok();
    let options = CreateOptions {
        clone_from: source.as_ref().map(|(dir, _)| dir.clone()),
        clone_all: args.clone_all,
        clone_channels: args.clone_channels,
        sync_imports: args.sync_imports,
        soul: None,
        no_skills: args.no_skills,
        description: args.description.clone(),
        launch_home,
        mirror_credentials: !args.no_credentials,
        share_auth: !args.isolated_auth,
    };
    let name = args.name.as_str();
    let created = guard(profiles.create_with_report(name, &options));
    let path = created.path.clone();
    println!("\nProfile '{name}' created at {}", path.display());
    if let Some((source_dir, label)) = &source {
        if args.clone_all {
            println!(
                "Full copy from {label} (excluding session history, cron jobs, backups, and snapshots)."
            );
        } else {
            println!("Cloned config, .env, SOUL.md, and skills from {label}.");
        }
        if args.clone_channels {
            let shared =
                hermes_config::profile_channels::shared_channel_credentials(&path, source_dir);
            if !shared.is_empty() {
                println!(
                    "{}",
                    hermes_config::profile_channels::shared_credential_warning(
                        name, &shared, label
                    )
                );
            }
        } else {
            let platforms =
                hermes_config::profile_channels::channel_platforms_configured(source_dir);
            let flag = if args.clone_all {
                "--clone-all"
            } else {
                "--clone"
            };
            for line in
                hermes_config::profile_channels::format_stripped_notice(name, &platforms, flag)
            {
                println!("{line}");
            }
        }
        if args.sync_imports {
            println!(
                "Import sources carried over \u{2014} `hermes -p {name} import-agent --sync` keeps pulling the same Claude Code / Codex trees."
            );
        }
    } else if args.no_skills {
        println!(
            "No bundled skills seeded (--no-skills). Delete .no-bundled-skills in the profile to opt back in."
        );
    } else if let Some(bundled) = hermes_config::skills::bundled_skills_dir() {
        match hermes_tools::skills_sync::sync_skills(&path, &bundled, true) {
            Ok(summary) if !summary.copied.is_empty() => {
                println!("{} bundled skills synced.", summary.copied.len());
            }
            Ok(_) => {}
            Err(error) => {
                println!(
                    "\u{26a0} Skills could not be seeded. Run `{name} update` to retry. ({error})"
                );
            }
        }
    }
    let launch_label = source
        .as_ref()
        .map(|(_, label)| label.clone())
        .unwrap_or_else(|| {
            let Some(home) = options.launch_home.as_deref() else {
                return "default".to_owned();
            };
            let is_root = std::fs::canonicalize(home)
                .ok()
                .zip(std::fs::canonicalize(profiles.state_root()).ok())
                .is_some_and(|(home, root)| home == root);
            if is_root {
                "default".to_owned()
            } else {
                home.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("default")
                    .to_owned()
            }
        });
    if created.mirror.env {
        println!("Copied API keys from '{launch_label}' (bot tokens and allowlists left out).");
    }
    match created.mirror.auth {
        hermes_config::profile_provision::AuthMirror::Shared => {
            let hint = if args.isolated_auth || args.no_credentials {
                ""
            } else {
                " (--isolated-auth copies them)"
            };
            println!("Logins and subscriptions are shared with the default profile{hint}.");
        }
        hermes_config::profile_provision::AuthMirror::Copied => {
            println!(
                "Copied logins from '{launch_label}' (single-use OAuth logins are still read from the default profile)."
            );
        }
        hermes_config::profile_provision::AuthMirror::NotCopied => {}
    }
    if created.mirror.model_inherited {
        println!("Model inherited from '{launch_label}'.");
    }
    for warning in &created.mirror.warnings {
        println!("\u{26a0} {warning}");
    }
    let provision_options = profile_provision::ProvisionOptions {
        model: args.model.clone(),
        provider: args.provider.clone(),
        mcp_servers,
        keep_skills: args.keep_skills.clone(),
    };
    if provision_options != profile_provision::ProvisionOptions::default() {
        let validate_mcp = |server_name: &str, entry: &Value| {
            hermes_tools::mcp::security::validate_mcp_server_entry(server_name, entry)
        };
        let validate_model = |provider: &str, _model: &str| -> Result<(), String> {
            if provider_known(profiles, &path, provider) {
                Ok(())
            } else {
                Err(format!("Unknown provider '{provider}'."))
            }
        };
        let report = profile_provision::apply_provisioning(
            &path,
            &provision_options,
            Some(&validate_mcp),
            Some(&validate_model),
        );
        if let Some(error) = &report.model_error {
            println!("\u{26a0} Could not set model: {error}");
        }
        for warning in &report.warnings {
            println!("\u{26a0} {warning}");
        }
    }
    if cloned
        && !args.clone_all
        && let Some(provider) = hermes_config::profile_memory_config::cloned_memory_provider(&path)
    {
        println!("Cloned memory provider config for '{provider}'.");
    }
    if !args.no_alias {
        if let Some(collision) = profile_alias::check_alias_collision(name) {
            println!("\n\u{26a0} Cannot create alias '{name}' \u{2014} {collision}");
            println!("  Choose a custom alias:  hermes profile alias {name} --name <custom>");
            println!("  Or access via flag:     hermes -p {name} chat");
        } else if let Ok(Some(wrapper)) = profile_alias::create_wrapper_script(name, None) {
            println!("Wrapper created: {}", wrapper.display());
            if !profile_alias::wrapper_dir_in_path() {
                if let Ok(dir) = profile_alias::wrapper_dir() {
                    println!("\n\u{26a0} {} is not in your PATH.", dir.display());
                }
                println!("  Add to your shell config (~/.bashrc or ~/.zshrc):");
                println!("    export PATH=\"$HOME/.local/bin:$PATH\"");
            }
        }
    }
    println!("\nNext steps:");
    println!("  {name} setup              Configure API keys and model");
    println!("  {name} chat               Start chatting");
    match created.served_now {
        Some(true) => println!(
            "  (served now by the running multiplexed gateway \u{2014} add its bot token and it connects)"
        ),
        Some(false) => println!(
            "  hermes gateway restart    Serve this profile from the running multiplexed gateway"
        ),
        None => println!("  {name} gateway start      Start the messaging gateway"),
    }
    if cloned {
        println!("\n  Edit {}/.env for different API keys", path.display());
        println!(
            "  Edit {}/SOUL.md for different personality",
            path.display()
        );
    } else {
        println!("\n  \u{26a0} This profile has no API keys yet. Run '{name} setup' first,");
        println!("    or it will inherit keys from your shell environment.");
        println!("  Edit {}/SOUL.md to customize personality", path.display());
    }
    println!();
}

pub fn show(profiles: &Profiles, name: &str) {
    let dir = match profiles.show_details(name) {
        Ok(details) => details,
        Err(_) => die(
            &format!("Error: Profile '{name}' does not exist."),
            1,
            false,
        ),
    };
    let canon = dir.name.clone();
    let (model, provider) = read_model(&dir.path);
    let (dist_name, dist_version, dist_source) = read_distribution(&dir.path);
    let meta = read_meta(&dir.path);
    println!("\nProfile: {}", format_label(&canon, &meta.display_name));
    println!("Path:    {}", dir.path.display());
    if let Some(entry) = hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(&dir.path) {
        println!("Runs elsewhere: {}", entry.message());
    }
    if let Some(model) = model {
        match provider {
            Some(provider) => println!("Model:   {model} ({provider})"),
            None => println!("Model:   {model}"),
        }
    }
    println!(
        "Gateway: {}",
        if gateway_running(&dir.path) {
            "running"
        } else {
            "stopped"
        }
    );
    println!("Skills:  {}", crate::dump_cmd::skill_count(&dir.path));
    println!(
        ".env:    {}",
        if dir.has_env {
            "exists"
        } else {
            "not configured"
        }
    );
    println!(
        "SOUL.md: {}",
        if dir.has_soul {
            "exists"
        } else {
            "not configured"
        }
    );
    if let Some(dist) = dist_name {
        println!(
            "Distribution: {dist}@{}",
            dist_version.as_deref().unwrap_or("?")
        );
        if let Some(source) = dist_source {
            println!("Installed from: {source}");
        }
        println!("  (run `hermes profile info {name}` for full manifest)");
    }
    if let Some(alias) = profile_alias::find_alias_for_profile(&canon)
        && let Ok(path) = profile_alias::wrapper_path(&alias)
    {
        println!(
            "Alias:   {alias} \u{2192} hermes -p {canon}  ({})",
            path.display()
        );
    }
    println!();
}

pub struct DescribeArgs {
    pub name: Option<String>,
    pub text: Option<String>,
    pub auto: bool,
    pub overwrite: bool,
    pub all: bool,
}

pub fn describe(profiles: &Profiles, args: DescribeArgs) {
    let _ = args.overwrite;
    let text = args.text.as_deref().filter(|text| !text.is_empty());
    if args.all && !args.auto {
        die("profile describe: --all requires --auto", 2, true);
    }
    if args.all && (text.is_some() || args.name.is_some()) {
        die(
            "profile describe: --all is mutually exclusive with a profile name / --text",
            2,
            true,
        );
    }
    if !args.all && args.name.is_none() {
        die(
            "profile describe: profile name is required (or --all --auto)",
            2,
            true,
        );
    }
    if text.is_some() && args.auto {
        die(
            "profile describe: --text is mutually exclusive with --auto",
            2,
            true,
        );
    }
    if let Some(name) = args.name.as_deref()
        && text.is_none()
        && !args.auto
    {
        let dir = match profiles.meta_dir(name) {
            Ok(dir) => dir,
            Err(_) => die(&format!("Error: profile '{name}' not found"), 1, true),
        };
        let meta = read_meta(&dir);
        if meta.description.is_empty() {
            println!("(no description set for '{name}')");
        } else {
            let tag = if meta.description_auto { "[auto] " } else { "" };
            println!("{tag}{}", meta.description);
        }
        return;
    }
    if let (Some(name), Some(text)) = (args.name.as_deref(), text) {
        match profiles.set_description(name, text) {
            Ok(()) => println!("Description updated for '{name}'."),
            Err(error) => die(&format!("Error: {error}"), 1, true),
        }
        return;
    }
    die(
        "profile describe: --auto needs the auxiliary LLM profile describer, which is not ported",
        1,
        true,
    );
}

pub fn rename(profiles: &Profiles, old_name: &str, new_name: &str) {
    if old_name.trim().eq_ignore_ascii_case("default") {
        if new_name.trim().is_empty() {
            die("Error: Display name cannot be empty.", 1, false);
        }
        let cleaned = guard(profiles.set_display_name("default", new_name));
        println!("\u{2713} Display name set: {cleaned} (canonical id remains 'default')");
        return;
    }
    // Validate both names and existence before touching the gateway or wrapper.
    let (old_canon, old_dir) = guard(profiles.rename_preflight(old_name, new_name));
    let was_running = gateway_running(&old_dir);
    if was_running {
        report_stop(stop_gateway(&old_dir));
    }
    let new_dir = guard(profiles.rename(&old_canon, new_name));
    let checkpoint_report =
        hermes_tools::checkpoints::migrate_profile_checkpoint_projects(&old_dir, &new_dir);
    if checkpoint_report.errors > 0 {
        eprintln!(
            "\u{26a0} Profile was renamed, but checkpoint identity migration failed for {} project(s); /rollback history may stay under the old profile path.",
            checkpoint_report.errors
        );
    }
    let new_canon = new_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(new_name)
        .to_owned();
    if let Err(error) = migrate_profile_identity(profiles, &old_canon, &new_canon) {
        eprintln!(
            "\u{26a0} Profile was renamed, but session/routing/kanban identity migration failed: {error}. Retry with `hermes profile migrate-identity {old_canon} {new_canon}`."
        );
    }
    println!("\u{2713} Renamed {old_canon} \u{2192} {new_canon}");
    // Wrapper: drop the old name's, create the new name's unless it collides.
    profile_alias::remove_wrapper_script(&old_canon);
    match profile_alias::check_alias_collision(&new_canon) {
        None => {
            if let Ok(Some(_)) = profile_alias::create_wrapper_script(&new_canon, None) {
                println!("\u{2713} Alias updated: {new_canon}");
            }
        }
        Some(collision) => {
            println!("\u{26a0} Cannot create alias '{new_canon}' \u{2014} {collision}")
        }
    }
    if profiles.retarget_active(&old_canon, &new_canon) {
        println!("\u{2713} Active profile updated: {new_canon}");
    }
    println!("\nProfile renamed: {old_name} \u{2192} {new_name}");
    println!("Path: {}\n", new_dir.display());
}

fn migrate_profile_identity(profiles: &Profiles, old: &str, new: &str) -> Result<()> {
    hermes_sqlite::rekey_profile_identity(profiles.state_root(), old, new)
        .map_err(|error| anyhow::anyhow!(error))?;
    let new_dir = profiles.meta_dir(new)?;
    let _ = hermes_sqlite::rekey_profile_identity(&new_dir, old, new);
    Ok(())
}

pub fn migrate_identity(profiles: &Profiles, old_name: &str, new_name: &str) {
    let old_canon = match hermes_config::profiles::normalize_name(old_name) {
        Ok(name) => name,
        Err(error) => die(&format!("Error: {error}"), 1, false),
    };
    let new_canon = match hermes_config::profiles::normalize_name(new_name) {
        Ok(name) => name,
        Err(error) => die(&format!("Error: {error}"), 1, false),
    };
    if old_canon == "default" || new_canon == "default" {
        die(
            "Error: Identity migration applies to named profiles only.",
            1,
            false,
        );
    }
    let new_dir = match profiles.meta_dir(&new_canon) {
        Ok(dir) if dir.is_dir() => dir,
        _ => die(
            &format!(
                "Error: No profile named '{new_canon}'. See your profiles with: hermes profile list"
            ),
            1,
            false,
        ),
    };
    let counts =
        match hermes_sqlite::rekey_profile_identity(profiles.state_root(), &old_canon, &new_canon)
            .and_then(|root_counts| {
                hermes_sqlite::rekey_profile_identity(&new_dir, &old_canon, &new_canon)
                    .map(|profile_counts| (root_counts, profile_counts))
            }) {
            Ok(counts) => counts,
            Err(error) => die(&format!("Error: {error}"), 1, false),
        };
    let _ = counts;
    println!("\u{2713} Session/routing identity migrated");
}

fn report_stop(stop: GatewayStop) {
    match stop {
        GatewayStop::Stopped(pid) => println!("\u{2713} Gateway stopped (PID {pid})"),
        GatewayStop::ForceStopped(pid) => println!("\u{2713} Gateway force-stopped (PID {pid})"),
        GatewayStop::AlreadyStopped => println!("\u{2713} Gateway already stopped"),
        GatewayStop::Refused(pid) => println!(
            "\u{2717} Refusing to stop PID {pid}: its recorded HERMES_HOME belongs to a different profile (stale/poisoned PID record)."
        ),
        GatewayStop::NotRunning => {}
    }
}

pub fn delete(profiles: &Profiles, name: &str, yes: bool) {
    let (canon, dir) = guard(profiles.delete_target(name));
    let running = gateway_running(&dir);
    let wrapper = profile_alias::find_alias_for_profile(&canon)
        .or_else(|| Some(canon.clone()))
        .and_then(|alias| {
            profile_alias::wrapper_path(&alias)
                .ok()
                .filter(|path| profile_alias::is_our_wrapper(path))
        });
    println!("\nProfile: {canon}");
    println!("Path:    {}", dir.display());
    let (model, provider) = read_model(&dir);
    if let Some(model) = model {
        match provider {
            Some(provider) => println!("Model:   {model} ({provider})"),
            None => println!("Model:   {model}"),
        }
    }
    let skills = crate::dump_cmd::skill_count(&dir);
    if skills > 0 {
        println!("Skills:  {skills}");
    }
    if let (Some(dist), version, source) = read_distribution(&dir) {
        println!("Distribution: {dist}@{}", version.as_deref().unwrap_or("?"));
        if let Some(source) = source {
            println!("Installed from: {source}");
        }
    }
    println!("\nThis will permanently delete:");
    println!("  \u{2022} All config, API keys, memories, sessions, skills, cron jobs");
    if let Some(wrapper) = &wrapper {
        println!("  \u{2022} Command alias ({})", wrapper.display());
    }
    if running {
        println!("  \u{26a0} Gateway is running \u{2014} it will be stopped.");
    }
    if !yes {
        println!();
        print!("Type '{canon}' to confirm: ");
        let _ = io::stdout().flush();
        let mut answer = String::new();
        let confirmed = io::stdin()
            .lock()
            .read_line(&mut answer)
            .is_ok_and(|read| read > 0)
            && answer.trim() == canon;
        if !confirmed {
            if answer.is_empty() {
                println!();
            }
            println!("Cancelled.");
            return;
        }
    }
    if running {
        report_stop(stop_gateway(&dir));
    }
    if profiles.retarget_active(&canon, "default") {
        println!("\u{2713} Active profile reset to default");
    }
    if let Some(wrapper) = &wrapper
        && profile_alias::remove_wrapper_script(&canon)
    {
        println!("\u{2713} Removed {}", wrapper.display());
    }
    match profiles.remove_dir(&dir) {
        Ok(()) => println!("\u{2713} Removed {}", dir.display()),
        Err(error) => {
            println!("\u{26a0} {error}");
            die(&format!("Error: {error}"), 1, false);
        }
    }
    let _ = hermes_sqlite::purge_profile_identity(profiles.state_root(), &canon);
    println!("\nProfile '{canon}' deleted.");
}

pub fn alias(profiles: &Profiles, name: &str, alias_name: Option<&str>, remove: bool) {
    let outcome = profile_alias::run(name, alias_name, remove, |profile| {
        exists(profiles, profile)
    });
    match outcome {
        Ok(profile_alias::Outcome::Created(path)) => {
            println!("\u{2713} Alias created: {}", path.display());
            if !profile_alias::wrapper_dir_in_path()
                && let Ok(dir) = profile_alias::wrapper_dir()
            {
                println!("\u{26a0} {} is not in your PATH.", dir.display());
            }
        }
        Ok(profile_alias::Outcome::Removed(alias)) => println!("\u{2713} Removed alias '{alias}'"),
        Ok(profile_alias::Outcome::NothingToRemove(alias)) => {
            println!("No alias '{alias}' found to remove.");
        }
        Err(message) => die(&format!("Error: {message}"), 1, false),
    }
}

pub fn export(profiles: &Profiles, name: &str, output: Option<PathBuf>) {
    let scrub = |text: &str| hermes_tools::redact::redact_sensitive_text(text, true);
    match profile_transfer::export_profile(profiles, name, output.as_deref(), &scrub) {
        Ok(path) => println!("\u{2713} Exported '{name}' to {}", path.display()),
        Err(error) => die(&format!("Error: {error:#}"), 1, false),
    }
}

pub fn import(profiles: &Profiles, archive: &Path, name: Option<&str>) {
    match profile_transfer::import_profile(profiles, archive, name) {
        Ok(profile_dir) => {
            let imported = profile_dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("")
                .to_owned();
            println!(
                "\u{2713} Imported profile '{imported}' at {}",
                profile_dir.display()
            );
            if profile_alias::check_alias_collision(&imported).is_none()
                && let Ok(Some(wrapper)) = profile_alias::create_wrapper_script(&imported, None)
            {
                println!("  Wrapper created: {}", wrapper.display());
            }
            println!();
        }
        Err(error) => die(&format!("Error: {error:#}"), 1, false),
    }
}

pub struct SoulArgs {
    pub name: String,
    pub text: Option<String>,
    pub file: Option<PathBuf>,
    pub agents: bool,
}

pub fn soul(profiles: &Profiles, args: SoulArgs) {
    if args.text.is_some() && args.file.is_some() {
        die(
            "profile soul: --text is mutually exclusive with --file",
            2,
            true,
        );
    }
    let dir = match profiles.meta_dir(&args.name) {
        Ok(dir) if dir.is_dir() => dir,
        _ => die(
            &format!("Error: Profile '{}' does not exist.", args.name),
            1,
            false,
        ),
    };
    let file = if args.agents { AGENTS_FILE } else { SOUL_FILE };
    if let Some(text) = args.text.as_deref() {
        match write_identity_text(&dir, file, text) {
            Ok(()) => println!("{file} updated for '{}'.", args.name),
            Err(error) => die(&format!("Error: {error:#}"), 1, false),
        }
        return;
    }
    if let Some(path) = args.file.as_deref() {
        match std::fs::read_to_string(path) {
            Ok(text) => match write_identity_text(&dir, file, &text) {
                Ok(()) => println!("{file} updated for '{}'.", args.name),
                Err(error) => die(&format!("Error: {error:#}"), 1, false),
            },
            Err(error) => die(
                &format!("Error: read {}: {error}", path.display()),
                1,
                false,
            ),
        }
        return;
    }
    match read_identity_text(&dir, file) {
        Ok(Some(content)) => print!("{content}"),
        Ok(None) => println!("(no {file} set for '{}')", args.name),
        Err(error) => die(&format!("Error: {error:#}"), 1, false),
    }
}

pub fn repair(profiles: &Profiles, name: Option<&str>) {
    let report = guard(profiles.repair(name));
    if report.repaired.is_empty() && report.removed_staging.is_empty() {
        println!("\u{2713} No profile repairs needed.");
        return;
    }
    for (profile, repairs) in &report.repaired {
        println!("\u{2713} Repaired '{profile}': {}", repairs.join(", "));
    }
    for path in &report.removed_staging {
        println!(
            "\u{2713} Removed stale staging directory {}",
            path.display()
        );
    }
}
