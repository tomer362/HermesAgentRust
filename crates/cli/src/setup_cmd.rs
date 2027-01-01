//! Bounded `hermes setup` wizard surface: `model`, `agent`, `telemetry`, `terminal` and `tools`
//! sections, `--portal` one-shot Nous setup, `--reset` with a pre-setup backup and
//! non-interactive guidance.
//!
//! Mirrors the ports of `hermes_cli/setup.py` that are backed by the configuration crate, the
//! interactive model picker, the terminal backend wizard and the numbered tools UI. Sections
//! whose subsystems are not ported yet (`tts`, `gateway`) fail with an explicit message instead
//! of silently doing nothing.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use hermes_config::document as doc;
use hermes_tools::profile_config::read_config;
use serde_json::Value;

use crate::model_cmd::ModelOptions;
use crate::model_setup::NousLoginOptions;
use crate::prompt::Console;

#[derive(Clone, Debug, Default)]
pub struct SetupOptions {
    pub section: Option<String>,
    pub non_interactive: bool,
    pub reset: bool,
    pub reconfigure: bool,
    pub quick: bool,
    pub portal: bool,
}

const DOCS_BASE: &str = "https://hermes-agent.nousresearch.com/docs";

pub async fn run(root: &Path, options: SetupOptions) -> Result<()> {
    let mut console = Console::stdio();
    run_with_console(root, options, &mut console).await
}

pub async fn run_with_console(
    root: &Path,
    options: SetupOptions,
    console: &mut Console<'_>,
) -> Result<()> {
    let backup = backup_config(root)?;
    if options.reset {
        let latest = doc::get_path(doc::defaults(), "_config_version")
            .ok()
            .flatten()
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let content = format!("_config_version: {latest}\n");
        crate::config_cmd::write_config(root, &content)?;
        console.line("Configuration reset to defaults.");
        if let Some(path) = &backup {
            console.line(format!("Previous config backed up to: {}", path.display()));
        }
    }
    if options.non_interactive {
        print_noninteractive_guidance(console, None);
        return Ok(());
    }
    let nous = NousLoginOptions::default();
    if options.portal {
        print_header(console, "Nous Portal (one-shot)");
        console.line("One subscription, 300+ models, plus the Tool Gateway:");
        console.line("web search, image generation, TTS, browser automation \u{2014} all routed through your Nous Portal sub.");
        console.blank();
        match crate::model_setup::run_nous_portal(root, &nous, console).await? {
            Some(selection) => {
                crate::model_cmd::save_model_selection(root, &selection)?;
                console.line(format!(
                    "Default model set to: {} (via Nous Portal)",
                    selection.model
                ));
                console.blank();
                console.line("Portal setup complete.");
                console.line("  Run `hermes portal info` to inspect routing.");
                console.line("  Run `hermes` to start chatting.");
            }
            None => {
                console.line("  Setup cancelled.");
                console.line("  You can retry later with `hermes portal`.");
            }
        }
        return Ok(());
    }
    if let Some(section) = options.section.as_deref() {
        return run_section(root, section, console).await;
    }
    if options.reconfigure || options.quick {
        // Both flags are compatibility spellings for the existing-install wizard; the bounded
        // wizard begins with the model flow on fresh installs too.
    }
    print_banner(
        console,
        &[
            "\u{2502}             \u{2624} Hermes Agent Setup Wizard                \u{2502}",
            "\u{251c}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2502}",
            "\u{2502}  Let's configure your Hermes Agent installation.       \u{2502}",
            "\u{2502}  Press Ctrl+C at any time to exit.                     \u{2502}",
        ],
    );
    console.line(format!(
        "Config file:  {}",
        root.join("config.yaml").display()
    ));
    console.line(format!("Secrets file: {}", root.join(".env").display()));
    console.line(format!("Data folder:  {}", root.display()));
    console.blank();
    if console.is_tty() {
        crate::migrate_agent_setup::offer_agent_import(root, console, true)?;
    }
    run_section(root, "model", console).await?;
    if let Some(path) = &backup
        && path.exists()
    {
        console.line(format!("Previous config backed up to: {}", path.display()));
        console.line("If setup changed a value you customized, restore it with:");
        console.line(format!(
            "  cp {} {}",
            path.display(),
            root.join("config.yaml").display()
        ));
    }
    console.line("Setup complete. Run `hermes setup <section>` for more sections.");
    Ok(())
}

fn print_header(console: &mut Console<'_>, title: &str) {
    console.blank();
    console.line(format!("\u{25c6} {title}"));
}

fn print_banner(console: &mut Console<'_>, lines: &[&str]) {
    console.blank();
    console.line("\u{250c}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2502}");
    for line in lines {
        console.line(*line);
    }
    console.line("\u{2514}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2502}");
}

fn print_noninteractive_guidance(console: &mut Console<'_>, reason: Option<&str>) {
    console.blank();
    console.line("\u{2624} Hermes Setup \u{2014} Non-interactive mode");
    console.blank();
    if let Some(reason) = reason {
        console.line(format!("  {reason}"));
    }
    console.line("  The interactive wizard cannot be used here.");
    console.blank();
    console.line("  Configure Hermes using environment variables or config commands:");
    console.line("    hermes config set model.provider custom");
    console.line("    hermes config set model.base_url http://localhost:8080/v1");
    console.line("    hermes config set model.default your-model-name");
    console.blank();
    console.line(
        "  Or set OPENROUTER_API_KEY (OpenRouter) / OPENAI_API_KEY (OpenAI) in your environment.",
    );
    console.line("  Run 'hermes setup' in an interactive terminal to use the full wizard.");
    console.blank();
}

async fn run_section(root: &Path, section: &str, console: &mut Console<'_>) -> Result<()> {
    match section {
        "model" => {
            print_header(console, "Inference Provider");
            console.line("   Choose how to connect to your main chat model.");
            console.line(format!("   Guide: {DOCS_BASE}/integrations/providers"));
            console.blank();
            crate::model_cmd::run_with_console(root, ModelOptions::default(), console).await?;
            console.blank();
            console.line("Model & Provider configuration complete!");
            Ok(())
        }
        "agent" => {
            print_header(console, "Agent Settings");
            console.line(format!("   Guide: {DOCS_BASE}/user-guide/configuration"));
            console.blank();
            setup_agent(root, console)?;
            console.blank();
            console.line("Agent Settings configuration complete!");
            Ok(())
        }
        "telemetry" => {
            print_header(console, "Shared Metrics");
            setup_telemetry(root, console)?;
            console.blank();
            console.line("Shared Metrics configuration complete!");
            Ok(())
        }
        "terminal" => {
            print_header(console, "Terminal Backend");
            crate::setup_terminal::run(root, console).await?;
            console.blank();
            console.line("Terminal Backend configuration complete!");
            Ok(())
        }
        "tools" => {
            print_header(console, "Tools");
            crate::tools_ui::run_with_console(root, console)?;
            console.blank();
            console.line("Tools configuration complete!");
            Ok(())
        }
        "tts" | "gateway" => {
            bail!("hermes setup {section} is not ported yet")
        }
        other => bail!(
            "Unknown setup section: {other}. Available sections: model, tts, terminal, gateway, tools, telemetry, agent"
        ),
    }
}

fn setup_agent(root: &Path, console: &mut Console<'_>) -> Result<()> {
    let source = read_config(root)?;
    let merged = doc::merged_config_for_profile(root, &source)?;
    let current_max = doc::get_path(&merged, "agent.max_turns")
        .ok()
        .flatten()
        .and_then(Value::as_i64)
        .unwrap_or(90);
    console.line("Maximum tool-calling iterations per conversation.");
    console.line("Higher = more complex tasks, but costs more tokens.");
    console.line(format!(
        "Press Enter to keep {current_max}. Use 90 for most tasks or 150+ for open exploration."
    ));
    let max_input = console
        .ask(&format!("Max iterations [{current_max}]: "))
        .unwrap_or_default();
    let mut updated = source.clone();
    let max_value = if max_input.is_empty() {
        Some(current_max)
    } else {
        max_input.parse::<i64>().ok()
    };
    match max_value {
        Some(value) if value > 0 => {
            updated = doc::set_text(
                &updated,
                "agent.max_turns",
                &Value::Number(value.into()),
                false,
            )
            .context("write agent.max_turns")?;
            console.line(format!("\u{2713} Max iterations set to {value}"));
        }
        _ => console.line("\u{26a0} Invalid number, keeping current value"),
    }

    console.blank();
    console.line("Tool Progress Display");
    console.line("Controls how much tool activity is shown (CLI and messaging).");
    console.line("  off     \u{2014} Silent, just the final response");
    console.line("  new     \u{2014} Show tool name only when it changes (less noise)");
    console.line("  all     \u{2014} Show every tool call with a short preview");
    console.line("  verbose \u{2014} Full args, results, and debug logs");
    console.line("  log     \u{2014} Silent in chat; write every tool call to ~/.hermes/logs/tool_calls.log (gateway only)");
    let current_mode = doc::get_path(&merged, "display.tool_progress")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let label = if current_mode.is_empty() {
        "Tool progress mode (Enter keeps per-platform defaults)".to_owned()
    } else {
        format!("Tool progress mode [{current_mode}]")
    };
    let mode_input = console.ask(&format!("{label}: ")).unwrap_or_default();
    let mode = if mode_input.is_empty() {
        current_mode.clone()
    } else {
        mode_input.to_lowercase()
    };
    if mode.is_empty() && current_mode.is_empty() {
        console.line("  Keeping each platform's default tool progress");
    } else if matches!(mode.as_str(), "off" | "new" | "all" | "verbose" | "log") {
        updated = doc::set_text(
            &updated,
            "display.tool_progress",
            &Value::String(mode.clone()),
            false,
        )
        .context("write display.tool_progress")?;
        console.line(format!("\u{2713} Tool progress set to: {mode}"));
    } else {
        console.line(format!(
            "\u{26a0} Unknown mode '{}', keeping '{}'",
            mode_input,
            if current_mode.is_empty() {
                "per-platform defaults"
            } else {
                &current_mode
            }
        ));
    }

    print_header(console, "Context Compression");
    console.line("Automatically summarizes old messages when context gets too long.");
    console.line("Higher threshold = compress later (use more context). Lower = compress sooner.");
    let current_threshold = doc::get_path(&merged, "compression.threshold")
        .ok()
        .flatten()
        .and_then(Value::as_f64)
        .unwrap_or(0.50);
    let threshold_input = console
        .ask(&format!(
            "Compression threshold (0.5-0.95) [{current_threshold}]: "
        ))
        .unwrap_or_default();
    let threshold = if threshold_input.is_empty() {
        Some(current_threshold)
    } else {
        threshold_input.parse::<f64>().ok()
    };
    updated = doc::set_text(&updated, "compression.enabled", &Value::Bool(true), false)
        .context("write compression.enabled")?;
    let final_threshold = match threshold {
        Some(value) if (0.5..=0.95).contains(&value) => {
            updated = doc::set_text(
                &updated,
                "compression.threshold",
                &serde_json::json!(value),
                false,
            )
            .context("write compression.threshold")?;
            value
        }
        _ => current_threshold,
    };
    console.line(format!(
        "\u{2713} Context compression threshold set to {final_threshold}"
    ));
    crate::config_cmd::write_config(root, &updated)?;
    Ok(())
}

/// `(collection_enabled, send_enabled)` from a merged config document
/// (`tools_config.py::_shared_metrics_state`).
pub(crate) fn shared_metrics_state(config: &Value) -> (bool, bool) {
    let enabled = doc::get_path(config, "telemetry.shared_metrics.enabled")
        .ok()
        .flatten()
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let send = doc::get_path(config, "telemetry.shared_metrics.send")
        .ok()
        .flatten()
        .and_then(Value::as_bool)
        .unwrap_or(false);
    (enabled, send)
}

/// Menu row for shared metrics (`tools_config.py::_shared_metrics_menu_label`): collect-only
/// profiles keep their state and are named rather than shown as off.
pub(crate) fn shared_metrics_label(config: &Value) -> String {
    let (enabled, send) = shared_metrics_state(config);
    let state = if !enabled {
        "off"
    } else if send {
        "sending to Nous"
    } else {
        "collecting locally"
    };
    format!("Configure shared metrics  ({state})")
}

/// The explanation lines printed by `setup_telemetry` and the `hermes tools` menu row.
pub(crate) fn shared_metrics_intro() -> [&'static str; 3] {
    [
        "Shared metrics contain only bounded counters (activity, session length,",
        "outcomes, error classes, model routes and token totals); never prompts,",
        "files, paths or setting values.",
    ]
}

/// Persist the shared-metrics collection/sending consent toggles through the comment-preserving
/// editor (`setup_telemetry` / `tools_config._configure_shared_metrics_interactive`).
pub(crate) fn apply_shared_metrics(root: &Path, share: bool) -> Result<()> {
    let source = read_config(root)?;
    let mut updated = doc::set_text(
        &source,
        "telemetry.shared_metrics.enabled",
        &Value::Bool(share),
        false,
    )
    .context("write telemetry.shared_metrics.enabled")?;
    updated = doc::set_text(
        &updated,
        "telemetry.shared_metrics.send",
        &Value::Bool(share),
        false,
    )
    .context("write telemetry.shared_metrics.send")?;
    crate::config_cmd::write_config(root, &updated)
}

fn setup_telemetry(root: &Path, console: &mut Console<'_>) -> Result<()> {
    let source = read_config(root)?;
    let merged = doc::merged_config_for_profile(root, &source)?;
    let (enabled, send) = shared_metrics_state(&merged);
    let sharing = enabled && send;
    let lines = shared_metrics_intro();
    for line in lines {
        console.line(line);
    }
    console.blank();
    let default_str = if sharing { "Y/n" } else { "y/N" };
    let answer = console
        .ask(&format!("Send shared metrics to Nous? [{default_str}]: "))
        .unwrap_or_default()
        .to_lowercase();
    let share = match answer.as_str() {
        "" => sharing,
        "y" | "yes" => true,
        "n" | "no" => false,
        _ => sharing,
    };
    apply_shared_metrics(root, share)?;
    if share {
        console.line("\u{2713} Shared metrics sent to Nous once a day.");
    } else {
        console.line("Shared metrics off.");
    }
    Ok(())
}

/// Back up the raw config before setup mutates it (`config_backups.backup_config` shape).
fn backup_config(root: &Path) -> Result<Option<PathBuf>> {
    let path = root.join("config.yaml");
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(None);
    };
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let directory = root.join("backups").join("config");
    fs::create_dir_all(&directory)?;
    let backup = directory.join(format!("config-{stamp}.yaml"));
    fs::write(&backup, text)?;
    Ok(Some(backup))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "model:\n  default: old\n  provider: deepseek\n",
        )
        .unwrap();
        dir
    }

    #[test]
    fn reset_backs_up_and_restores_defaults_before_guidance() {
        let profile = profile();
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(std::io::Cursor::new(b"".as_slice())),
                Box::new(&mut output),
            );
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime
                .block_on(run_with_console(
                    profile.path(),
                    SetupOptions {
                        non_interactive: true,
                        reset: true,
                        ..SetupOptions::default()
                    },
                    &mut console,
                ))
                .unwrap();
        }
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Configuration reset to defaults."), "{text}");
        assert!(text.contains("Previous config backed up to:"), "{text}");
        assert!(text.contains("Non-interactive mode"), "{text}");
        let backups = std::fs::read_dir(profile.path().join("backups/config"))
            .unwrap()
            .count();
        assert_eq!(backups, 1);
        let stored = doc::parse_document(
            &std::fs::read_to_string(profile.path().join("config.yaml")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            stored["_config_version"],
            doc::defaults()["_config_version"]
        );
        assert!(stored.get("model").is_none(), "{stored}");
    }
}
