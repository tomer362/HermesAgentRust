//! `hermes import --keep-host --messaging-off` helper (`backup_keep_host.messaging_off`).
//!
//! Bounded to the Rust port's platform inventory: every messaging platform id from
//! `hermes_config::profile_channels::PLATFORM_IDS` except inbound HTTP endpoints (`api_server`,
//! `webhook`, `msgraph_webhook`, `local`). A bot is considered on when any gateway-read config
//! block enables it, or when no block sets `enabled` and its env credentials are present.
//! Switched-off bots get `platforms.<id>.enabled: false` (other `enabled` flags removed so a
//! later merge cannot outvote the page) while tokens/settings stay untouched.

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use hermes_config::document as doc;
use hermes_config::profile_channels::PLATFORM_IDS;
use serde_json::Value;

const NOT_BOTS: [&str; 4] = ["api_server", "webhook", "msgraph_webhook", "local"];

fn platform_label(platform: &str) -> String {
    match platform {
        "telegram" => "Telegram".to_owned(),
        "discord" => "Discord".to_owned(),
        "slack" => "Slack".to_owned(),
        "whatsapp" => "WhatsApp".to_owned(),
        "whatsapp_cloud" => "WhatsApp Cloud".to_owned(),
        "signal" => "Signal".to_owned(),
        "matrix" => "Matrix".to_owned(),
        "mattermost" => "Mattermost".to_owned(),
        "email" => "Email".to_owned(),
        "sms" => "SMS".to_owned(),
        "bluebubbles" => "BlueBubbles".to_owned(),
        "google_chat" => "Google Chat".to_owned(),
        "homeassistant" => "Home Assistant".to_owned(),
        "qqbot" => "QQ Bot".to_owned(),
        "wecom" => "WeCom".to_owned(),
        "weixin" => "Weixin".to_owned(),
        "feishu" => "Feishu".to_owned(),
        "dingtalk" => "DingTalk".to_owned(),
        other => other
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

fn env_prefixes(platform: &str) -> Vec<String> {
    let canonical = format!("{}_", platform.to_ascii_uppercase().replace('-', "_"));
    let mut prefixes = vec![canonical];
    match platform {
        "qqbot" => prefixes.push("QQ_".to_owned()),
        "relay" => prefixes.push("GATEWAY_RELAY_".to_owned()),
        "sms" => prefixes.push("TWILIO_".to_owned()),
        _ => {}
    }
    prefixes
}

fn env_name(line: &str) -> String {
    let body = line.trim();
    if body.is_empty() || body.starts_with('#') || !body.contains('=') {
        return String::new();
    }
    let body = body.strip_prefix("export ").unwrap_or(body);
    body.split_once('=')
        .map(|(name, _)| name.trim().to_owned())
        .unwrap_or_default()
}

fn is_truthy(value: &str) -> bool {
    matches!(
        value
            .trim()
            .trim_matches(['"', '\''])
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Env names set to a value (`*_ENABLED` switches only when truthy).
fn env_on(text: &str) -> BTreeSet<String> {
    let mut on = BTreeSet::new();
    for line in text.lines() {
        let name = env_name(line);
        if name.is_empty() {
            continue;
        }
        let value = line
            .split_once('=')
            .map(|(_, value)| value.trim().trim_matches(['"', '\'']))
            .unwrap_or("");
        if !value.is_empty() && (!name.ends_with("_ENABLED") || is_truthy(value)) {
            on.insert(name);
        }
    }
    on
}

fn platform_env_on(platform: &str, env: &BTreeSet<String>) -> bool {
    let prefixes = env_prefixes(platform);
    env.iter()
        .any(|name| prefixes.iter().any(|prefix| name.starts_with(prefix)))
}

fn truthy_flag(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::String(text) => is_truthy(text),
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        _ => false,
    }
}

fn block_paths(platform: &str) -> [String; 4] {
    [
        format!("platforms.{platform}"),
        platform.to_owned(),
        format!("gateway.{platform}"),
        format!("gateway.platforms.{platform}"),
    ]
}

fn get_path_mut<'a>(value: &'a mut Value, path: &str) -> Option<&'a mut Value> {
    let mut current = value;
    for part in path.split('.') {
        current = current.as_object_mut()?.get_mut(part)?;
    }
    Some(current)
}

fn blocks<'a>(config: &'a Value, platform: &str) -> Vec<&'a Value> {
    let mut found = Vec::new();
    for path in block_paths(platform) {
        if let Ok(Some(value)) = doc::get_path(config, &path)
            && value.is_object()
        {
            found.push(value);
        }
    }
    found
}

/// Platform ids whose bots the config/env would start, in sorted order.
pub fn enabled_bots(config: &Value, env_text: &str) -> Vec<String> {
    let env = env_on(env_text);
    let mut on = Vec::new();
    for platform in PLATFORM_IDS {
        if NOT_BOTS.contains(&platform) {
            continue;
        }
        let blocks = blocks(config, platform);
        let flags: Vec<bool> = blocks
            .iter()
            .filter_map(|block| block.get("enabled"))
            .map(truthy_flag)
            .collect();
        let explicit_on = flags.iter().any(|flag| *flag);
        let implicit_on = flags.is_empty() && platform_env_on(platform, &env);
        if explicit_on || implicit_on {
            on.push(platform.to_owned());
        }
    }
    on
}

/// Switch off every bot the config/env would run. Returns `(updated_json_config, labels)`.
pub fn switch_off_messaging_value(config: &Value, env_text: &str) -> Result<(Value, Vec<String>)> {
    if !config.is_object() {
        bail!("config.yaml is not a mapping");
    }
    let bots = enabled_bots(config, env_text);
    if bots.is_empty() {
        return Ok((config.clone(), Vec::new()));
    }
    let mut updated = config.clone();
    let mut labels = Vec::new();
    for platform in bots {
        for path in block_paths(&platform) {
            if let Some(block) = get_path_mut(&mut updated, &path).and_then(Value::as_object_mut) {
                block.remove("enabled");
            }
        }
        if !updated.get("platforms").is_some_and(Value::is_object) {
            updated["platforms"] = serde_json::json!({});
        }
        if !updated["platforms"]
            .get(&platform)
            .is_some_and(Value::is_object)
        {
            updated["platforms"][&platform] = serde_json::json!({});
        }
        updated["platforms"][&platform]["enabled"] = Value::Bool(false);
        labels.push(platform_label(&platform));
    }
    Ok((updated, labels))
}

/// Switch off bots in comment-preserving config text. Returns `(updated_text, labels)`.
pub fn switch_off_messaging_config(
    config_text: &str,
    env_text: &str,
) -> Result<(String, Vec<String>)> {
    let parsed = doc::parse_document(config_text).context("config.yaml is not valid YAML")?;
    let bots = enabled_bots(&parsed, env_text);
    if bots.is_empty() {
        return Ok((config_text.to_owned(), Vec::new()));
    }
    let mut text = config_text.to_owned();
    let mut labels = Vec::new();
    for platform in bots {
        for path in block_paths(&platform) {
            let enabled_path = format!("{path}.enabled");
            if doc::get_path(&parsed, &enabled_path)
                .ok()
                .flatten()
                .is_some()
            {
                match doc::unset_text(&text, &enabled_path) {
                    Ok(Some(updated)) => text = updated,
                    Ok(None) => {}
                    Err(_) => {
                        // Fall back to a rendered document when the line editor cannot edit the shape.
                        let (value, _) = switch_off_messaging_value(&parsed, env_text)?;
                        let mut rendered = doc::render_value(&value, false);
                        if !rendered.ends_with('\n') {
                            rendered.push('\n');
                        }
                        return Ok((rendered, vec![platform_label(&platform)]));
                    }
                }
            }
        }
        let key = format!("platforms.{platform}.enabled");
        text = doc::set_text(&text, &key, &Value::Bool(false), true)
            .with_context(|| format!("switch off {platform}"))?;
        labels.push(platform_label(&platform));
    }
    Ok((text, labels))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn explicit_enabled_and_env_credentials_identify_bots_but_not_inbound_endpoints() {
        let config = json!({
            "platforms": {"telegram": {"enabled": true, "token": "T"}},
            "gateway": {"discord": {"enabled": true}},
            "slack": {"enabled": false}
        });
        let env =
            "DISCORD_BOT_TOKEN=x\nAPI_SERVER_KEY=y\nWEBHOOK_ENABLED=true\nSIGNAL_ACCOUNT=+1\n";
        let bots = enabled_bots(&config, env);
        assert_eq!(
            bots,
            vec![
                "discord".to_owned(),
                "signal".to_owned(),
                "telegram".to_owned()
            ]
        );
        assert!(!bots.contains(&"api_server".to_owned()));
        assert!(!bots.contains(&"webhook".to_owned()));
    }

    #[test]
    fn switch_off_preserves_tokens_comments_and_sets_top_level_false() {
        let config_text = "# my config\nplatforms:\n  telegram:\n    enabled: true\n    token: T\n  slack:\n    enabled: false\nmodel:\n  default: test\n";
        let updated =
            switch_off_messaging_config(config_text, "TELEGRAM_BOT_TOKEN=x\nSLACK_BOT_TOKEN=y\n")
                .unwrap();
        let (text, labels) = updated;
        assert_eq!(labels, vec!["Telegram".to_owned()]);
        assert!(text.starts_with("# my config\n"), "{text}");
        let parsed = doc::parse_document(&text).unwrap();
        assert_eq!(parsed["platforms"]["telegram"]["enabled"], json!(false));
        assert_eq!(parsed["platforms"]["telegram"]["token"], json!("T"));
        assert_eq!(parsed["platforms"]["slack"]["enabled"], json!(false));
        assert_eq!(parsed["model"]["default"], json!("test"));
        assert!(text.contains("# my config"));

        // A profile config without root sections gets a synthesized platforms block.
        let (value, labels) =
            switch_off_messaging_value(&json!({}), "DISCORD_BOT_TOKEN=x\n").unwrap();
        assert_eq!(labels, vec!["Discord".to_owned()]);
        assert_eq!(value["platforms"]["discord"]["enabled"], json!(false));
        assert!(value["platforms"]["discord"].get("token").is_none());
    }

    #[test]
    fn enabled_block_in_gateway_holder_is_switched_off_everywhere() {
        let config = json!({
            "platforms": {"telegram": {"enabled": true, "token": "T"}},
            "telegram": {"enabled": true},
            "gateway": {"telegram": {"enabled": true}, "platforms": {"telegram": {"enabled": true}}}
        });
        let (value, labels) = switch_off_messaging_value(&config, "").unwrap();
        assert_eq!(labels, vec!["Telegram".to_owned()]);
        assert_eq!(value["platforms"]["telegram"]["enabled"], json!(false));
        assert!(value["telegram"].get("enabled").is_none());
        assert!(value["gateway"]["telegram"].get("enabled").is_none());
        assert!(
            value["gateway"]["platforms"]["telegram"]
                .get("enabled")
                .is_none()
        );
    }
}
