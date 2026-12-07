//! `hermes status` — a one-screen component status with a full report.
//!
//! Mirrors the pinned upstream `hermes_cli/status.py` summary and the sections the port can
//! back: environment, terminal, API keys, platforms, cron and sessions. Gateway process
//! liveness, auth providers, Nous gateway state and deep connectivity probes remain gaps.

use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_config::terminal::TerminalConfig;
use hermes_tools::profile_config::read_config;
use serde_json::Value;

use crate::dump_cmd::{API_KEYS, PLATFORM_ENV, cron_summary, skill_count};

fn kv(label: &str, value: &str) {
    println!("  {label:<14}{value}");
}

fn configured(env: &ProfileEnv, name: &str) -> bool {
    env.resolve(name, |name| std::env::var(name).ok())
        .is_some_and(|value| !value.trim().is_empty())
}

fn model_label(config: &Value) -> String {
    doc::get_path(config, "model.default")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .filter(|model| !model.trim().is_empty())
        .or_else(|| {
            // Upstream's default `model` is the empty string; a bare string names the model.
            doc::get_path(config, "model")
                .ok()
                .flatten()
                .and_then(Value::as_str)
                .filter(|model| !model.trim().is_empty())
        })
        .unwrap_or("(not set)")
        .to_owned()
}

fn provider_label(config: &Value) -> String {
    doc::get_path(config, "model.provider")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .filter(|provider| !provider.trim().is_empty())
        .unwrap_or("(auto)")
        .to_owned()
}

fn present(root: &Path, name: &str) -> bool {
    root.join(name).is_file()
}

/// Print the summary, and with `full`/`deep` every ported section.
pub fn run(root: &Path, full: bool, deep: bool) -> Result<()> {
    let source = read_config(root)?;
    let config = doc::merged_config(&source).unwrap_or(Value::Null);
    let env = ProfileEnv::load(root);

    println!("┌─────────────────────────────────────────────────────────┐");
    println!("│                 ☤ Hermes Agent Status                  │");
    println!("└─────────────────────────────────────────────────────────┘");
    println!();
    kv("Model:", &model_label(&config));
    kv("Provider:", &provider_label(&config));
    let providers = API_KEYS
        .iter()
        .filter(|(name, _)| configured(&env, name))
        .map(|(_, label)| *label)
        .collect::<Vec<_>>();
    let provider_text = if providers.is_empty() {
        "none connected".to_owned()
    } else {
        providers.join(", ")
    };
    kv("Providers:", &provider_text);
    kv(
        "Gateway:",
        "unknown (no process liveness tracking in this port)",
    );
    let platforms = PLATFORM_ENV
        .iter()
        .filter(|(_, name)| configured(&env, name))
        .map(|(platform, _)| *platform)
        .collect::<Vec<_>>();
    let platform_text = if platforms.is_empty() {
        "none configured".to_owned()
    } else {
        platforms.join(", ")
    };
    kv("Platforms:", &platform_text);
    kv("Jobs:", &cron_summary(root));

    if full || deep {
        println!();
        println!("◆ Environment");
        kv("Profile:", &root.display().to_string());
        kv(
            "config.yaml:",
            if present(root, "config.yaml") {
                "exists"
            } else {
                "not found"
            },
        );
        kv(
            ".env:",
            if present(root, ".env") {
                "exists"
            } else {
                "not found"
            },
        );
        kv("Model:", &model_label(&config));
        kv("Provider:", &provider_label(&config));
        kv("Skills:", &skill_count(root).to_string());

        let terminal = TerminalConfig::parse(&source).context("read terminal settings")?;
        println!();
        println!("◆ Terminal");
        kv("Backend:", &terminal.backend);
        kv("Timeout:", &format!("{}s", terminal.timeout));
        kv("Cwd:", &terminal.cwd);

        println!();
        println!("◆ API Keys");
        for (name, label) in API_KEYS {
            kv(
                &format!("{label}:"),
                if configured(&env, name) {
                    "configured"
                } else {
                    "not configured"
                },
            );
        }

        println!();
        println!("◆ Platforms");
        if platforms.is_empty() {
            kv("Platforms:", "none configured");
        } else {
            for platform in &platforms {
                kv(&format!("{platform}:"), "configured");
            }
        }

        println!();
        println!("◆ Cron");
        kv("Jobs:", &cron_summary(root));

        println!();
        println!("◆ Sessions");
        match hermes_sqlite::session_stats(root) {
            Ok(stats) => {
                kv("Sessions:", &stats.sessions.to_string());
                kv("Messages:", &stats.messages.to_string());
                if stats.database_bytes > 0 {
                    kv(
                        "Database:",
                        &format!("{:.1} MB", stats.database_bytes as f64 / 1024.0 / 1024.0),
                    );
                }
            }
            // A busy store (an open SQLite sidecar) is not an empty one: say why.
            Err(error) => kv("Sessions:", &format!("unavailable ({error})")),
        }

        if deep {
            println!();
            println!("◆ Deep checks");
            kv("Probes:", "not ported in this build");
        }
    } else {
        println!("  Run 'hermes status --full' for every section");
    }
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_default_model_reads_as_not_set() {
        let merged = doc::merged_config("").unwrap();
        assert_eq!(model_label(&merged), "(not set)");
        let merged = doc::merged_config("model: some-model\n").unwrap();
        assert_eq!(model_label(&merged), "some-model");
        let merged = doc::merged_config("model:\n  default: other\n").unwrap();
        assert_eq!(model_label(&merged), "other");
    }
}
