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

fn configured_any(root: &Path, env: &ProfileEnv, names: &[&str]) -> bool {
    names.iter().any(|name| configured(root, env, name))
}

const APIKEY_PROVIDERS: [(&str, &[&str]); 6] = [
    (
        "Z.AI / GLM",
        &["GLM_API_KEY", "ZAI_API_KEY", "Z_AI_API_KEY"],
    ),
    ("Kimi / Moonshot", &["KIMI_API_KEY"]),
    ("StepFun Step Plan", &["STEPFUN_API_KEY"]),
    ("MiniMax", &["MINIMAX_API_KEY"]),
    ("MiniMax (China)", &["MINIMAX_CN_API_KEY"]),
    ("DeepInfra", &["DEEPINFRA_API_KEY"]),
];

const PLATFORM_LABELS: [(&str, &str); 23] = [
    ("telegram", "Telegram"),
    ("discord", "Discord"),
    ("slack", "Slack"),
    ("whatsapp", "WhatsApp"),
    ("whatsapp_cloud", "WhatsApp Cloud"),
    ("signal", "Signal"),
    ("email", "Email"),
    ("sms", "SMS"),
    ("matrix", "Matrix"),
    ("mattermost", "Mattermost"),
    ("teams", "Microsoft Teams"),
    ("irc", "IRC"),
    ("google_chat", "Google Chat"),
    ("ntfy", "ntfy"),
    ("api_server", "API Server"),
    ("line", "LINE"),
    ("simplex", "SimpleX"),
    ("bluebubbles", "BlueBubbles"),
    ("buzz", "Buzz"),
    ("photon", "Photon"),
    ("raft", "Raft"),
    ("a2a", "A2A"),
    ("msgraph_webhook", "MS Graph Webhook"),
];

struct OAuthProviderRow {
    key: &'static str,
    label: &'static str,
    hint: &'static str,
}

const OAUTH_PROVIDERS: [OAuthProviderRow; 5] = [
    OAuthProviderRow {
        key: "nous",
        label: "Nous Portal",
        hint: "hermes portal",
    },
    OAuthProviderRow {
        key: "openai-codex",
        label: "OpenAI Codex",
        hint: "hermes model",
    },
    OAuthProviderRow {
        key: "qwen-oauth",
        label: "Qwen OAuth",
        hint: "hermes model",
    },
    OAuthProviderRow {
        key: "minimax-oauth",
        label: "MiniMax OAuth",
        hint: "hermes auth add minimax-oauth",
    },
    OAuthProviderRow {
        key: "xai-oauth",
        label: "xAI OAuth",
        hint: "hermes auth add xai-oauth",
    },
];

fn string_field<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a str> {
    value
        .and_then(|value| value.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn oauth_logged_in(store: Option<&Value>, key: &str) -> bool {
    let Some(store) = store else {
        return false;
    };
    let state = store
        .get("providers")
        .and_then(|providers| providers.get(key));
    state
        .and_then(|state| state.get("logged_in"))
        .and_then(Value::as_bool)
        == Some(true)
        || string_field(state, "access_token").is_some()
        || string_field(state.and_then(|state| state.get("tokens")), "access_token").is_some()
        || string_field(state, "agent_key").is_some()
        || store
            .get("credential_pool")
            .and_then(|pool| pool.get(key))
            .and_then(Value::as_array)
            .is_some_and(|entries| {
                entries.iter().any(|entry| {
                    ["access_token", "api_key", "runtime_api_key", "token", "key"]
                        .iter()
                        .any(|field| string_field(Some(entry), field).is_some())
                })
            })
}

fn detail(label: &str, value: &str) {
    println!("    {label:<12}{value}");
}

fn qwen_expiry(expires_at_ms: f64) -> String {
    chrono::DateTime::from_timestamp_millis(expires_at_ms as i64)
        .map(|stamp| stamp.format("%Y-%m-%dT%H:%M:%S+00:00").to_string())
        .unwrap_or_else(|| expires_at_ms.to_string())
}

fn home_channel(config: &Value, platform: &str) -> Option<String> {
    let section = doc::get_path(config, &format!("platforms.{platform}"))
        .ok()
        .flatten()?;
    let home = section.get("home_channel")?;
    if let Some(chat_id) = home.as_str().map(str::trim).filter(|id| !id.is_empty()) {
        return Some(chat_id.to_owned());
    }
    ["chat_id", "chatId"]
        .iter()
        .find_map(|field| home.get(*field).and_then(Value::as_str))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn effective_provider_id(config: &Value) -> String {
    let provider = doc::get_path(config, "model.provider")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if provider.is_empty() {
        return String::new();
    }
    hermes_providers::catalog::normalize_provider(provider)
}

fn render_oauth_providers(root: &Path, store: Option<&Value>) {
    for provider in &OAUTH_PROVIDERS {
        let state = store.and_then(|store| {
            store
                .get("providers")
                .and_then(|providers| providers.get(provider.key))
        });
        let logged_in = oauth_logged_in(store, provider.key);
        let mark = if logged_in { "\u{2713}" } else { "\u{2717}" };
        let text = if logged_in {
            "logged in".to_owned()
        } else {
            format!("not logged in (run: {})", provider.hint)
        };
        kv(&format!("{}:", provider.label), &format!("{mark} {text}"));
        if logged_in {
            detail("Auth file:", &root.join("auth.json").display().to_string());
        }
        if let Some(refreshed) = string_field(state, "last_refresh") {
            detail("Refreshed:", refreshed);
        }
        if !logged_in && let Some(error) = string_field(state, "error") {
            detail("Error:", error);
        }
        if provider.key == "minimax-oauth" {
            if logged_in && let Some(region) = string_field(state, "region") {
                detail("Region:", region);
            }
            if let Some(expiry) = string_field(state, "access_expires_at") {
                detail("Access exp:", expiry);
            }
        }
        if provider.key == "qwen-oauth"
            && let Some(expires) = state
                .and_then(|state| state.get("expires_at_ms"))
                .and_then(Value::as_f64)
        {
            detail("Access exp:", &qwen_expiry(expires));
        }
        if provider.key == "nous" {
            if let Some(url) = string_field(state, "portal_base_url")
                && logged_in
            {
                detail("Portal URL:", url);
            }
            if let Some(expiry) = string_field(state, "access_expires_at")
                && logged_in
            {
                detail("Access exp:", expiry);
            }
            if let Some(expiry) = string_field(state, "agent_key_expires_at")
                && logged_in
            {
                detail("Key exp:", expiry);
            }
            if let Some(refresh) = state
                .and_then(|state| state.get("has_refresh_token"))
                .and_then(Value::as_bool)
                && logged_in
            {
                detail("Refresh:", if refresh { "yes" } else { "no" });
            }
        }
    }
}

fn render_apikey_providers(
    root: &Path,
    env: &ProfileEnv,
    lmstudio: Option<&crate::status_probes::ProbeRow>,
    probes: &[crate::status_probes::ProbeRow],
) {
    println!();
    println!("\u{25c6} API-Key Providers");
    for (label, variables) in APIKEY_PROVIDERS {
        if let Some(row) = probes.iter().find(|row| row.label == *label) {
            println!("  {label:<16} {}", row.rendered());
            continue;
        }
        let ok = configured_any(root, env, variables);
        println!(
            "  {label:<16} {} {}",
            if ok { "\u{2713}" } else { "\u{2717}" },
            if ok {
                "configured"
            } else {
                "not configured (run: hermes model)"
            }
        );
    }
    if let Some(row) = lmstudio {
        println!("  {:<16} {}", "LM Studio", row.rendered());
    }
}

/// Platforms the gateway would start: env-configured or explicitly enabled platform blocks,
/// minus any platform explicitly disabled in config (upstream `GatewayConfig.get_connected_platforms`).
fn connected_platforms(config: &Value, env: &ProfileEnv) -> Vec<String> {
    let disabled = |name: &str| -> bool {
        let section = doc::get_path(config, &format!("platforms.{name}"))
            .ok()
            .flatten()
            .cloned()
            .unwrap_or(Value::Null);
        section.get("enabled").and_then(Value::as_bool) == Some(false)
            || section.as_bool() == Some(false)
    };
    let mut platforms = PLATFORM_ENV
        .iter()
        .filter(|(platform, variable)| {
            !disabled(platform)
                && env
                    .resolve(variable, |name| std::env::var(name).ok())
                    .is_some_and(|value| !value.trim().is_empty())
        })
        .map(|(platform, _)| (*platform).to_owned())
        .collect::<Vec<_>>();
    for platform in crate::dump_cmd::config_platforms(config) {
        if !platforms.contains(&platform) {
            platforms.push(platform);
        }
    }
    platforms
}

fn render_oauth_refresh_probes(root: &Path) {
    let rows = crate::status_probes::oauth_refresh_rows(root);
    println!();
    println!("\u{25c6} OAuth Refresh Probes");
    for row in rows {
        kv(&format!("{}:", row.label), &row.rendered());
    }
}

fn render_gateway_service(root: &Path) {
    let snapshot = crate::status_gateway::snapshot(root);
    println!();
    println!("\u{25c6} Gateway Service");
    for (label, value) in crate::status_gateway::render_rows(&snapshot) {
        kv(&label, &value);
    }
}

fn render_messaging_platforms(config: &Value, platforms: &[String]) {
    println!();
    println!("\u{25c6} Messaging Platforms");
    let mut rows: Vec<(&str, &str)> = PLATFORM_LABELS.to_vec();
    rows.sort_by_key(|(_, label)| label.to_ascii_lowercase());
    for (name, label) in rows {
        let connected = platforms.iter().any(|platform| platform == name);
        let detail_text = if connected {
            match home_channel(config, name) {
                Some(home) => format!("configured (home: {home})"),
                None => "configured".to_owned(),
            }
        } else {
            "not configured".to_owned()
        };
        println!(
            "  {label:<12}  {} {detail_text}",
            if connected { "\u{2713}" } else { "\u{2717}" }
        );
    }
}

fn render_footer() {
    println!();
    println!("{}", "\u{2500}".repeat(60));
    println!("  Run 'hermes doctor' for detailed diagnostics");
    println!("  Run 'hermes setup' to configure");
    println!();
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
    let platforms = connected_platforms(&config, &env);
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
    let lmstudio = if (full || deep) && effective_provider_id(&config) == "lmstudio" {
        Some(
            crate::status_probes::probe_lmstudio(
                root,
                &config,
                &env,
                &crate::status_probes::HttpRunner,
                crate::status_probes::probe_timeout(),
            )
            .await,
        )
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
        render_oauth_providers(root, store.as_ref());
        if deep {
            render_oauth_refresh_probes(root);
        }

        let apikey_probes = probe_report
            .as_ref()
            .map(|report| report.apikeys.as_slice())
            .unwrap_or(&[]);
        render_apikey_providers(root, &env, lmstudio.as_ref(), apikey_probes);
        render_messaging_platforms(&config, &platforms);
        render_gateway_service(root);

        if let Some(report) = &probe_report {
            println!();
            println!("◆ Nous Tool Gateway");
            kv("Nous Portal:", &report.nous_identity.rendered());
            kv("Managed tools:", &report.nous_managed_tools);
            kv("Tool Gateway:", &report.nous_gateway.rendered());
            if let Some(message) = &report.nous_entitlement {
                for line in message.lines() {
                    println!("  {line}");
                }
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
        render_footer();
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

    #[test]
    fn connected_platforms_respect_explicit_disable_even_with_env_credentials() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join(".env"),
            "TELEGRAM_BOT_TOKEN=token\nDISCORD_BOT_TOKEN=token\n",
        )
        .unwrap();
        let env = ProfileEnv::load(temp.path());
        let config = doc::merged_config(
            "platforms:\n  discord:\n    enabled: false\n  matrix:\n    enabled: true\n",
        )
        .unwrap();
        assert_eq!(
            connected_platforms(&config, &env),
            vec!["telegram".to_owned(), "matrix".to_owned()]
        );
    }
}
