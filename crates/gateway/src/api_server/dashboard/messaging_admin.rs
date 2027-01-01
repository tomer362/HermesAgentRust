//! Messaging Channels dashboard routes (`/api/messaging/*`): platform catalog/status/update/test,
//! profile-scoped `.env` + `platforms.<id>.enabled` writes, and bounded WhatsApp/Telegram
//! onboarding flows with an injectable onboarding driver seam.
//!
//! Bounded port of upstream `hermes_cli/web_routers/messaging.py`. Platform plugin discovery and
//! catalog installation are not ported; bundled platform cards are built from the shared
//! `PLATFORM_IDS` inventory + `OPTIONAL_ENV_VARS` catalog, required-credential and token-free
//! status rules mirror the gateway's enabled/configured verdict, and relay-stamp suppression is
//! surfaced via `disabled_by_relay`/`relay_fronted`/`relay_exclusive`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::super::GatewayState;
use super::{is_redacted_credential_preview, json_error, scope, state_write_lock};
use hermes_config::document;
use hermes_config::env_file;
use hermes_config::profile_channels::PLATFORM_IDS;

const ONBOARDING_TTL_SECONDS: f64 = 600.0;
const WHATSAPP_SESSION_NOT_FOUND: &str = "WhatsApp setup session was not found. Start a new setup.";
const TELEGRAM_SESSION_NOT_FOUND: &str = "Telegram setup session was not found. Start a new setup.";
const TELEGRAM_DEFAULT_URL: &str = "https://setup.hermes-agent.nousresearch.com";

const PLATFORM_ORDER: [&str; 13] = [
    "telegram",
    "discord",
    "slack",
    "mattermost",
    "matrix",
    "whatsapp",
    "signal",
    "bluebubbles",
    "email",
    "sms",
    "google_chat",
    "api_server",
    "webhook",
];

fn platform_name(id: &str) -> String {
    match id {
        "api_server" => "API server".to_owned(),
        "webhook" => "Webhooks".to_owned(),
        "msgraph_webhook" => "Microsoft Graph Webhook".to_owned(),
        "relay" => "Relay (experimental)".to_owned(),
        _ => id
            .split('_')
            .map(|part| {
                let mut chars = part.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

fn platform_description(id: &str) -> &'static str {
    match id {
        "api_server" => "Expose Hermes as an OpenAI-compatible HTTP API for tools like Open WebUI.",
        "webhook" => "Receive events from GitHub, GitLab, and other webhook sources.",
        "msgraph_webhook" => {
            "Receive Microsoft Graph change notifications (Teams meetings, Outlook, …)."
        }
        "relay" => "Generic relay adapter fronted by the Hermes Relay connector.",
        _ => "",
    }
}

fn platform_docs(id: &str) -> String {
    match id {
        "api_server" | "webhook" => {
            "https://hermes-agent.nousresearch.com/docs/user-guide/messaging/".to_owned()
        }
        "msgraph_webhook" => {
            "https://hermes-agent.nousresearch.com/docs/user-guide/messaging/msgraph-webhook"
                .to_owned()
        }
        _ => String::new(),
    }
}

fn env_prefixes(platform_id: &str) -> Vec<String> {
    let canonical = format!("{}_", platform_id.to_ascii_uppercase());
    let mut prefixes = vec![canonical];
    match platform_id {
        "email" => prefixes.push("EMAIL_".to_owned()),
        "qqbot" => prefixes.push("QQ_".to_owned()),
        "relay" => prefixes.push("GATEWAY_RELAY_".to_owned()),
        "sms" => prefixes.push("TWILIO_".to_owned()),
        _ => {}
    }
    prefixes
}

fn required_env(platform_id: &str) -> Vec<String> {
    let list: &[&str] = match platform_id {
        "telegram" => &["TELEGRAM_BOT_TOKEN"],
        "discord" => &["DISCORD_BOT_TOKEN"],
        "slack" => &["SLACK_BOT_TOKEN", "SLACK_APP_TOKEN"],
        "signal" => &["SIGNAL_HTTP_URL", "SIGNAL_ACCOUNT"],
        "sms" => &["TWILIO_ACCOUNT_SID", "TWILIO_AUTH_TOKEN"],
        "email" => &[
            "EMAIL_ADDRESS",
            "EMAIL_PASSWORD",
            "EMAIL_IMAP_HOST",
            "EMAIL_SMTP_HOST",
        ],
        "api_server" => &["API_SERVER_KEY"],
        _ => &[],
    };
    list.iter().map(|value| (*value).to_owned()).collect()
}

#[derive(Clone, Debug)]
struct PlatformDef {
    id: String,
    name: String,
    description: String,
    docs_url: String,
    env_vars: Vec<String>,
    required_env: Vec<String>,
}

fn build_catalog(optional_env: &Value) -> Vec<PlatformDef> {
    let env_table = optional_env.as_object();
    let mut ordered: Vec<String> = PLATFORM_ORDER.iter().map(|id| (*id).to_owned()).collect();
    let mut rest: Vec<String> = PLATFORM_IDS
        .iter()
        .copied()
        .filter(|id| *id != "local" && !PLATFORM_ORDER.contains(id))
        .map(str::to_owned)
        .collect();
    rest.sort();
    ordered.extend(rest);
    ordered
        .into_iter()
        .map(|id| {
            let mut vars: BTreeSet<String> = BTreeSet::new();
            for required in required_env(&id) {
                vars.insert(required);
            }
            let prefixes = env_prefixes(&id);
            if let Some(table) = env_table {
                for (name, info) in table {
                    let is_messaging =
                        info.get("category").and_then(Value::as_str) == Some("messaging");
                    if is_messaging
                        && !matches!(
                            name.as_str(),
                            "GATEWAY_ALLOW_ALL_USERS" | "GATEWAY_PROXY_KEY" | "GATEWAY_PROXY_URL"
                        )
                        && prefixes.iter().any(|prefix| name.starts_with(prefix))
                    {
                        vars.insert(name.clone());
                    }
                }
            }
            match id.as_str() {
                "api_server" => {
                    for key in [
                        "API_SERVER_ENABLED",
                        "API_SERVER_KEY",
                        "API_SERVER_PORT",
                        "API_SERVER_HOST",
                        "API_SERVER_MODEL_NAME",
                    ] {
                        vars.insert(key.to_owned());
                    }
                }
                "webhook" => {
                    for key in ["WEBHOOK_ENABLED", "WEBHOOK_PORT", "WEBHOOK_SECRET"] {
                        vars.insert(key.to_owned());
                    }
                }
                _ => {}
            }
            PlatformDef {
                name: platform_name(&id),
                description: platform_description(&id).to_owned(),
                docs_url: platform_docs(&id),
                env_vars: vars.into_iter().collect(),
                required_env: required_env(&id),
                id,
            }
        })
        .collect()
}

fn env_lookup(profile_root: &Path) -> BTreeMap<String, String> {
    let mut map = env_file::read_profile_env(profile_root).unwrap_or_default();
    for (key, value) in std::env::vars() {
        if key.starts_with("GATEWAY_RELAY_")
            || key == "TELEGRAM_BOT_TOKEN"
            || key == "DISCORD_BOT_TOKEN"
        {
            continue;
        }
        map.entry(key).or_insert(value);
    }
    map
}

fn truthy(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn config_bool(config: &Value, path: &str) -> Option<bool> {
    let mut current = config;
    for key in path.split('.') {
        current = current.get(key)?;
    }
    current.as_bool()
}

fn config_string(config: &Value, path: &str) -> String {
    let mut current = config;
    for key in path.split('.') {
        let Some(next) = current.get(key) else {
            return String::new();
        };
        current = next;
    }
    current.as_str().unwrap_or("").trim().to_owned()
}

fn profile_config_value(root: &Path) -> Value {
    let raw = hermes_config::profile_config::read_config(root).unwrap_or_default();
    document::parse_document(&raw).unwrap_or_else(|_| json!({}))
}

fn platform_signature(root: &Path) -> String {
    let mtime = |name: &str| {
        std::fs::metadata(root.join(name))
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_nanos())
    };
    let parts = (mtime("gateway_state.json"), mtime("config.yaml"));
    let digest = Sha256::digest(format!("{parts:?}").as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn redacted_preview(value: &str) -> Option<&'static str> {
    if value.trim().is_empty() {
        None
    } else {
        Some("«redacted-secret»")
    }
}

fn env_info_map(optional_env: &Value) -> Map<String, Value> {
    optional_env.as_object().cloned().unwrap_or_default()
}

fn messaging_env_field(
    key: &str,
    values: &BTreeMap<String, String>,
    env_info: &Map<String, Value>,
    required: bool,
) -> Value {
    let value = values
        .get(key)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default();
    let is_set = !value.is_empty();
    let info = env_info.get(key).and_then(Value::as_object);
    let is_password = info
        .and_then(|info| info.get("password"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_list = !is_password && key.contains("_ALLOWED") && !key.ends_with("_ALLOWED_GROUPS");
    json!({
        "key": key,
        "required": required,
        "is_set": is_set,
        "redacted_value": redacted_preview(&value),
        "value": if is_list { Some(value.clone()) } else { None },
        "description": info.and_then(|info| info.get("description")).and_then(Value::as_str).unwrap_or(""),
        "prompt": info.and_then(|info| info.get("prompt")).and_then(Value::as_str).unwrap_or(key),
        "help": info.and_then(|info| info.get("help")).and_then(Value::as_str).unwrap_or(""),
        "url": info.and_then(|info| info.get("url")).cloned().unwrap_or(Value::Null),
        "is_password": is_password,
        "is_list": is_list,
        "advanced": info.and_then(|info| info.get("advanced")).and_then(Value::as_bool).unwrap_or(false),
    })
}

struct PlatformStatusContext {
    root: PathBuf,
    profile_name: String,
    scoped: bool,
    config: Value,
    env: BTreeMap<String, String>,
    profile_env: BTreeMap<String, String>,
    runtime: Value,
    relay_url: String,
    relay_allow_direct: bool,
    relay_platforms: BTreeSet<String>,
    relay_opted_out: bool,
    gateway_running: bool,
}

fn relay_settings(
    config: &Value,
    env: &BTreeMap<String, String>,
) -> (String, bool, BTreeSet<String>, bool) {
    let relay_url = env
        .get("GATEWAY_RELAY_URL")
        .map(|value| value.trim().to_owned())
        .unwrap_or_else(|| {
            std::env::var("GATEWAY_RELAY_URL")
                .unwrap_or_default()
                .trim()
                .to_owned()
        });
    let allow_direct = env
        .get("GATEWAY_RELAY_ALLOW_DIRECT_PLATFORMS")
        .map(|value| truthy(value))
        .unwrap_or_else(|| {
            std::env::var("GATEWAY_RELAY_ALLOW_DIRECT_PLATFORMS").is_ok_and(|value| truthy(&value))
        });
    let relay_platforms_raw = env
        .get("GATEWAY_RELAY_PLATFORMS")
        .cloned()
        .unwrap_or_else(|| std::env::var("GATEWAY_RELAY_PLATFORMS").unwrap_or_default());
    let relay_platforms: BTreeSet<String> = relay_platforms_raw
        .split(',')
        .map(|part| part.trim().to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect();
    let opted_out = config_bool(config, "platforms.relay.enabled") == Some(false)
        || config_bool(config, "relay.enabled") == Some(false);
    (relay_url, allow_direct, relay_platforms, opted_out)
}

fn platform_verdict(
    def: &PlatformDef,
    ctx: &PlatformStatusContext,
) -> (bool, bool, bool, bool, bool) {
    let id = def.id.as_str();
    let config_enabled = config_bool(&ctx.config, &format!("platforms.{id}.enabled"));
    let top_enabled = config_bool(&ctx.config, &format!("{id}.enabled"));
    let explicit_disabled = config_enabled == Some(false) || top_enabled == Some(false);
    let (mut enabled, configured) = match id {
        "whatsapp" => {
            let env_flag = ctx
                .env
                .get("WHATSAPP_ENABLED")
                .map(|value| truthy(value))
                .or_else(|| {
                    std::env::var("WHATSAPP_ENABLED")
                        .ok()
                        .map(|value| truthy(&value))
                });
            let env_false = ctx.env.get("WHATSAPP_ENABLED").is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
            }) || std::env::var("WHATSAPP_ENABLED").is_ok_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
            });
            let paired = env_flag.unwrap_or(false);
            let config_on = config_enabled == Some(true) || top_enabled == Some(true);
            let enabled = if explicit_disabled || env_false {
                false
            } else {
                config_on || paired
            };
            (enabled, paired)
        }
        "webhook" => {
            let enabled = config_enabled == Some(true);
            (enabled, true)
        }
        "api_server" => {
            let key = config_string(&ctx.config, "platforms.api_server.key");
            let env_key = ctx.env.get("API_SERVER_KEY").cloned().unwrap_or_default();
            let configured = !key.is_empty() || !env_key.trim().is_empty();
            let enabled = config_enabled == Some(true);
            (enabled, configured)
        }
        "msgraph_webhook" => {
            let client_state =
                config_string(&ctx.config, "platforms.msgraph_webhook.extra.client_state");
            let env_state = ctx
                .env
                .get("MSGRAPH_WEBHOOK_CLIENT_STATE")
                .cloned()
                .unwrap_or_default();
            let configured = !client_state.is_empty() || !env_state.trim().is_empty();
            let enabled = config_enabled == Some(true) || top_enabled == Some(true);
            (enabled && !explicit_disabled, configured)
        }
        "relay" => {
            let configured = !ctx.relay_url.is_empty();
            let enabled = config_enabled == Some(true);
            (enabled && !explicit_disabled, configured)
        }
        _ => {
            let configured = !def.required_env.is_empty()
                && def.required_env.iter().all(|key| {
                    ctx.env
                        .get(key)
                        .is_some_and(|value| !value.trim().is_empty())
                });
            let enabled = match config_enabled {
                Some(false) => false,
                Some(true) => true,
                None => configured,
            };
            (enabled && !explicit_disabled, configured)
        }
    };
    let mut disabled_by_relay = false;
    let relay_fronted = !ctx.relay_url.is_empty() && ctx.relay_platforms.contains(id);
    let relay_exclusive = !ctx.relay_url.is_empty()
        && !ctx.relay_allow_direct
        && !ctx.relay_opted_out
        && relay_fronted;
    if !ctx.relay_url.is_empty()
        && !ctx.relay_allow_direct
        && !ctx.relay_opted_out
        && id != "relay"
        && enabled
        && !explicit_disabled
    {
        enabled = false;
        disabled_by_relay = true;
    }
    (
        enabled,
        configured,
        disabled_by_relay,
        relay_fronted,
        relay_exclusive,
    )
}

fn retained_gateway_state(runtime: &Value) -> &str {
    if runtime.get("desired_state").and_then(Value::as_str) == Some("stopped") {
        return "gateway_stopped";
    }
    runtime
        .get("gateway_state")
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn platform_payload(
    def: &PlatformDef,
    ctx: &PlatformStatusContext,
    env_info: &Map<String, Value>,
) -> Value {
    let (enabled, configured, disabled_by_relay, relay_fronted, relay_exclusive) =
        platform_verdict(def, ctx);
    let env_vars: Vec<Value> = def
        .env_vars
        .iter()
        .map(|key| {
            messaging_env_field(
                key,
                &ctx.env,
                env_info,
                def.required_env.iter().any(|required| required == key),
            )
        })
        .collect();
    let runtime_platform = if ctx.gateway_running {
        ctx.runtime
            .get("platforms")
            .and_then(Value::as_object)
            .and_then(|platforms| platforms.get(&def.id))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    } else {
        Map::new()
    };
    let home_channel = ctx
        .config
        .get("platforms")
        .and_then(|platforms| platforms.get(&def.id))
        .and_then(|platform| platform.get("home_channel"))
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    let mut state = runtime_platform
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if !enabled {
        state = "disabled".to_owned();
    } else if !configured {
        state = "not_configured".to_owned();
    } else if ctx.gateway_running && state.is_empty() {
        state = "pending_restart".to_owned();
    } else if !ctx.gateway_running && state.is_empty() {
        state = if retained_gateway_state(&ctx.runtime) == "startup_failed" {
            "startup_failed"
        } else {
            "gateway_stopped"
        }
        .to_owned();
    }
    let mut error_code = runtime_platform
        .get("error_code")
        .cloned()
        .unwrap_or(Value::Null);
    let mut error_message = runtime_platform
        .get("error_message")
        .cloned()
        .unwrap_or(Value::Null);
    if state == "startup_failed" {
        if error_code.is_null() {
            error_code = json!("startup_failed");
        }
        if error_message.is_null() {
            error_message = ctx
                .runtime
                .get("exit_reason")
                .cloned()
                .unwrap_or(Value::Null);
        }
    }
    let updated_at = runtime_platform
        .get("updated_at")
        .cloned()
        .unwrap_or(Value::Null);
    let ingress_url = if ctx.gateway_running {
        runtime_platform
            .get("ingress_url")
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let mut payload = json!({
        "id": def.id,
        "name": def.name,
        "description": def.description,
        "docs_url": def.docs_url,
        "env_vars": env_vars,
        "required_env": def.required_env,
        "enabled": enabled,
        "configured": configured,
        "state": state,
        "gateway_running": ctx.gateway_running,
        "home_channel": home_channel,
        "disabled_by_relay": disabled_by_relay,
        "relay_fronted": relay_fronted,
        "relay_exclusive": relay_exclusive,
        "error_code": error_code,
        "error_message": error_message,
        "updated_at": updated_at,
        "ingress_url": ingress_url,
    });
    if def.id == "whatsapp" {
        let mode = ctx
            .env
            .get("WHATSAPP_MODE")
            .map(|value| value.trim().to_owned())
            .unwrap_or_default();
        let mode = if matches!(mode.as_str(), "bot" | "self-chat") {
            mode
        } else {
            String::new()
        };
        let allowed_users_set = ctx
            .env
            .get("WHATSAPP_ALLOWED_USERS")
            .is_some_and(|value| !value.trim().is_empty());
        payload["whatsapp_setup"] = json!({
            "mode": mode,
            "allowed_users_set": allowed_users_set,
            "home_channel_set": !home_channel.is_null(),
        });
    }
    payload
}

fn status_context(root: &Path, profile_name: &str, scoped: bool) -> PlatformStatusContext {
    let config = profile_config_value(root);
    let profile_env = env_file::read_profile_env(root).unwrap_or_default();
    let env = env_lookup(root);
    let runtime = std::fs::read_to_string(root.join("gateway_state.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({}));
    let pid = runtime.get("pid").and_then(Value::as_i64).unwrap_or(0);
    let runtime_state = runtime
        .get("gateway_state")
        .and_then(Value::as_str)
        .unwrap_or("");
    let desired_state = runtime
        .get("desired_state")
        .and_then(Value::as_str)
        .unwrap_or("");
    let gateway_running = pid > 0
        && crate::kanban_supervision::pid_exists(pid)
        && !matches!(runtime_state, "stopped" | "startup_failed")
        && desired_state != "stopped";
    let (relay_url, relay_allow_direct, relay_platforms, relay_opted_out) =
        relay_settings(&config, &env);
    PlatformStatusContext {
        root: root.to_path_buf(),
        profile_name: profile_name.to_owned(),
        scoped,
        config,
        env,
        profile_env,
        runtime,
        relay_url,
        relay_allow_direct,
        relay_platforms,
        relay_opted_out,
        gateway_running,
    }
}

struct PlatformPosture {
    posture: &'static str,
    message: String,
}

fn platform_authz_envs(platform_id: &str) -> Option<(String, String)> {
    const AUTHZ_PLATFORMS: [&str; 20] = [
        "a2a",
        "bluebubbles",
        "buzz",
        "discord",
        "email",
        "google_chat",
        "irc",
        "line",
        "matrix",
        "mattermost",
        "ntfy",
        "photon",
        "signal",
        "simplex",
        "slack",
        "sms",
        "teams",
        "telegram",
        "whatsapp",
        "whatsapp_cloud",
    ];
    if !AUTHZ_PLATFORMS.contains(&platform_id) {
        return None;
    }
    let prefix = platform_id.to_ascii_uppercase();
    Some((
        format!("{prefix}_ALLOWED_USERS"),
        format!("{prefix}_ALLOW_ALL_USERS"),
    ))
}

fn messaging_platform_posture(
    platform_id: &str,
    platform_name: &str,
    ctx: &PlatformStatusContext,
) -> Option<PlatformPosture> {
    let (allowed_env, allow_all_env) = platform_authz_envs(platform_id)?;
    let gate_env = |name: &str| -> String {
        if ctx.scoped {
            ctx.profile_env.get(name).cloned().unwrap_or_default()
        } else {
            ctx.env.get(name).cloned().unwrap_or_default()
        }
    };
    let truthy_gate = |value: &str| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes"
        )
    };
    if !allow_all_env.is_empty() && truthy_gate(&gate_env(&allow_all_env)) {
        return Some(PlatformPosture {
            posture: "open",
            message: format!("{platform_name} is open: {allow_all_env} is set."),
        });
    }
    if truthy_gate(&gate_env("GATEWAY_ALLOW_ALL_USERS")) {
        return Some(PlatformPosture {
            posture: "open",
            message: "Gateway is open: GATEWAY_ALLOW_ALL_USERS is set.".to_owned(),
        });
    }
    let mut allowlists = vec![
        (allowed_env.clone(), gate_env(&allowed_env)),
        (
            "GATEWAY_ALLOWED_USERS".to_owned(),
            gate_env("GATEWAY_ALLOWED_USERS"),
        ),
    ];
    if platform_id == "telegram" {
        allowlists.push((
            "TELEGRAM_GROUP_ALLOWED_USERS".to_owned(),
            gate_env("TELEGRAM_GROUP_ALLOWED_USERS"),
        ));
        allowlists.push((
            "TELEGRAM_GROUP_ALLOWED_CHATS".to_owned(),
            gate_env("TELEGRAM_GROUP_ALLOWED_CHATS"),
        ));
    }
    for (env_name, value) in allowlists {
        if !value.trim().is_empty() {
            let count = value
                .split(',')
                .filter(|part| !part.trim().is_empty())
                .count();
            return Some(PlatformPosture {
                posture: "allowlist",
                message: format!(
                    "Connected. {count} user{} allowlisted via {env_name}.",
                    if count == 1 { "" } else { "s" }
                ),
            });
        }
    }
    let dm_policy = ctx
        .config
        .get("platforms")
        .and_then(|platforms| platforms.get(platform_id))
        .and_then(|platform| platform.get("extra"))
        .and_then(|extra| extra.get("dm_policy"))
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if dm_policy == "allowlist" {
        return Some(PlatformPosture {
            posture: "allowlist",
            message: "Connected. Access restricted by the configured allow_from policy.".to_owned(),
        });
    }
    let mut approved = 0usize;
    let mut pending = 0usize;
    if let Ok(store) = crate::pairing::PairingStore::open(&ctx.root, Some(&ctx.profile_name)) {
        approved = store.list_approved(Some(platform_id)).len();
        pending = store
            .list_pending(Some(platform_id))
            .map(|requests| requests.len())
            .unwrap_or(0);
    }
    if approved > 0 {
        return Some(PlatformPosture {
            posture: "pairing",
            message: format!(
                "Connected. {approved} user{} paired.",
                if approved == 1 { "" } else { "s" }
            ),
        });
    }
    let mut base = format!(
        "{platform_name} is connected, but no users are authorized yet — set {allowed_env}, approve a pairing request, or enable pairing for new users."
    );
    if pending > 0 {
        base.push_str(&format!(
            " {pending} pairing request{} pending approval.",
            if pending == 1 { "" } else { "s" }
        ));
    }
    Some(PlatformPosture {
        posture: "deny_all",
        message: base,
    })
}

fn resolve_profile_scope(
    state: &GatewayState,
    requested: Option<&str>,
) -> Result<scope::ProfileScope, Response> {
    scope::resolve_requested(state, requested, true)
        .map_err(|error| json_error(error.status(), error.detail()))
}

fn query_profile(query: &HashMap<String, String>) -> Option<String> {
    query
        .get("profile")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn body_profile(object: &Map<String, Value>) -> Option<String> {
    object
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn parse_object(body: &[u8]) -> Option<Map<String, Value>> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

/// `GET /api/messaging/platforms`.
pub(super) async fn get_messaging_platforms(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let resolved = match resolve_profile_scope(&state, query_profile(&query).as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let profile_name = resolved.name.clone();
    let scoped = resolved.root != state.profile_root;
    let result = tokio::task::spawn_blocking(move || {
        let catalog = build_catalog(document::optional_env());
        let env_info = env_info_map(document::optional_env());
        let ctx = status_context(&root, &profile_name, scoped);
        let platforms: Vec<Value> = catalog
            .iter()
            .map(|def| platform_payload(def, &ctx, &env_info))
            .collect();
        json!({
            "signature": platform_signature(&root),
            "env_path": root.join(".env").display().to_string(),
            "gateway_start_command": format!("hermes -p {profile_name} gateway start"),
            "platforms": platforms,
            "available": [],
        })
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to load messaging platforms",
        ),
    }
}

/// `GET /api/messaging/platforms/signature`.
pub(super) async fn get_messaging_platforms_signature(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let resolved = match resolve_profile_scope(&state, query_profile(&query).as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    Json(json!({"signature": platform_signature(&resolved.root)})).into_response()
}

fn write_platform_enabled(root: &Path, platform_id: &str, enabled: bool) -> Result<(), String> {
    let raw =
        hermes_config::profile_config::read_config(root).map_err(|error| format!("{error:#}"))?;
    let raw = raw.trim_start_matches('\u{feff}').to_owned();
    let updated = if raw.trim().is_empty() {
        document::set_text(
            "{}",
            &format!("platforms.{platform_id}.enabled"),
            &json!(enabled),
            false,
        )
        .map_err(|error| format!("{error:#}"))?
    } else {
        document::set_text(
            &raw,
            &format!("platforms.{platform_id}.enabled"),
            &json!(enabled),
            false,
        )
        .map_err(|error| format!("{error:#}"))?
    };
    hermes_tools::profile_store::write_config(root, &updated).map_err(|error| format!("{error:#}"))
}

/// `PUT /api/messaging/platforms/{platform_id}`.
pub(super) async fn update_messaging_platform(
    State(state): State<GatewayState>,
    AxumPath(platform_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let requested = body_profile(&object).or_else(|| query_profile(&query));
    let resolved = match resolve_profile_scope(&state, requested.as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let platform_id = platform_id.trim().to_ascii_lowercase();
    let catalog = build_catalog(document::optional_env());
    let Some(def) = catalog.iter().find(|def| def.id == platform_id).cloned() else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Unknown messaging platform: {platform_id}"),
        );
    };
    let clear_env: Vec<String> = object
        .get("clear_env")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let env_updates: Map<String, Value> = object
        .get("env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for key in clear_env.iter().chain(env_updates.keys()) {
        if !def.env_vars.iter().any(|allowed| allowed == key) {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("{key} is not configurable for {}", def.name),
            );
        }
    }
    let mut writes: Vec<(String, String)> = Vec::new();
    for (key, value) in &env_updates {
        let Some(text) = value.as_str() else {
            return json_error(StatusCode::BAD_REQUEST, format!("{key} must be a string"));
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_redacted_credential_preview(trimmed) {
            return json_error(
                StatusCode::BAD_REQUEST,
                "Refusing to save a redacted credential preview; re-enter the full secret to replace it.",
            );
        }
        writes.push((key.clone(), trimmed.to_owned()));
    }
    let enabled_field = object.get("enabled").and_then(Value::as_bool);
    let root = resolved.root.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let _guard = state_write_lock();
        for key in &clear_env {
            env_file::remove_env_value(&root, key).map_err(|error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not update profile environment: {error:#}"),
                )
            })?;
        }
        for (key, value) in &writes {
            env_file::set_env_value(&root, key, value).map_err(|error| {
                json_error(
                    StatusCode::BAD_REQUEST,
                    format!("Could not save {key}: {error:#}"),
                )
            })?;
        }
        if let Some(enabled) = enabled_field {
            write_platform_enabled(&root, &platform_id, enabled).map_err(|message| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not update platform config: {message}"),
                )
            })?;
        }
        Ok(json!({
            "ok": true,
            "platform": platform_id,
            "hot_served": false,
            "live": {
                "applied": false,
                "state": if enabled_field == Some(false) { "disabled" } else { "unknown" },
                "detail": "The running gateway was not reconciled by this dashboard.",
            },
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update messaging platform",
        ),
    }
}

/// `POST /api/messaging/catalog/{name}/install` — bounded refusal (plugin installer is not ported).
pub(super) async fn install_messaging_catalog_platform(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let requested = parse_object(&body)
        .and_then(|object| body_profile(&object))
        .or_else(|| query_profile(&query));
    if let Err(response) = resolve_profile_scope(&state, requested.as_deref()) {
        return response;
    }
    Json(json!({
        "ok": false,
        "name": name,
        "error": "Catalog platform installation requires the plugin installer (not ported in this build).",
        "platforms": [],
    }))
    .into_response()
}

/// `POST /api/messaging/platforms/{platform_id}/test`.
pub(super) async fn test_messaging_platform(
    State(state): State<GatewayState>,
    AxumPath(platform_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let resolved = match resolve_profile_scope(&state, query_profile(&query).as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let scoped = resolved.root != state.profile_root;
    let platform_id = platform_id.trim().to_ascii_lowercase();
    let result = tokio::task::spawn_blocking(move || {
        let catalog = build_catalog(document::optional_env());
        let Some(def) = catalog.into_iter().find(|def| def.id == platform_id) else {
            return Err(json_error(
                StatusCode::NOT_FOUND,
                format!("Unknown messaging platform: {platform_id}"),
            ));
        };
        let env_info = env_info_map(document::optional_env());
        let ctx = status_context(&resolved.root, &resolved.name, scoped);
        let payload = platform_payload(&def, &ctx, &env_info);
        let result = |ok: bool, state: &str, message: String| {
            json!({"ok": ok, "state": state, "message": message})
        };
        let state = payload["state"].as_str().unwrap_or("disabled").to_owned();
        if !payload["enabled"].as_bool().unwrap_or(false) {
            return Ok(result(
                false,
                &state,
                format!("{} is disabled. Enable it, then restart the gateway.", def.name),
            ));
        }
        if !payload["configured"].as_bool().unwrap_or(false) {
            let missing: Vec<&str> = payload["env_vars"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|field| {
                    field["required"].as_bool() == Some(true)
                        && field["is_set"].as_bool() != Some(true)
                })
                .filter_map(|field| field["key"].as_str())
                .collect();
            let message = if missing.is_empty() {
                "Platform setup is incomplete.".to_owned()
            } else {
                format!("Missing required setup: {}", missing.join(", "))
            };
            return Ok(result(false, &state, message));
        }
        if !payload["gateway_running"].as_bool().unwrap_or(false) {
            return Ok(result(
                false,
                &state,
                "Gateway is not running. Restart the gateway to connect this platform.".to_owned(),
            ));
        }
        if state == "connected" {
            if let Some(posture) = messaging_platform_posture(&def.id, &def.name, &ctx) {
                return Ok(json!({
                    "ok": true,
                    "state": state,
                    "message": posture.message,
                    "auth_posture": posture.posture,
                }));
            }
            return Ok(result(true, &state, format!("{} is connected.", def.name)));
        }
        if let Some(error_message) = payload["error_message"]
            .as_str()
            .filter(|message| !message.is_empty())
        {
            return Ok(result(false, &state, error_message.to_owned()));
        }
        Ok(result(
            false,
            &state,
            "Setup looks complete, but the gateway has not reported a connection yet. Restart the gateway."
                .to_owned(),
        ))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to test messaging platform",
        ),
    }
}

// ---- Onboarding ----------------------------------------------------------

#[derive(Clone, Debug)]
struct WhatsAppRecord {
    status: String,
    qr_payload: Option<String>,
    expires_at: String,
    expires_at_ts: f64,
    mode: String,
    allowed_users: String,
    account_id: Option<String>,
    account_name: Option<String>,
    account_phone: Option<String>,
    error: Option<String>,
    profile: Option<String>,
}

#[derive(Clone, Debug)]
struct TelegramRecord {
    poll_token: String,
    expires_at: String,
    expires_at_ts: f64,
    bot_token: Option<String>,
    bot_username: Option<String>,
    owner_user_id: Option<String>,
    profile: Option<String>,
}

#[derive(Debug)]
pub(super) enum TelegramPollError {
    Expired(String),
    NotFound(String),
    Upstream(String),
}

pub(super) trait MessagingOnboardingDriver: Send + Sync {
    fn telegram_create(&self, bot_name: &str) -> Result<Value, String>;
    fn telegram_poll(&self, pairing_id: &str, poll_token: &str)
    -> Result<Value, TelegramPollError>;
    fn whatsapp_launch(
        &self,
        profile: &Path,
        mode: &str,
        allowed_users: &str,
        reset_session: bool,
        session_path: &Path,
    ) -> Result<Value, String>;
}

struct DefaultMessagingOnboardingDriver;

impl DefaultMessagingOnboardingDriver {
    fn base_url() -> String {
        std::env::var("TELEGRAM_ONBOARDING_URL")
            .ok()
            .map(|value| value.trim().trim_end_matches('/').to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| TELEGRAM_DEFAULT_URL.to_owned())
    }

    fn client() -> Result<reqwest::blocking::Client, String> {
        reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.to_string())
    }
}

impl MessagingOnboardingDriver for DefaultMessagingOnboardingDriver {
    fn telegram_create(&self, bot_name: &str) -> Result<Value, String> {
        let client = Self::client()?;
        let response = client
            .post(format!("{}/v1/telegram/pairings", Self::base_url()))
            .json(&json!({"bot_name": bot_name}))
            .send()
            .map_err(|_| "Telegram setup service is unavailable. Try again shortly.".to_owned())?;
        if !response.status().is_success() {
            return Err("Telegram setup service returned an error.".to_owned());
        }
        let value: Value = response
            .json()
            .map_err(|_| "Telegram setup service returned an invalid response.".to_owned())?;
        if !value.is_object() {
            return Err("Telegram setup service returned an invalid response.".to_owned());
        }
        Ok(value)
    }

    fn telegram_poll(
        &self,
        pairing_id: &str,
        poll_token: &str,
    ) -> Result<Value, TelegramPollError> {
        let client = Self::client().map_err(TelegramPollError::Upstream)?;
        let response = client
            .get(format!(
                "{}/v1/telegram/pairings/{}",
                Self::base_url(),
                pairing_id
            ))
            .bearer_auth(poll_token)
            .send()
            .map_err(|_| {
                TelegramPollError::Upstream(
                    "Telegram setup service is unavailable. Try again shortly.".to_owned(),
                )
            })?;
        let status = response.status().as_u16();
        let body: Value = response.json().unwrap_or_else(|_| json!({}));
        if status >= 400 {
            let error = body
                .get("error")
                .or_else(|| body.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let message = match error {
                "not_found" => "Telegram pairing was not found. Start a new setup.".to_owned(),
                "expired" => "Telegram setup expired. Start a new setup.".to_owned(),
                "claimed" => "Telegram setup was already claimed. Start a new setup.".to_owned(),
                "unauthorized" => "Telegram setup service rejected this request.".to_owned(),
                _ => "Telegram setup service returned an error.".to_owned(),
            };
            if matches!(error, "expired" | "claimed") {
                return Err(TelegramPollError::Expired(message));
            }
            if status == 404 || error == "not_found" {
                return Err(TelegramPollError::NotFound(message));
            }
            return Err(TelegramPollError::Upstream(message));
        }
        if !body.is_object() {
            return Err(TelegramPollError::Upstream(
                "Telegram setup service returned an invalid response.".to_owned(),
            ));
        }
        Ok(body)
    }

    fn whatsapp_launch(
        &self,
        _profile: &Path,
        _mode: &str,
        _allowed_users: &str,
        _reset_session: bool,
        _session_path: &Path,
    ) -> Result<Value, String> {
        Err(
            "WhatsApp QR onboarding requires the WhatsApp bridge (not ported in this build)."
                .to_owned(),
        )
    }
}

pub(super) struct MessagingAdminState {
    whatsapp: Mutex<HashMap<String, WhatsAppRecord>>,
    telegram: Mutex<HashMap<String, TelegramRecord>>,
    driver: Mutex<Arc<dyn MessagingOnboardingDriver>>,
}

impl Default for MessagingAdminState {
    fn default() -> Self {
        Self {
            whatsapp: Mutex::default(),
            telegram: Mutex::default(),
            driver: Mutex::new(Arc::new(DefaultMessagingOnboardingDriver)),
        }
    }
}

impl MessagingAdminState {
    fn driver(&self) -> Arc<dyn MessagingOnboardingDriver> {
        self.driver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
impl super::DashboardState {
    pub(in crate::api_server::dashboard) fn set_messaging_onboarding_driver(
        &self,
        driver: Arc<dyn MessagingOnboardingDriver>,
    ) {
        *self
            .messaging_admin
            .driver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = driver;
    }
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn iso_utc(epoch: f64) -> String {
    chrono::DateTime::from_timestamp(epoch as i64, 0)
        .unwrap_or_else(chrono::Utc::now)
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

fn random_token(bytes: usize) -> String {
    use base64::Engine;
    let mut raw = Vec::with_capacity(bytes + 16);
    while raw.len() < bytes {
        raw.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    raw.truncate(bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

fn restart_payload(
    state: &GatewayState,
    profile_name: Option<&str>,
    what: &str,
) -> (bool, Map<String, Value>) {
    let launcher = state.dashboard.gateway_restart_launcher();
    let outcome = launcher.restart(profile_name);
    let _ = what;
    let mut fields = Map::new();
    fields.insert("restart_started".to_owned(), json!(outcome.started));
    fields.insert("restart_action".to_owned(), json!(outcome.action));
    if let Some(pid) = outcome.pid {
        fields.insert("restart_pid".to_owned(), json!(pid));
    }
    if let Some(error) = outcome.error {
        fields.insert("restart_error".to_owned(), json!(error));
    }
    if outcome.busy {
        fields.insert("restart_busy".to_owned(), json!(true));
    }
    (!outcome.started, fields)
}

fn normalize_whatsapp_mode(value: Option<&Value>) -> Result<String, Response> {
    let mode = value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("bot")
        .to_ascii_lowercase();
    if !matches!(mode.as_str(), "bot" | "self-chat") {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "WhatsApp mode must be 'bot' or 'self-chat'.",
        ));
    }
    Ok(mode)
}

fn normalize_whatsapp_allowed_users(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .unwrap_or("")
        .split(',')
        .map(|part| part.replace(' ', ""))
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join(",")
}

fn whatsapp_payload(pairing_id: &str, record: &WhatsAppRecord) -> Value {
    json!({
        "pairing_id": pairing_id,
        "status": record.status,
        "qr_payload": record.qr_payload,
        "expires_at": record.expires_at,
        "mode": record.mode,
        "allowed_users": record.allowed_users,
        "account_id": record.account_id,
        "account_name": record.account_name,
        "account_phone": record.account_phone,
        "error": record.error,
    })
}

fn whatsapp_session_path(root: &Path) -> PathBuf {
    root.join("platforms").join("whatsapp").join("session")
}

fn prune_whatsapp(records: &mut HashMap<String, WhatsAppRecord>) {
    let now = now_epoch();
    for record in records.values_mut() {
        if record.expires_at_ts <= now
            && !matches!(
                record.status.as_str(),
                "connected" | "error" | "expired" | "cancelled"
            )
        {
            record.status = "expired".to_owned();
            record.error = Some("WhatsApp QR setup expired. Start a new setup.".to_owned());
        }
    }
    records.retain(|_, record| record.expires_at_ts + 300.0 > now || record.status == "connected");
}

/// `POST /api/messaging/whatsapp/onboarding/start`.
pub(super) async fn start_whatsapp_onboarding(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let mode = match normalize_whatsapp_mode(object.get("mode")) {
        Ok(mode) => mode,
        Err(response) => return response,
    };
    let allowed_users = normalize_whatsapp_allowed_users(object.get("allowed_users"));
    let reset_session = object
        .get("reset_session")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let requested = body_profile(&object).or_else(|| query_profile(&query));
    let resolved = match resolve_profile_scope(&state, requested.as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let driver = state.dashboard.messaging_admin.driver();
    let root = resolved.root.clone();
    let profile_name = resolved.name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let mut records = state
            .dashboard
            .messaging_admin
            .whatsapp
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        prune_whatsapp(&mut records);
        let session_path = whatsapp_session_path(&root);
        if records.values().any(|record| {
            record.profile.as_deref() == Some(profile_name.as_str())
                && !matches!(
                    record.status.as_str(),
                    "connected" | "error" | "expired" | "cancelled"
                )
        }) {
            return Err(json_error(
                StatusCode::CONFLICT,
                "Another WhatsApp QR setup is still active. Cancel it or wait for it to stop before re-pairing.",
            ));
        }
        let expires_at_ts = now_epoch() + ONBOARDING_TTL_SECONDS;
        let already_linked = !reset_session && session_path.join("creds.json").is_file();
        let mut record = WhatsAppRecord {
            status: "starting".to_owned(),
            qr_payload: None,
            expires_at: iso_utc(expires_at_ts),
            expires_at_ts,
            mode: mode.clone(),
            allowed_users: allowed_users.clone(),
            account_id: None,
            account_name: None,
            account_phone: None,
            error: None,
            profile: Some(profile_name.clone()),
        };
        if already_linked {
            record.status = "connected".to_owned();
            let creds: Value = std::fs::read_to_string(session_path.join("creds.json"))
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok())
                .unwrap_or_else(|| json!({}));
            let me = creds.get("me").and_then(Value::as_object);
            record.account_id = me
                .and_then(|me| me.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            record.account_name = me
                .and_then(|me| me.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned);
        } else {
            match driver.whatsapp_launch(&root, &mode, &allowed_users, reset_session, &session_path) {
                Ok(value) => {
                    if let Some(status) = value.get("status").and_then(Value::as_str) {
                        record.status = status.to_owned();
                    } else {
                        record.status = "starting".to_owned();
                    }
                    record.qr_payload = value.get("qr_payload").and_then(Value::as_str).map(str::to_owned);
                    record.account_id = value.get("account_id").and_then(Value::as_str).map(str::to_owned);
                    record.account_name = value.get("account_name").and_then(Value::as_str).map(str::to_owned);
                    record.account_phone = value.get("account_phone").and_then(Value::as_str).map(str::to_owned);
                    record.error = value.get("error").and_then(Value::as_str).map(str::to_owned);
                }
                Err(message) => {
                    return Err(json_error(StatusCode::NOT_IMPLEMENTED, message));
                }
            }
        }
        let pairing_id = random_token(16);
        let payload = whatsapp_payload(&pairing_id, &record);
        records.insert(pairing_id, record);
        Ok(payload)
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to start WhatsApp onboarding",
        ),
    }
}

/// `GET /api/messaging/whatsapp/onboarding/{pairing_id}`.
pub(super) async fn get_whatsapp_onboarding_status(
    State(state): State<GatewayState>,
    AxumPath(pairing_id): AxumPath<String>,
) -> Response {
    let mut records = state
        .dashboard
        .messaging_admin
        .whatsapp
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    prune_whatsapp(&mut records);
    let Some(record) = records.get(&pairing_id) else {
        return json_error(StatusCode::NOT_FOUND, WHATSAPP_SESSION_NOT_FOUND);
    };
    if record.status == "expired" {
        return json_error(
            StatusCode::GONE,
            record
                .error
                .clone()
                .unwrap_or_else(|| "WhatsApp setup expired.".to_owned()),
        );
    }
    Json(whatsapp_payload(&pairing_id, record)).into_response()
}

/// `POST /api/messaging/whatsapp/onboarding/{pairing_id}/apply`.
pub(super) async fn apply_whatsapp_onboarding(
    State(state): State<GatewayState>,
    AxumPath(pairing_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let object = parse_object(&body).unwrap_or_default();
    let record = {
        let mut records = state
            .dashboard
            .messaging_admin
            .whatsapp
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        prune_whatsapp(&mut records);
        let Some(record) = records.get(&pairing_id).cloned() else {
            return json_error(StatusCode::NOT_FOUND, WHATSAPP_SESSION_NOT_FOUND);
        };
        if record.status != "connected" {
            return json_error(StatusCode::CONFLICT, "WhatsApp setup is not connected yet.");
        }
        record
    };
    let mode = match normalize_whatsapp_mode(Some(&json!(
        object
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or(record.mode.as_str())
    ))) {
        Ok(mode) => mode,
        Err(response) => return response,
    };
    let mut allowed_users = if let Some(value) = object.get("allowed_users") {
        normalize_whatsapp_allowed_users(Some(value))
    } else {
        record.allowed_users.clone()
    };
    if mode == "self-chat" && allowed_users.is_empty() {
        allowed_users = record
            .account_phone
            .clone()
            .or_else(|| record.account_id.clone())
            .unwrap_or_default();
    }
    let effective_profile = body_profile(&object)
        .or_else(|| query_profile(&query))
        .or_else(|| record.profile.clone());
    let resolved = match resolve_profile_scope(&state, effective_profile.as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), Response> {
        let _guard = state_write_lock();
        let save = |key: &str, value: &str| -> Result<(), Response> {
            env_file::set_env_value(&root, key, value).map_err(|error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to save WhatsApp setup: {error:#}"),
                )
            })
        };
        save("WHATSAPP_MODE", &mode)?;
        save("WHATSAPP_DM_POLICY", "pairing")?;
        if !allowed_users.is_empty() {
            save("WHATSAPP_ALLOWED_USERS", &allowed_users)?;
        }
        save("WHATSAPP_ENABLED", "true")?;
        write_platform_enabled(&root, "whatsapp", true).map_err(|message| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to save WhatsApp setup: {message}"),
            )
        })?;
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(response)) => return response,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to save WhatsApp setup.",
            );
        }
    }
    state
        .dashboard
        .messaging_admin
        .whatsapp
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&pairing_id);
    let (needs_restart, restart_fields) =
        restart_payload(&state, Some(resolved.name.as_str()), "WhatsApp onboarding");
    let mut payload = json!({
        "ok": true,
        "platform": "whatsapp",
        "needs_restart": needs_restart,
    });
    if let Some(map) = payload.as_object_mut() {
        for (key, value) in restart_fields {
            map.insert(key, value);
        }
    }
    Json(payload).into_response()
}

/// `DELETE /api/messaging/whatsapp/onboarding/{pairing_id}`.
pub(super) async fn cancel_whatsapp_onboarding(
    State(state): State<GatewayState>,
    AxumPath(pairing_id): AxumPath<String>,
) -> Response {
    let mut records = state
        .dashboard
        .messaging_admin
        .whatsapp
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(record) = records.get_mut(&pairing_id) {
        record.status = "cancelled".to_owned();
    }
    records.remove(&pairing_id);
    Json(json!({"ok": true})).into_response()
}

fn normalize_telegram_user_id(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty() && text.chars().all(|ch| ch.is_ascii_digit())).then(|| text.to_owned())
}

fn prune_telegram(records: &mut HashMap<String, TelegramRecord>) {
    let now = now_epoch();
    records.retain(|_, record| record.expires_at_ts > now);
}

fn telegram_ready_payload(record: &TelegramRecord) -> Value {
    json!({
        "status": "ready",
        "bot_username": record.bot_username,
        "owner_user_id": record.owner_user_id,
        "expires_at": record.expires_at,
    })
}

/// `POST /api/messaging/telegram/onboarding/start`.
pub(super) async fn start_telegram_onboarding(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let object = parse_object(&body).unwrap_or_default();
    let bot_name = object
        .get("bot_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("Hermes Agent")
        .to_owned();
    let requested = body_profile(&object).or_else(|| query_profile(&query));
    let resolved = match resolve_profile_scope(&state, requested.as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let driver = state.dashboard.messaging_admin.driver();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let payload = driver
            .telegram_create(&bot_name)
            .map_err(|message| json_error(StatusCode::BAD_GATEWAY, message))?;
        let field = |key: &str| {
            payload
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned()
        };
        let pairing_id = field("pairing_id");
        let poll_token = field("poll_token");
        let expires_at = field("expires_at");
        let deep_link = field("deep_link");
        if pairing_id.is_empty()
            || poll_token.is_empty()
            || expires_at.is_empty()
            || deep_link.is_empty()
        {
            return Err(json_error(
                StatusCode::BAD_GATEWAY,
                "Telegram setup service returned an incomplete response.",
            ));
        }
        let expires_at_ts = chrono::DateTime::parse_from_rfc3339(&expires_at)
            .map(|parsed| parsed.timestamp() as f64)
            .unwrap_or_else(|_| now_epoch() + ONBOARDING_TTL_SECONDS);
        {
            let mut records = state
                .dashboard
                .messaging_admin
                .telegram
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            prune_telegram(&mut records);
            records.insert(
                pairing_id.clone(),
                TelegramRecord {
                    poll_token,
                    expires_at: expires_at.clone(),
                    expires_at_ts,
                    bot_token: None,
                    bot_username: None,
                    owner_user_id: None,
                    profile: Some(resolved.name.clone()),
                },
            );
        }
        let qr_payload = payload
            .get("qr_payload")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&deep_link)
            .to_owned();
        Ok(json!({
            "pairing_id": pairing_id,
            "suggested_username": field("suggested_username"),
            "deep_link": deep_link,
            "qr_payload": qr_payload,
            "expires_at": expires_at,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to start Telegram onboarding",
        ),
    }
}

/// `GET /api/messaging/telegram/onboarding/{pairing_id}`.
pub(super) async fn get_telegram_onboarding_status(
    State(state): State<GatewayState>,
    AxumPath(pairing_id): AxumPath<String>,
) -> Response {
    let (poll_token, expires_at) = {
        let mut records = state
            .dashboard
            .messaging_admin
            .telegram
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        prune_telegram(&mut records);
        let Some(record) = records.get(&pairing_id) else {
            return json_error(StatusCode::NOT_FOUND, TELEGRAM_SESSION_NOT_FOUND);
        };
        if record.bot_token.is_some() {
            return Json(telegram_ready_payload(record)).into_response();
        }
        (record.poll_token.clone(), record.expires_at.clone())
    };
    let driver = state.dashboard.messaging_admin.driver();
    let pairing_for_poll = pairing_id.clone();
    let result =
        tokio::task::spawn_blocking(move || driver.telegram_poll(&pairing_for_poll, &poll_token))
            .await;
    match result {
        Ok(Ok(payload)) => {
            let status = payload
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if status == "waiting" {
                return Json(json!({"status": "waiting", "expires_at": expires_at}))
                    .into_response();
            }
            if status == "ready" {
                let token = payload
                    .get("token")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned();
                if token.is_empty() {
                    return json_error(
                        StatusCode::BAD_GATEWAY,
                        "Telegram setup service returned an incomplete response.",
                    );
                }
                let mut records = state
                    .dashboard
                    .messaging_admin
                    .telegram
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(record) = records.get_mut(&pairing_id) else {
                    return json_error(StatusCode::NOT_FOUND, TELEGRAM_SESSION_NOT_FOUND);
                };
                record.bot_token = Some(token);
                record.bot_username = payload
                    .get("bot_username")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned);
                record.owner_user_id = payload
                    .get("owner_user_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| {
                        !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit())
                    })
                    .map(str::to_owned);
                return Json(telegram_ready_payload(record)).into_response();
            }
            if matches!(status.as_str(), "expired" | "claimed") {
                state
                    .dashboard
                    .messaging_admin
                    .telegram
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&pairing_id);
                let message = if status == "expired" {
                    "Telegram setup expired. Start a new setup."
                } else {
                    "Telegram setup was already claimed. Start a new setup."
                };
                return json_error(StatusCode::GONE, message);
            }
            json_error(
                StatusCode::BAD_GATEWAY,
                "Telegram setup service returned an unknown status.",
            )
        }
        Ok(Err(TelegramPollError::Expired(message))) => {
            state
                .dashboard
                .messaging_admin
                .telegram
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&pairing_id);
            json_error(StatusCode::GONE, message)
        }
        Ok(Err(TelegramPollError::NotFound(message))) => json_error(StatusCode::NOT_FOUND, message),
        Ok(Err(TelegramPollError::Upstream(message))) => {
            json_error(StatusCode::BAD_GATEWAY, message)
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to poll Telegram onboarding",
        ),
    }
}

/// `POST /api/messaging/telegram/onboarding/{pairing_id}/apply`.
pub(super) async fn apply_telegram_onboarding(
    State(state): State<GatewayState>,
    AxumPath(pairing_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let raw_ids = object
        .get("allowed_user_ids")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut allowed: Vec<String> = Vec::new();
    for raw in &raw_ids {
        let Some(id) = normalize_telegram_user_id(raw) else {
            return json_error(
                StatusCode::BAD_REQUEST,
                "Allowed Telegram user IDs must be numeric.",
            );
        };
        if !allowed.contains(&id) {
            allowed.push(id);
        }
    }
    if allowed.is_empty() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Add at least one allowed Telegram user ID.",
        );
    }
    let (bot_token, bot_username, record_profile) = {
        let mut records = state
            .dashboard
            .messaging_admin
            .telegram
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        prune_telegram(&mut records);
        let Some(record) = records.get(&pairing_id) else {
            return json_error(StatusCode::NOT_FOUND, TELEGRAM_SESSION_NOT_FOUND);
        };
        let Some(token) = record.bot_token.clone() else {
            return json_error(StatusCode::CONFLICT, "Telegram setup is not ready yet.");
        };
        (token, record.bot_username.clone(), record.profile.clone())
    };
    let effective_profile = body_profile(&object)
        .or_else(|| query_profile(&query))
        .or(record_profile);
    let resolved = match resolve_profile_scope(&state, effective_profile.as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let allowed_joined = allowed.join(",");
    let result = tokio::task::spawn_blocking(move || -> Result<(), Response> {
        let _guard = state_write_lock();
        env_file::set_env_value(&root, "TELEGRAM_BOT_TOKEN", &bot_token).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to save Telegram setup: {error:#}"),
            )
        })?;
        env_file::set_env_value(&root, "TELEGRAM_ALLOWED_USERS", &allowed_joined).map_err(
            |error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to save Telegram setup: {error:#}"),
                )
            },
        )?;
        write_platform_enabled(&root, "telegram", true).map_err(|message| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to save Telegram setup: {message}"),
            )
        })?;
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(response)) => return response,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to save Telegram setup.",
            );
        }
    }
    state
        .dashboard
        .messaging_admin
        .telegram
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&pairing_id);
    let (needs_restart, restart_fields) =
        restart_payload(&state, Some(resolved.name.as_str()), "Telegram onboarding");
    let mut payload = json!({
        "ok": true,
        "platform": "telegram",
        "bot_username": bot_username,
        "needs_restart": needs_restart,
    });
    if let Some(map) = payload.as_object_mut() {
        for (key, value) in restart_fields {
            map.insert(key, value);
        }
    }
    Json(payload).into_response()
}

/// `DELETE /api/messaging/telegram/onboarding/{pairing_id}`.
pub(super) async fn cancel_telegram_onboarding(
    State(state): State<GatewayState>,
    AxumPath(pairing_id): AxumPath<String>,
) -> Response {
    state
        .dashboard
        .messaging_admin
        .telegram
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&pairing_id);
    Json(json!({"ok": true})).into_response()
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post, put};
    axum::Router::new()
        .route("/api/messaging/platforms", get(get_messaging_platforms))
        .route(
            "/api/messaging/platforms/signature",
            get(get_messaging_platforms_signature),
        )
        .route(
            "/api/messaging/platforms/{platform_id}",
            put(update_messaging_platform),
        )
        .route(
            "/api/messaging/platforms/{platform_id}/test",
            post(test_messaging_platform),
        )
        .route(
            "/api/messaging/catalog/{name}/install",
            post(install_messaging_catalog_platform),
        )
        .route(
            "/api/messaging/whatsapp/onboarding/start",
            post(start_whatsapp_onboarding),
        )
        .route(
            "/api/messaging/whatsapp/onboarding/{pairing_id}",
            get(get_whatsapp_onboarding_status).delete(cancel_whatsapp_onboarding),
        )
        .route(
            "/api/messaging/whatsapp/onboarding/{pairing_id}/apply",
            post(apply_whatsapp_onboarding),
        )
        .route(
            "/api/messaging/telegram/onboarding/start",
            post(start_telegram_onboarding),
        )
        .route(
            "/api/messaging/telegram/onboarding/{pairing_id}",
            get(get_telegram_onboarding_status).delete(cancel_telegram_onboarding),
        )
        .route(
            "/api/messaging/telegram/onboarding/{pairing_id}/apply",
            post(apply_telegram_onboarding),
        )
}
