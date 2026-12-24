//! `hermes tools` — list and configure the enabled toolsets per platform.
//!
//! Mirrors the pinned upstream `hermes_cli/subcommands/tools.py` list/enable/disable paths
//! (`hermes_cli/tools_config_mcp.py::tools_disable_enable_command`). The interactive
//! configuration UI and `post-setup` hooks remain unported; the port only knows the toolsets
//! its registry implements.

use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use hermes_config::document as doc;
use hermes_tools::registry::{Toolset, toolset_names};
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
        None => summary_report(root),
        Some(ToolsAction::List { platform }) => list(root, &platform),
        Some(ToolsAction::Enable { names, platform }) => change(root, &platform, &names, true),
        Some(ToolsAction::Disable { names, platform }) => change(root, &platform, &names, false),
        Some(ToolsAction::PostSetup { key }) => {
            bail!(
                "`hermes tools post-setup {key}` is not ported yet: it needs the provider install hooks."
            )
        }
        Some(ToolsAction::Terminal) => {
            println!("{}", terminal_summary(root)?);
            Ok(())
        }
    }?;
    if summary && had_action {
        summary_report(root)?;
    }
    Ok(())
}

fn list(root: &Path, platform: &str) -> Result<()> {
    let raw = read_config(root)?;
    let enabled = enabled_toolsets(&raw, platform)?;
    println!("Built-in toolsets ({platform}):");
    for toolset in hermes_tools::registry::TOOLSETS {
        let name = toolset.name();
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
    }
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
    match platform {
        "cli" => !CLI_OFFERED.contains(&name),
        "api_server" => !API_SERVER_OFFERED.contains(&name),
        _ => false,
    }
}

/// What `hermes_tools::cli_default_toolsets` can return.
const CLI_OFFERED: [&str; 6] = [
    "todo",
    "clarify",
    "memory",
    "skills",
    "cronjob",
    "delegation",
];
/// What the gateway's `gateway_tools` can return.
const API_SERVER_OFFERED: [&str; 6] = ["todo", "memory", "skills", "web", "cronjob", "delegation"];

/// The toolsets a platform gets when `platform_toolsets.<platform>` is absent, as the port's
/// runtimes resolve them (upstream's `hermes-<platform>` default, cut to what is ported).
fn platform_default(platform: &str) -> Vec<String> {
    match platform {
        "cli" => CLI_OFFERED.iter().map(|name| (*name).to_owned()).collect(),
        "api_server" => API_SERVER_OFFERED
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        _ => toolset_names().map(str::to_owned).collect(),
    }
}

/// Whether `name` is a composite toolset that stands for the platform default.
fn is_platform_meta(platform: &str, name: &str) -> bool {
    matches!(name, "hermes" | "hermes-cli")
        || name == format!("hermes-{}", platform.replace('_', "-"))
}

fn label(toolset: Toolset) -> &'static str {
    match toolset.name() {
        "todo" => "Task list",
        "clarify" => "Clarifying questions",
        "file" => "Workspace file reads, writes and patches",
        "terminal" => "Local terminal and background processes",
        "code_execution" => "Python code execution with tool RPC",
        "memory" => "Persistent memory",
        "web" => "Web search and extraction",
        "vision" => "Image analysis and vision",
        "video" => "Video analysis",
        "image_gen" => "Image generation",
        "video_gen" => "Video generation",
        "tts" => "Text-to-speech",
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
    let mut platforms = vec!["cli".to_owned(), "api_server".to_owned()];
    let parsed = doc::parse_document(&raw)?;
    if let Some(Value::Object(map)) = doc::get_path(&parsed, "platform_toolsets")? {
        for key in map.keys() {
            if !platforms.contains(key) {
                platforms.push(key.clone());
            }
        }
    }
    for platform in platforms {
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
        "\n  Interactive tool configuration is not ported yet; use `hermes tools list|enable|disable`."
    );
    Ok(())
}

fn change(root: &Path, platform: &str, names: &[String], enable: bool) -> Result<()> {
    let known: Vec<&str> = toolset_names().collect();
    let unknown: Vec<&str> = names
        .iter()
        .map(String::as_str)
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
    let mut enabled = enabled_toolsets(&raw, platform)?;
    let mut changed = Vec::new();
    for name in names {
        let present = enabled.contains(name);
        if enable && !present {
            enabled.push(name.clone());
            changed.push(name.clone());
        } else if !enable && present {
            enabled.retain(|entry| entry != name);
            changed.push(name.clone());
        }
    }
    if changed.is_empty() {
        println!(
            "Nothing changed: {} already {} for {platform}.",
            names.join(", "),
            if enable { "enabled" } else { "disabled" }
        );
        return Ok(());
    }
    let list = Value::Array(
        enabled
            .iter()
            .map(|name| Value::String(name.clone()))
            .collect(),
    );
    let updated = doc::set_text(&raw, &format!("platform_toolsets.{platform}"), &list, false)
        .context("write platform_toolsets")?;
    crate::config_cmd::write_config(root, &updated)?;
    println!(
        "{}: {}",
        if enable { "Enabled" } else { "Disabled" },
        changed.join(", ")
    );
    let inert: Vec<&str> = changed
        .iter()
        .map(String::as_str)
        .filter(|name| enable && not_offered_from_config(platform, name))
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
    match hermes_exec::check_requirements_configured(backend, &config) {
        Ok(()) => lines.push("  Requirements: satisfied".to_owned()),
        Err(error) => lines.push(format!("  Requirements: {error}")),
    }
    Ok(lines.join("\n"))
}

/// The toolsets configured for a platform. An explicit `platform_toolsets.<platform>` list
/// wins, with composite names (`hermes`, `hermes-cli`, `hermes-<platform>`) expanded to the
/// platform default; otherwise the platform default applies.
fn enabled_toolsets(raw: &str, platform: &str) -> Result<Vec<String>> {
    let Some(list) = hermes_config::toolsets::platform_toolsets(raw, platform)
        .context("read platform_toolsets")?
    else {
        return Ok(platform_default(platform));
    };
    let mut enabled: Vec<String> = Vec::new();
    for name in list {
        let expanded = if is_platform_meta(platform, &name) {
            platform_default(platform)
        } else {
            vec![name]
        };
        for name in expanded {
            if !enabled.contains(&name) {
                enabled.push(name);
            }
        }
    }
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
            "terminal:\n  backend: ssh\n  timeout: 45\n",
        )
        .unwrap();
        let text = terminal_summary(dir.path()).unwrap();
        assert!(text.contains("Backend: ssh"), "{text}");
        assert!(text.contains("Timeout: 45s"), "{text}");
        assert!(text.contains("SSH host: (not set)"), "{text}");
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
}
