//! `hermes tools` — list, configure interactively and save enabled toolsets per platform.
//!
//! Mirrors the pinned upstream `hermes_cli/subcommands/tools.py` list/enable/disable paths
//! (`hermes_cli/tools_config_mcp.py::tools_disable_enable_command`), the numbered
//! configuration UI (`hermes_cli/tools_config.py`; see `tools_ui`), provider post-setup hooks
//! (`hermes_tools::post_setup`) and platform-scoped toolset restrictions
//! (`hermes_config::toolsets`, `hermes_tools::toolset_scope`). The port only knows the
//! toolsets its registry implements.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use hermes_config::document as doc;
use hermes_config::toolsets::{
    is_platform_meta_toolset, toolset_allowed_for_platform, toolset_platform_restrictions,
};
use hermes_tools::registry::{Toolset, toolset_names};
use hermes_tools::toolset_scope::{DisabledToolsets, tool_names_for_toolset};
use serde_json::Value;

use crate::profiles::read_config;

#[derive(Subcommand)]
pub enum ToolsAction {
    /// Show all toolsets and their enabled/disabled status for a platform.
    List {
        /// Platform to show (default: cli).
        #[arg(long, default_value = "cli")]
        platform: String,
    },
    /// Enable toolsets for a platform.
    Enable {
        /// Toolset name(s).
        #[arg(required = true)]
        names: Vec<String>,
        /// Platform to apply to (default: cli).
        #[arg(long, default_value = "cli")]
        platform: String,
    },
    /// Disable toolsets for a platform.
    Disable {
        /// Toolset name(s).
        #[arg(required = true)]
        names: Vec<String>,
        /// Platform to apply to (default: cli).
        #[arg(long, default_value = "cli")]
        platform: String,
    },
    /// Run a provider's post-setup install hook.
    PostSetup {
        /// Post-setup hook key (e.g. chromium, cua_driver, kittentts).
        key: String,
    },
    /// Show the configured terminal backend and its requirement status.
    Terminal,
}

pub fn run(root: &Path, action: Option<ToolsAction>, summary: bool) -> Result<()> {
    let had_action = action.is_some();
    match action {
        None => {
            if summary {
                summary_report(root)?;
            } else {
                crate::tools_ui::run(root)?;
            }
        }
        Some(ToolsAction::List { platform }) => list(root, &platform)?,
        Some(ToolsAction::Enable { names, platform }) => change(root, &platform, &names, true)?,
        Some(ToolsAction::Disable { names, platform }) => change(root, &platform, &names, false)?,
        Some(ToolsAction::PostSetup { key }) => post_setup(root, &key)?,
        Some(ToolsAction::Terminal) => {
            println!("{}", terminal_summary(root)?);
        }
    }
    if summary && had_action {
        summary_report(root)?;
    }
    Ok(())
}

fn list(root: &Path, platform: &str) -> Result<()> {
    let raw = read_config(root)?;
    let enabled = enabled_toolsets(&raw, platform)?;
    let stripped = partially_stripped_toolsets(&raw, &enabled);
    println!("Built-in toolsets ({platform}):");
    for toolset in hermes_tools::registry::TOOLSETS {
        let name = toolset.name();
        if !toolset_allowed_for_platform(name, platform) {
            continue;
        }
        let status = if enabled.iter().any(|entry| entry == name) {
            "\u{2713} enabled"
        } else {
            "\u{2717} disabled"
        };
        let note = if enabled.iter().any(|entry| entry == name)
            && not_offered_from_config(platform, name)
        {
            "  (not offered from config by this port)"
        } else {
            ""
        };
        println!("  {status}  {name}  {}{note}", label(*toolset));
        if enabled.iter().any(|entry| entry == name)
            && let Some((tools, entries, hint)) = stripped.get(name)
        {
            println!(
                "      \u{26a0} {} removed by agent.disabled_toolsets: {} ({hint})",
                tools.join(", "),
                entries.join(", ")
            );
        }
    }
    print_mcp_servers(&raw)?;
    Ok(())
}

/// MCP server tool-filter rows from upstream `_print_tools_list`: include-only whitelists
/// (including an explicit empty include list), excludes, and unfiltered servers.
fn print_mcp_servers(raw: &str) -> Result<()> {
    let parsed = doc::parse_document(raw)?;
    let Some(servers) = doc::get_path(&parsed, "mcp_servers")?
        .and_then(Value::as_object)
        .cloned()
        .filter(|servers| !servers.is_empty())
    else {
        return Ok(());
    };
    println!();
    println!("MCP servers:");
    for (name, config) in servers {
        let tools = config.get("tools").and_then(Value::as_object);
        let include = tools
            .and_then(|tools| tools.get("include"))
            .and_then(Value::as_array);
        let exclude = tools
            .and_then(|tools| tools.get("exclude"))
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty());
        if let Some(include) = include {
            let names: Vec<&str> = include.iter().filter_map(Value::as_str).collect();
            let joined = if names.is_empty() {
                "(none)".to_owned()
            } else {
                names.join(", ")
            };
            println!("  {name}  [include only: {joined}]");
        } else if let Some(exclude) = exclude {
            let names: Vec<&str> = exclude.iter().filter_map(Value::as_str).collect();
            println!("  {name}  [excluded: {}]", names.join(", "));
        } else {
            println!("  {name}  all tools enabled");
        }
    }
    Ok(())
}

/// Enabled toolsets whose tools `agent.disabled_toolsets` only partially strips
/// (`tools_config.py::toolsets_partially_stripped`): `{toolset: (stripped tools, entries, hint)}`.
fn partially_stripped_toolsets(
    raw: &str,
    enabled: &[String],
) -> BTreeMap<String, (Vec<String>, Vec<String>, String)> {
    let disabled = DisabledToolsets::load(raw);
    if disabled.is_empty() {
        return BTreeMap::new();
    }
    let mut report = BTreeMap::new();
    for name in enabled {
        let tools: BTreeSet<&str> = tool_names_for_toolset(name).into_iter().collect();
        if tools.is_empty() {
            continue;
        }
        let mut removed_by: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for entry in disabled.entries() {
            let entry_tools: BTreeSet<&str> = tool_names_for_toolset(entry).into_iter().collect();
            let removed: BTreeSet<String> = entry_tools
                .intersection(&tools)
                .map(|tool| (*tool).to_owned())
                .collect();
            if !removed.is_empty() {
                removed_by.insert(entry.clone(), removed);
            }
        }
        if removed_by.is_empty() {
            continue;
        }
        let entries: Vec<String> = removed_by.keys().cloned().collect();
        let stripped: BTreeSet<String> = removed_by.values().flatten().cloned().collect();
        let clears = entries.iter().all(|entry| {
            let entry_tools: BTreeSet<&str> = tool_names_for_toolset(entry).into_iter().collect();
            !entry_tools.is_empty() && entry_tools.is_subset(&tools)
        });
        let hint = if clears {
            format!("run `hermes tools enable {name}` to restore")
        } else {
            format!(
                "remove {} from agent.disabled_toolsets to restore",
                entries.join(", ")
            )
        };
        report.insert(
            name.clone(),
            (stripped.into_iter().collect(), entries, hint),
        );
    }
    report
}

/// `hermes tools post-setup <key>` — non-interactive hook runner (upstream
/// `tools_config_post_setup.py::run_post_setup_command`: exit code 0 ok, 2 unknown key).
pub(crate) fn post_setup(root: &Path, key: &str) -> Result<()> {
    if !hermes_tools::post_setup::is_valid_post_setup_key(key) {
        eprintln!(
            "Unknown post-setup key: '{key}'. Valid keys: {}",
            hermes_tools::post_setup::valid_post_setup_keys().join(", ")
        );
        std::process::exit(2);
    }
    println!("Running post-setup hook: {key}");
    let lookup = |name: &str| std::env::var(name).ok();
    let mut stdout = std::io::stdout();
    let mut ctx = hermes_tools::post_setup::PostSetupContext {
        profile: root,
        env: &lookup,
        out: &mut stdout,
    };
    if let Err(error) = hermes_tools::post_setup::run_post_setup(&mut ctx, key) {
        bail!("Post-setup failed: {error}");
    }
    let _ = stdout.flush();
    println!("Post-setup '{key}' complete");
    Ok(())
}

/// Toolsets this port's runtime for `platform` does not pick up from `platform_toolsets`:
/// the chat CLI offers `file`, `terminal`, `web` and `session_search` only behind their
/// `--toolset` flags, and the API server offers only `todo`, `memory`, `skills`, `web` and
/// `cronjob`.
fn not_offered_from_config(platform: &str, name: &str) -> bool {
    if matches!(
        name,
        "kanban"
            | "messaging"
            | "x_search"
            | "desktop_ui"
            | "project"
            | "catalog"
            | "connections"
            | "onboarding"
    ) {
        // Explicit workflow opt-ins: both runtimes honor `platform_toolsets.<platform>`
        // entries for them, but the default bundles never turn them on.
        return false;
    }
    if name == "search" && platform == "api_server" {
        return false;
    }
    match platform {
        "cli" => !CLI_OFFERED.contains(&name),
        "api_server" => !API_SERVER_OFFERED.contains(&name),
        _ => false,
    }
}

/// What `hermes_tools::cli_default_toolsets` can return (configured media toolsets are
/// offered by default once their config section is present).
const CLI_BASE_OFFERED: [&str; 6] = [
    "todo",
    "clarify",
    "memory",
    "skills",
    "cronjob",
    "delegation",
];
const CLI_OFFERED: [&str; 9] = [
    "todo",
    "clarify",
    "memory",
    "skills",
    "cronjob",
    "delegation",
    "vision",
    "image_gen",
    "tts",
];
/// What the gateway's `gateway_tools` can return.
const API_SERVER_OFFERED: [&str; 6] = ["todo", "memory", "skills", "web", "cronjob", "delegation"];

/// The toolsets a platform gets when `platform_toolsets.<platform>` is absent, as the port's
/// runtimes resolve them (upstream's `hermes-<platform>` default, cut to what is ported).
pub(crate) fn platform_default(platform: &str, raw: &str) -> Vec<String> {
    let mut names: Vec<String> = match platform {
        "cli" => {
            let mut names: Vec<String> = CLI_BASE_OFFERED
                .iter()
                .map(|name| (*name).to_owned())
                .collect();
            names.extend(configured_media_defaults(raw));
            names
        }
        "api_server" => API_SERVER_OFFERED
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        _ => toolset_names().map(str::to_owned).collect(),
    };
    names.retain(|name| toolset_allowed_for_platform(name, platform));
    names
}

fn configured_media_defaults(raw: &str) -> Vec<String> {
    let Ok(config) = hermes_config::media::MediaConfig::parse(raw) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let vision = &config.vision;
    if vision.provider != "auto"
        || !vision.model.is_empty()
        || !vision.base_url.is_empty()
        || !vision.api_key.is_empty()
        || !vision.key_env.is_empty()
    {
        names.push("vision".to_owned());
    }
    let image = &config.image_gen;
    if image.use_gateway
        || !image.provider.is_empty()
        || !image.model.is_empty()
        || !image.openai.base_url.is_empty()
        || !image.openai.api_key.is_empty()
        || !image.openai.key_env.is_empty()
        || !image.openai.model.is_empty()
        || !image.fal.base_url.is_empty()
        || !image.fal.model.is_empty()
    {
        names.push("image_gen".to_owned());
    }
    let tts = &config.tts;
    if tts.use_gateway
        || tts.provider != "edge"
        || !tts.openai.base_url.is_empty()
        || !tts.openai.api_key.is_empty()
        || !tts.openai.key_env.is_empty()
        || !tts.edge.command.is_empty()
        || !tts.elevenlabs.base_url.is_empty()
        || !tts.xai.base_url.is_empty()
        || !tts.gemini.base_url.is_empty()
        || !tts.minimax.base_url.is_empty()
        || !tts.mistral.base_url.is_empty()
        || !tts.deepinfra.base_url.is_empty()
        || !tts.providers.is_empty()
    {
        names.push("tts".to_owned());
    }
    names
}

/// Whether `name` is a composite toolset that stands for the platform default.
pub(crate) fn is_platform_meta(platform: &str, name: &str) -> bool {
    is_platform_meta_toolset(platform, name)
}

pub(crate) fn platform_label(platform: &str) -> String {
    match platform {
        "cli" => "CLI".to_owned(),
        "api_server" => "API Server".to_owned(),
        "cron" => "Cron".to_owned(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => other.to_owned(),
            }
        }
    }
}

/// Toolsets offered by the interactive checklist for `platform` (registry-backed and
/// platform-scope filtered, matching upstream `_checklist_toolset_keys`).
pub(crate) fn checklist_toolsets(platform: &str) -> Vec<Toolset> {
    hermes_tools::registry::TOOLSETS
        .iter()
        .copied()
        .filter(|toolset| toolset_allowed_for_platform(toolset.name(), platform))
        .collect()
}

pub(crate) fn label(toolset: Toolset) -> &'static str {
    match toolset.name() {
        "todo" => "Task list",
        "clarify" => "Clarifying questions",
        "file" => "Workspace file reads, writes and patches",
        "terminal" => "Local terminal and background processes",
        "code_execution" => "Python code execution with tool RPC",
        "memory" => "Persistent memory",
        "web" => "Web search and extraction",
        "search" => "Web search only (no content extraction/scraping)",
        "vision" => "Image analysis and vision",
        "video" => "Video analysis and understanding",
        "image_gen" => "Creative image generation and editing",
        "video_gen" => "Video generation (text, image and reference)",
        "tts" => "Text-to-speech conversion",
        "stt" => "Speech-to-text transcription",
        "skills" => "Skills list, view and manage",
        "session_search" => "Past conversation search",
        "cronjob" => "Cron job management",
        "delegation" => "Task delegation (subagents)",
        "browser" => "Vault-backed browser autofill",
        "browser-cdp" => "Raw CDP commands and native JS dialogs",
        "browser-use" => "Bounded CDP browser helper scripts",
        "computer_use" => "Desktop screen capture and input control",
        "kanban" => "Kanban board workflow tools",
        "messaging" => "Agent messaging and platform reactions",
        "x_search" => "X (Twitter) Search via xAI",
        "desktop_ui" => "Desktop GUI affordances (preview, panes, tour, theme, tips)",
        "project" => "Desktop Projects (named workspaces)",
        "catalog" => "Catalog plugin and skill installs through the approval card",
        "connections" => "Hosted connector accounts and local MCP servers",
        "onboarding" => "First-run onboarding cards",
        _ => "",
    }
}

fn summary_report(root: &Path) -> Result<()> {
    println!("\n\u{2634} Hermes Tool Configuration");
    println!("  Enable or disable toolsets per platform.\n");
    let raw = read_config(root)?;
    for platform in known_platforms(&raw)? {
        let enabled = enabled_toolsets(&raw, &platform)?;
        let names: Vec<&str> = enabled.iter().map(String::as_str).collect();
        println!(
            "  {platform:<12} {}",
            if names.is_empty() {
                "(none)".to_owned()
            } else {
                names.join(", ")
            }
        );
    }
    println!(
        "\n  Run `hermes tools` to configure interactively; use `hermes tools --summary` for this summary."
    );
    Ok(())
}

/// Platforms shown by the summary and interactive UI: `cli` and `api_server` plus any platform
/// keys already present under `platform_toolsets`.
pub(crate) fn known_platforms(raw: &str) -> Result<Vec<String>> {
    let mut platforms = vec!["cli".to_owned(), "api_server".to_owned()];
    let parsed = doc::parse_document(raw)?;
    if let Some(Value::Object(map)) = doc::get_path(&parsed, "platform_toolsets")? {
        for key in map.keys() {
            if !platforms.contains(key) {
                platforms.push(key.clone());
            }
        }
    }
    Ok(platforms)
}

pub(crate) fn change(root: &Path, platform: &str, names: &[String], enable: bool) -> Result<()> {
    let mut toolset_targets: Vec<&str> = Vec::new();
    let mut mcp_targets: Vec<(&str, &str)> = Vec::new();
    for name in names {
        if let Some((server, tool)) = name.split_once(':') {
            if tool.trim().is_empty() {
                bail!("Invalid MCP target '{name}': expected <server>:<tool>");
            }
            mcp_targets.push((server, tool));
        } else {
            toolset_targets.push(name.as_str());
        }
    }
    let restricted: Vec<&str> = toolset_targets
        .iter()
        .copied()
        .filter(|name| {
            toolset_platform_restrictions(name).is_some()
                && !toolset_allowed_for_platform(name, platform)
        })
        .collect();
    if !restricted.is_empty() {
        let allowed = toolset_platform_restrictions(restricted[0])
            .unwrap_or(&[])
            .join(", ");
        bail!(
            "Toolset '{}' is not available on platform '{platform}' (only: {allowed})",
            restricted[0]
        );
    }
    let known: Vec<&str> = toolset_names().collect();
    let unknown: Vec<&str> = toolset_targets
        .iter()
        .copied()
        .filter(|name| !known.contains(name))
        .collect();
    if !unknown.is_empty() {
        bail!(
            "Unknown toolset '{}'. Valid: {}",
            unknown[0],
            known.join(", ")
        );
    }
    let raw = read_config(root)?;
    let parsed = doc::parse_document(&raw)?;
    let servers = doc::get_path(&parsed, "mcp_servers")?
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (server, _) in &mcp_targets {
        if !servers.contains_key(*server) {
            bail!("MCP server '{server}' not found in config");
        }
    }
    let before_disabled = DisabledToolsets::load(&raw).entries().to_vec();
    let mut enabled = enabled_toolsets(&raw, platform)?;
    let mut changed_toolsets: Vec<String> = Vec::new();
    for name in &toolset_targets {
        let present = enabled.iter().any(|entry| entry == name);
        if enable && !present {
            enabled.push((*name).to_owned());
            changed_toolsets.push((*name).to_owned());
        } else if !enable && present {
            enabled.retain(|entry| entry != name);
            changed_toolsets.push((*name).to_owned());
        }
    }
    let mut updated = raw.clone();
    let mut config_changed = false;
    if !changed_toolsets.is_empty() {
        let list = Value::Array(
            enabled
                .iter()
                .map(|name| Value::String(name.clone()))
                .collect(),
        );
        updated = doc::set_text(
            &updated,
            &format!("platform_toolsets.{platform}"),
            &list,
            false,
        )
        .context("write platform_toolsets")?;
        config_changed = true;
    }
    if enable && !toolset_targets.is_empty() {
        let reconcile_names: Vec<String> = toolset_targets
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        let reconciled = reconcile_disabled_toolsets(&updated, &reconcile_names)?;
        if reconciled != updated {
            updated = reconciled;
            config_changed = true;
        }
    }
    let disabled_changed = DisabledToolsets::load(&updated).entries() != before_disabled.as_slice();

    let mut changed_mcp: Vec<String> = Vec::new();
    for (server, tool) in &mcp_targets {
        let current = doc::parse_document(&updated)?;
        let path = format!("mcp_servers.{server}.tools.exclude");
        let mut exclude: Vec<String> = doc::get_path(&current, &path)?
            .and_then(|value| match value {
                Value::Array(items) => Some(
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        let changed = if enable {
            let before = exclude.len();
            exclude.retain(|entry| entry != tool);
            exclude.len() != before
        } else if exclude.iter().any(|entry| entry == tool) {
            false
        } else {
            exclude.push((*tool).to_owned());
            true
        };
        if changed {
            let value = Value::Array(exclude.into_iter().map(Value::String).collect());
            updated = doc::set_text(&updated, &path, &value, false)
                .with_context(|| format!("write {path}"))?;
            config_changed = true;
            changed_mcp.push(format!("{server}:{tool}"));
        }
    }

    let mut changed_names: Vec<String> = Vec::new();
    for name in names {
        let changed = if name.contains(':') {
            changed_mcp.iter().any(|target| target == name)
        } else {
            changed_toolsets.iter().any(|target| target == name) || (enable && disabled_changed)
        };
        if changed && !changed_names.contains(name) {
            changed_names.push(name.clone());
        }
    }
    if changed_names.is_empty() {
        println!(
            "Nothing changed: {} already {} for {platform}.",
            names.join(", "),
            if enable { "enabled" } else { "disabled" }
        );
        return Ok(());
    }
    if config_changed {
        crate::config_cmd::write_config(root, &updated)?;
    }
    println!(
        "{}: {}",
        if enable { "Enabled" } else { "Disabled" },
        changed_names.join(", ")
    );
    let inert: Vec<&str> = changed_names
        .iter()
        .map(String::as_str)
        .filter(|name| !name.contains(':') && enable && not_offered_from_config(platform, name))
        .collect();
    if !inert.is_empty() {
        let hint = if platform == "cli" {
            " pass `--toolset` to `hermes chat` to use them (with `--workspace` for file, terminal and code_execution)"
        } else {
            " this port's gateway does not offer them yet"
        };
        println!(
            "Note: saved, but this port does not offer {} on {platform} from config;{hint}.",
            inert.join(", ")
        );
    }
    Ok(())
}

/// Record the built-in toolsets this port offers for `platform` (`known_builtin_toolsets`),
/// matching `_save_platform_tools`: an unchecked toolset stays distinguishable from one that
/// shipped after the save.
pub(crate) fn record_known_builtin_toolsets(raw: &str, platform: &str) -> Result<String> {
    let mut names: Vec<String> = toolset_names().map(str::to_owned).collect();
    names.sort();
    let value = Value::Array(names.into_iter().map(Value::String).collect());
    doc::set_text(
        raw,
        &format!("known_builtin_toolsets.{platform}"),
        &value,
        false,
    )
    .context("record known_builtin_toolsets")
}

/// Clear `agent.disabled_toolsets` entries for toolsets just enabled (and subset entries whose
/// tools they cover), preserving every other suppression entry. Mirrors `_save_platform_tools`'s
/// reconciliation (`#49995`, `#134593`). Returns the original text unchanged when nothing clears.
pub(crate) fn reconcile_disabled_toolsets(raw: &str, newly_enabled: &[String]) -> Result<String> {
    let disabled = DisabledToolsets::load(raw);
    let remaining = disabled.remaining_after_enable(newly_enabled);
    if remaining == disabled.entries() {
        return Ok(raw.to_owned());
    }
    let value = Value::Array(remaining.into_iter().map(Value::String).collect());
    doc::set_text(raw, "agent.disabled_toolsets", &value, false)
        .context("reconcile agent.disabled_toolsets")
}

/// `hermes tools terminal`: configured backend, key settings and requirement status.
fn terminal_summary(root: &Path) -> Result<String> {
    let source = read_config(root)?;
    let env = hermes_config::credentials::ProfileEnv::load(root);
    let config = hermes_config::terminal::TerminalConfig::parse_with_env(&source, |name| {
        env.resolve(name, |key| std::env::var(key).ok())
    })
    .context("read terminal settings")?;
    let backend = config.backend.trim();
    let backend = if backend.is_empty() { "local" } else { backend };
    let mut lines = vec![
        "◆ Terminal Backend".to_owned(),
        format!("  Backend: {}", backend),
        format!("  Timeout: {}s", config.timeout),
        format!("  Cwd: {}", config.cwd),
        format!("  Degraded mode: {}", config.degraded_mode),
        format!(
            "  Persistent shell: {} (local={}, ssh={})",
            config.persistent_shell, config.local_persistent, config.ssh_persistent
        ),
        format!("  Sync-back max bytes: {}", config.sync_back_max_bytes),
    ];
    if backend == "ssh" {
        lines.push(format!(
            "  SSH host: {}",
            if config.ssh_host.is_empty() {
                "(not set)"
            } else {
                &config.ssh_host
            }
        ));
        lines.push(format!(
            "  SSH user: {}",
            if config.ssh_user.is_empty() {
                "(not set)"
            } else {
                &config.ssh_user
            }
        ));
        lines.push(format!("  SSH port: {}", config.ssh_port));
        if !config.ssh_key.is_empty() {
            lines.push(format!("  SSH key: {}", config.ssh_key));
        }
        if !config.ssh_agent.is_empty() {
            lines.push(format!("  SSH agent: {}", config.ssh_agent));
        }
        if !config.ssh_options.is_empty() {
            lines.push(format!("  SSH options: {}", config.ssh_options.join(", ")));
        }
    }
    if backend == "docker" {
        lines.push(format!("  Image: {}", config.docker_image));
    }
    if backend == "modal" {
        lines.push(format!("  Modal mode: {}", config.modal_mode));
        lines.push(format!("  Image: {}", config.modal_image));
    }
    if backend == "daytona" {
        lines.push(format!("  Image: {}", config.daytona_image));
    }
    if backend == "vercel_sandbox" {
        lines.push(format!("  Image: {}", config.vercel_image));
        if !config.vercel_runtime.is_empty() {
            lines.push(format!("  Runtime: {}", config.vercel_runtime));
        }
    }
    let report = hermes_exec::check_requirement_report_configured(backend, &config);
    for line in report.detail_lines() {
        lines.push(format!("  {line}"));
    }
    if report.available {
        lines.push("  Requirements: satisfied".to_owned());
    } else {
        lines.push(format!(
            "  Requirements: {}",
            report.reason.unwrap_or_default()
        ));
        if let Some(hint) = report.hint.as_deref()
            && !hint.trim().is_empty()
        {
            lines.push(format!("  Hint: {hint}"));
        }
    }
    Ok(lines.join("\n"))
}

/// The toolsets configured for a platform. An explicit `platform_toolsets.<platform>` list
/// wins, with composite names (`hermes`, `hermes-cli`, `hermes-<platform>`) expanded to the
/// platform default; otherwise the platform default applies. Platform-scoped toolset
/// restrictions and `agent.disabled_toolsets` are applied last, as upstream `_get_platform_tools`
/// does.
pub(crate) fn enabled_toolsets(raw: &str, platform: &str) -> Result<Vec<String>> {
    let mut enabled = match hermes_config::toolsets::platform_toolsets(raw, platform)
        .context("read platform_toolsets")?
    {
        None => platform_default(platform, raw),
        Some(list) => {
            let mut enabled: Vec<String> = Vec::new();
            for name in list {
                let expanded = if is_platform_meta(platform, &name) {
                    platform_default(platform, raw)
                } else {
                    vec![name]
                };
                for name in expanded {
                    if !enabled.contains(&name) {
                        enabled.push(name);
                    }
                }
            }
            enabled
        }
    };
    enabled.retain(|name| toolset_allowed_for_platform(name, platform));
    DisabledToolsets::load(raw).retain_enabled(&mut enabled);
    Ok(enabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_cli_toolsets_match_the_registry_defaults() {
        let enabled = enabled_toolsets("", "cli").unwrap();
        assert_eq!(
            enabled,
            [
                "todo",
                "clarify",
                "memory",
                "skills",
                "cronjob",
                "delegation"
            ]
        );
    }

    #[test]
    fn configured_media_toolsets_join_the_cli_defaults() {
        let raw = "image_gen:\n  provider: fal\ntts:\n  provider: openai\nauxiliary:\n  vision:\n    provider: openai\n    model: vision-model\n";
        let enabled = enabled_toolsets(raw, "cli").unwrap();
        for expected in ["vision", "image_gen", "tts"] {
            assert!(enabled.iter().any(|name| name == expected), "{enabled:?}");
        }
        // Unconfigured profiles keep the legacy snapshots, and an explicit list still wins.
        assert!(
            !enabled_toolsets("", "cli")
                .unwrap()
                .contains(&"vision".to_owned())
        );
        let explicit = enabled_toolsets("platform_toolsets:\n  cli: [todo]\n", "cli").unwrap();
        assert_eq!(explicit, ["todo"]);
        assert_eq!(
            enabled_toolsets("platform_toolsets:\n  api_server: [todo]\n", "api_server").unwrap(),
            ["todo"]
        );
    }

    #[test]
    fn media_toolset_labels_describe_the_extended_surfaces() {
        assert_eq!(
            label(Toolset::IMAGE_GEN),
            "Creative image generation and editing"
        );
        assert_eq!(
            label(Toolset::VIDEO_GEN),
            "Video generation (text, image and reference)"
        );
        assert_eq!(label(Toolset::TTS), "Text-to-speech conversion");
        assert_eq!(label(Toolset::STT), "Speech-to-text transcription");
    }

    #[test]
    fn defaults_follow_what_each_runtime_offers() {
        assert_eq!(
            enabled_toolsets("", "cli").unwrap(),
            hermes_tools::cli_default_toolsets("")
                .unwrap()
                .into_iter()
                .map(|toolset| toolset.name().to_owned())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            enabled_toolsets("", "api_server").unwrap(),
            ["todo", "memory", "skills", "web", "cronjob", "delegation"]
        );
    }

    #[test]
    fn composite_names_expand_and_keep_other_entries() {
        let raw = "platform_toolsets:\n  cli: [hermes-cli, file]\n";
        assert_eq!(
            enabled_toolsets(raw, "cli").unwrap(),
            [
                "todo",
                "clarify",
                "memory",
                "skills",
                "cronjob",
                "delegation",
                "file"
            ]
        );
        let raw = "platform_toolsets:\n  api_server: [hermes-api-server]\n";
        assert_eq!(
            enabled_toolsets(raw, "api_server").unwrap(),
            ["todo", "memory", "skills", "web", "cronjob", "delegation"]
        );
    }

    #[test]
    fn terminal_summary_reports_backend_and_requirements() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "terminal:\n  backend: ssh\n  timeout: 45\n  ssh_key: /keys/id\n  ssh_agent: /run/agent.sock\n  ssh_options: [ServerAliveInterval=15]\n",
        )
        .unwrap();
        let text = terminal_summary(dir.path()).unwrap();
        assert!(text.contains("Backend: ssh"), "{text}");
        assert!(text.contains("Timeout: 45s"), "{text}");
        assert!(text.contains("SSH host: (not set)"), "{text}");
        assert!(text.contains("SSH key: /keys/id"), "{text}");
        assert!(text.contains("SSH agent: /run/agent.sock"), "{text}");
        assert!(
            text.contains("SSH options: ServerAliveInterval=15"),
            "{text}"
        );
        assert!(text.contains("SSH target: (not configured)"), "{text}");
        assert!(text.contains("Degraded mode: warn"), "{text}");
        assert!(
            text.contains("SSH host and user are not configured"),
            "{text}"
        );
        std::fs::write(
            dir.path().join("config.yaml"),
            "terminal:\n  backend: local\n  local_persistent: false\n",
        )
        .unwrap();
        let text = terminal_summary(dir.path()).unwrap();
        assert!(text.contains("Backend: local"), "{text}");
        assert!(text.contains("Requirements: satisfied"), "{text}");
    }

    #[test]
    fn explicit_platform_lists_win() {
        let raw = "platform_toolsets:\n  api_server: [todo, file]\n";
        assert_eq!(
            enabled_toolsets(raw, "api_server").unwrap(),
            ["todo", "file"]
        );
    }

    #[test]
    fn platform_restrictions_drop_discord_outside_discord() {
        let raw = "platform_toolsets:\n  telegram: [discord, todo]\n  discord: [discord, todo]\n";
        assert_eq!(enabled_toolsets(raw, "telegram").unwrap(), ["todo"]);
        assert_eq!(
            enabled_toolsets(raw, "discord").unwrap(),
            ["discord", "todo"]
        );
    }

    #[test]
    fn disabled_toolsets_and_list_literals_gate_resolved_names() {
        let raw = "platform_toolsets:\n  cli: '[\"todo\", \"memory\", \"web\"]'\nagent:\n  disabled_toolsets: \"['memory']\"\n";
        assert_eq!(enabled_toolsets(raw, "cli").unwrap(), ["todo", "web"]);
    }

    #[test]
    fn enabling_reconciles_the_global_suppression_list() {
        let raw = "agent:\n  disabled_toolsets: [web, memory]\n";
        let updated = reconcile_disabled_toolsets(raw, &["web".to_owned()]).unwrap();
        let parsed = doc::parse_document(&updated).unwrap();
        let disabled = doc::get_path(&parsed, "agent.disabled_toolsets").unwrap();
        let expected = Value::Array(vec![Value::String("memory".to_owned())]);
        assert_eq!(disabled, Some(&expected));
    }
}
