//! `hermes status` — a one-screen component status with a full report.
//!
//! Mirrors the pinned upstream `hermes_cli/status.py` summary and the sections the port can
//! back: environment, terminal, API keys, auth providers, Nous Tool Gateway, platforms, cron,
//! sessions, a gateway health probe and bounded deep probes (`status_probes`; see
//! `docs/parity/STATUS_DEEP_PROBES_PARITY.md`). PID/lock liveness and plugin-registered
//! platform/terminal probes remain gaps.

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

fn configured(root: &Path, env: &ProfileEnv, name: &str) -> bool {
    env.resolve(name, |name| std::env::var(name).ok())
        .is_some_and(|value| !value.trim().is_empty())
        || crate::dump_cmd::pool_holds_credential(root, name)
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
pub async fn run(root: &Path, full: bool, deep: bool) -> Result<()> {
    let source = read_config(root)?;
    let config = doc::merged_config(&source).unwrap_or(Value::Null);
    let env = ProfileEnv::load(root);

    println!("┌─────────────────────────────────────────────────────────┐");
    println!("│                 ☤ Hermes Agent Status                  │");
    println!("└─────────────────────────────────────────────────────────┘");
    println!();
    if let Some(reply) = hermes_config::estop::paused_reply(root) {
        println!("{reply}");
        println!();
    }
    kv("Model:", &model_label(&config));
    kv("Provider:", &provider_label(&config));
    let providers = API_KEYS
        .iter()
        .filter(|(name, _)| configured(root, &env, name))
        .map(|(_, label)| *label)
        .collect::<Vec<_>>();
    let provider_text = if providers.is_empty() {
        "none connected".to_owned()
    } else {
        providers.join(", ")
    };
    kv("Providers:", &provider_text);
    kv("Gateway:", &crate::gateway_status::probe(root).await);
    let mut platforms = PLATFORM_ENV
        .iter()
        .filter(|(_, name)| configured(root, &env, name))
        .map(|(platform, _)| (*platform).to_owned())
        .collect::<Vec<_>>();
    for platform in crate::dump_cmd::config_platforms(&config) {
        if !platforms.contains(&platform) {
            platforms.push(platform);
        }
    }
    let platform_text = if platforms.is_empty() {
        "none configured".to_owned()
    } else {
        platforms.join(", ")
    };
    kv("Platforms:", &platform_text);
    kv("Jobs:", &cron_summary(root));

    // Network probes only run for `--deep`; `--full` derives the local Nous Tool Gateway state
    // without touching the network. Both reuse the same configured-platform list as the summary.
    let probe_report = if deep {
        Some(crate::status_probes::deep_report(root, &config, &env, &platforms).await)
    } else if full {
        Some(crate::status_probes::local_report(root, &config, &env))
    } else {
        None
    };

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
        let backend = env
            .resolve("TERMINAL_ENV", |name| std::env::var(name).ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| terminal.backend.clone());
        println!();
        println!("◆ Terminal");
        kv("Backend:", &backend);
        kv("Timeout:", &format!("{}s", terminal.timeout));
        kv("Cwd:", &terminal.cwd);

        println!();
        println!("◆ API Keys");
        for (name, label) in API_KEYS {
            kv(
                &format!("{label}:"),
                if configured(root, &env, name) {
                    "configured"
                } else {
                    "not configured"
                },
            );
        }

        println!();
        println!("◆ Auth Providers");
        let store = auth_store(root);
        let mut providers = store
            .as_ref()
            .and_then(|store| store.get("providers"))
            .and_then(serde_json::Value::as_object)
            .map(|providers| providers.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        if let Some(pool) = store
            .as_ref()
            .and_then(|store| store.get("credential_pool"))
            .and_then(serde_json::Value::as_object)
        {
            for name in pool.keys() {
                if !providers.contains(name) {
                    providers.push(name.clone());
                }
            }
        }
        providers.sort();
        if providers.is_empty() {
            kv("Providers:", "none stored");
        } else {
            for provider in &providers {
                let state = store
                    .as_ref()
                    .and_then(|store| store.get("providers"))
                    .and_then(serde_json::Value::as_object)
                    .and_then(|providers| providers.get(provider));
                let logged_in = state
                    .and_then(|state| state.get("logged_in"))
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let account = state
                    .and_then(|state| {
                        ["account", "email", "label"]
                            .iter()
                            .find_map(|key| state.get(*key).and_then(serde_json::Value::as_str))
                    })
                    .unwrap_or("");
                let pool = store
                    .as_ref()
                    .and_then(|store| store.get("credential_pool"))
                    .and_then(serde_json::Value::as_object)
                    .and_then(|pool| pool.get(provider))
                    .and_then(serde_json::Value::as_array)
                    .map_or(0, Vec::len);
                let status = if logged_in { "logged in" } else { "stored" };
                let mut line = format!("{provider} ({status}");
                if !account.is_empty() {
                    line.push_str(&format!(", {account}"));
                }
                if pool > 0 {
                    line.push_str(&format!(", pool={pool}"));
                }
                line.push(')');
                kv("Provider:", &line);
            }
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

        if let Some(report) = &probe_report {
            println!();
            println!("◆ Nous Tool Gateway");
            kv("Nous Portal:", &report.nous_identity.rendered());
            kv("Managed tools:", &report.nous_managed_tools);
            kv("Tool Gateway:", &report.nous_gateway.rendered());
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
            let db = root.join("sessions.sqlite3");
            if !db.is_file() {
                kv("Session store:", "not created");
            } else {
                match hermes_sqlite::session_store_health(&db) {
                    Ok(None) => kv("Session store:", "opens cleanly"),
                    Ok(Some(reason)) => kv("Session store:", &reason),
                    Err(error) => kv("Session store:", &format!("could not check: {error}")),
                }
            }
            match crate::cron_list::read_jobs(root) {
                Ok(jobs) => kv("Cron store:", &format!("parses {} job(s)", jobs.len())),
                Err(error) => kv("Cron store:", &format!("could not read: {error:#}")),
            }
            let openrouter = probe_report
                .as_ref()
                .and_then(|report| report.openrouter.as_deref())
                .unwrap_or("not probed");
            kv("OpenRouter:", openrouter);
            let address = std::net::SocketAddr::from(([127, 0, 0, 1], 18789));
            let in_use =
                std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_secs(1))
                    .is_ok();
            kv("Port 18789:", if in_use { "in use" } else { "available" });

            println!();
            println!("◆ Platform Connections");
            if let Some(report) = &probe_report {
                if report.platforms.is_empty() {
                    kv("Platforms:", "none configured");
                } else {
                    for row in &report.platforms {
                        kv(&format!("{}:", row.label), &row.rendered());
                    }
                }
            }
        }
    } else {
        println!("  Run 'hermes status --full' for every section");
    }
    println!();
    Ok(())
}

fn auth_store(root: &Path) -> Option<serde_json::Value> {
    std::fs::read_to_string(root.join("auth.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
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
