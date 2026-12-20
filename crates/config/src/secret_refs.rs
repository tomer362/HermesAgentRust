//! Config writers keep credentials in `.env` and put only a `${VAR}` reference in `config.yaml`
//! (upstream `hermes_cli/config_secret_refs.py`).
//!
//! Derived variable names carry a hash of the exact endpoint or provider name so punctuation
//! variants (`my-host.com` / `my.host.com`, `a.com:8443` / `a.com/8443`) never share a key.

use sha2::{Digest, Sha256};

use serde_json::{Map, Value};

fn digest(text: &str) -> String {
    let hex: String = Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    hex[..8].to_ascii_uppercase()
}

fn env_slug(text: &str) -> String {
    let mut out = String::new();
    let mut previous_underscore = false;
    for ch in text.to_ascii_uppercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            previous_underscore = false;
        } else if !previous_underscore {
            out.push('_');
            previous_underscore = true;
        }
    }
    out.trim_matches('_').to_owned()
}

pub fn model_api_key_env() -> String {
    "HERMES_MODEL_API_KEY".to_owned()
}

pub fn aux_api_key_env(task: &str) -> String {
    if task == "delegation" {
        return "HERMES_DELEGATION_API_KEY".to_owned();
    }
    let plain = !task.is_empty()
        && task
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_');
    let mut slug: String = task
        .to_ascii_uppercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if !plain {
        slug = format!("{slug}_{}", digest(task));
    }
    format!("AUXILIARY_{slug}_API_KEY")
}

fn parse_url(url: &str) -> (String, String, Option<u16>, String) {
    let trimmed = url.trim();
    let (scheme, rest) = trimmed
        .split_once("://")
        .map(|(scheme, rest)| (scheme.to_ascii_lowercase(), rest))
        .unwrap_or_else(|| (String::new(), trimmed));
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let authority = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let (host, port) = if authority.starts_with('[') {
        match authority.find(']') {
            Some(end) => {
                let host = authority[..=end].to_ascii_lowercase();
                let port = authority[end + 1..]
                    .strip_prefix(':')
                    .and_then(|port| port.parse::<u16>().ok());
                (host, port)
            }
            None => (authority.to_ascii_lowercase(), None),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port))
                if port.chars().all(|ch| ch.is_ascii_digit()) && !port.is_empty() =>
            {
                (host.to_ascii_lowercase(), port.parse::<u16>().ok())
            }
            _ => (authority.to_ascii_lowercase(), None),
        }
    };
    (scheme, host, port, path.to_owned())
}

fn canonical_endpoint(base_url: &str) -> String {
    let (scheme, host, port, path) = parse_url(base_url);
    let port = port.unwrap_or(match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => 0,
    });
    let path = path.trim_end_matches('/');
    format!("{scheme}://{host}:{port}{path}")
}

pub fn endpoint_identity(base_url: &str) -> String {
    let (_, host, port, path) = parse_url(base_url);
    if host.is_empty() {
        return String::new();
    }
    let mut identity = host;
    if let Some(port) = port {
        identity = format!("{identity}_{port}");
    }
    let path = path.trim_matches('/');
    if !path.is_empty() && !path.eq_ignore_ascii_case("v1") {
        identity = format!("{identity}_{path}");
    }
    format!("{identity}_{}", digest(&canonical_endpoint(base_url)))
}

pub fn custom_endpoint_key_env(identity: &str) -> String {
    let slug = env_slug(identity);
    if slug.is_empty() {
        "HERMES_CUSTOM_API_KEY".to_owned()
    } else {
        format!("HERMES_CUSTOM_{slug}_API_KEY")
    }
}

pub fn endpoint_api_key_env(base_url: &str) -> String {
    let identity = endpoint_identity(base_url);
    if identity.is_empty() {
        model_api_key_env()
    } else {
        custom_endpoint_key_env(&identity)
    }
}

pub fn provider_name_key_env(name: &str) -> String {
    let slug = env_slug(name);
    let slug = if slug.is_empty() {
        "CUSTOM".to_owned()
    } else {
        slug
    };
    format!("HERMES_PROVIDER_{slug}_{}_API_KEY", digest(name))
}

pub fn is_env_reference(value: &Value) -> bool {
    let Some(text) = value.as_str() else {
        return false;
    };
    let trimmed = text.trim();
    let Some(inner) = trimmed
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    !inner.is_empty() && !inner.contains('}')
}

fn greedy_literal<'a>(object: &'a Map<String, Value>, parts: &[String]) -> Option<(String, usize)> {
    for consumed in (1..=parts.len()).rev() {
        let candidate = parts[..consumed].join(".");
        if object.contains_key(&candidate) {
            return Some((candidate, consumed));
        }
    }
    None
}

/// `parts` regrouped the way `_set_nested` walks them (existing literal dotted keys are one
/// segment, so `providers.lab.example.api_key` classifies as the provider block it writes).
pub fn literal_path(parts: &[String], raw: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0;
    let mut node: Option<&Value> = Some(raw);
    while index < parts.len() {
        let remaining = &parts[index..];
        if let Some(object) = node.and_then(Value::as_object)
            && let Some((literal, consumed)) = greedy_literal(object, remaining)
        {
            node = object.get(&literal);
            out.push(literal);
            index += consumed;
            continue;
        }
        let part = &parts[index];
        out.push(part.clone());
        node = match node {
            Some(Value::Array(items)) => part.parse::<usize>().ok().and_then(|pos| items.get(pos)),
            Some(Value::Object(map)) => map.get(part),
            _ => None,
        };
        index += 1;
    }
    out
}

fn config_block<'a>(parts: &[String], raw: &'a Value) -> Option<&'a Map<String, Value>> {
    let mut node = raw;
    for part in &parts[..parts.len().saturating_sub(1)] {
        node = match node {
            Value::Array(items) => part.parse::<usize>().ok().and_then(|pos| items.get(pos))?,
            Value::Object(map) => map.get(part)?,
            _ => return None,
        };
    }
    node.as_object()
}

fn block_base_url(block: Option<&Map<String, Value>>) -> String {
    let Some(block) = block else {
        return String::new();
    };
    ["base_url", "url", "api"]
        .iter()
        .find_map(|key| block.get(*key).and_then(Value::as_str))
        .map(|url| url.trim().to_owned())
        .unwrap_or_default()
}

fn custom_provider_entry_key_env(block: Option<&Map<String, Value>>, index: &str) -> String {
    let base_url = block_base_url(block);
    if !endpoint_identity(&base_url).is_empty() {
        return endpoint_api_key_env(&base_url);
    }
    let name = block
        .and_then(|block| block.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("custom_providers_{index}"));
    provider_name_key_env(&name)
}

/// The `.env` name for a credential config path `config set` stores by reference, or `None` for
/// paths it writes as given.
pub fn config_path_api_key_env(parts: &[String], raw: &Value) -> Option<String> {
    if parts.last().map(String::as_str) != Some("api_key") {
        return None;
    }
    let parts = literal_path(parts, raw);
    let head = &parts[..parts.len() - 1];
    match head {
        [model] if model == "model" => Some(model_api_key_env()),
        [delegation] if delegation == "delegation" => Some(aux_api_key_env("delegation")),
        [section, task] if section == "auxiliary" => Some(aux_api_key_env(task)),
        [section, name] if section == "providers" => Some(provider_name_key_env(name)),
        [section, index] if section == "custom_providers" => Some(custom_provider_entry_key_env(
            config_block(&parts, raw),
            index,
        )),
        _ => None,
    }
}

fn credential_blocks(config: &Value) -> Vec<&Map<String, Value>> {
    let mut blocks = Vec::new();
    if let Some(root) = config.as_object() {
        for key in ["model", "delegation"] {
            if let Some(block) = root.get(key).and_then(Value::as_object) {
                blocks.push(block);
            }
        }
        for section in ["auxiliary", "providers"] {
            if let Some(map) = root.get(section).and_then(Value::as_object) {
                blocks.extend(map.values().filter_map(Value::as_object));
            }
        }
        for section in ["custom_providers", "fallback_providers", "fallback_model"] {
            match root.get(section) {
                Some(Value::Array(rows)) => {
                    blocks.extend(rows.iter().filter_map(Value::as_object));
                }
                Some(Value::Object(row)) => blocks.push(row),
                _ => {}
            }
        }
    }
    blocks
}

/// True when a raw config block for another endpoint reads `env_name`.
pub fn other_endpoint_reads(
    config: &Value,
    env_name: &str,
    base_url: &str,
    own_provider: Option<&str>,
) -> bool {
    let reference = format!("${{{env_name}}}");
    let own = own_provider.and_then(|name| {
        config
            .get("providers")
            .and_then(Value::as_object)
            .and_then(|providers| providers.get(name))
            .and_then(Value::as_object)
    });
    let mine = canonical_endpoint(base_url);
    credential_blocks(config).into_iter().any(|block| {
        if Some(block) == own {
            return false;
        }
        let reads = block
            .get("api_key")
            .and_then(Value::as_str)
            .is_some_and(|value| value.trim() == reference)
            || ["key_env", "api_key_env"]
                .iter()
                .any(|key| block.get(*key).and_then(Value::as_str) == Some(env_name));
        if !reads {
            return false;
        }
        let block_url = block_base_url(Some(block));
        !block_url.is_empty() && canonical_endpoint(&block_url) != mine
    })
}

/// Base URL of the credential block at `parts` (for cross-endpoint write refusal).
pub fn config_path_base_url(parts: &[String], raw: &Value) -> String {
    let parts = literal_path(parts, raw);
    block_base_url(config_block(&parts, raw))
}

/// The value `config set` writes at `key` for a credential path: a literal string is replaced by
/// its `${VAR}` reference; references and non-strings are left untouched.
pub fn secret_ref_for(env_name: &str, value: &Value) -> Value {
    let Some(text) = value.as_str() else {
        return value.clone();
    };
    if text.trim().is_empty() || is_env_reference(value) {
        return value.clone();
    }
    Value::String(format!("${{{env_name}}}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document;
    use serde_json::json;

    #[test]
    fn env_names_match_upstream_conventions() {
        assert_eq!(model_api_key_env(), "HERMES_MODEL_API_KEY");
        assert_eq!(aux_api_key_env("vision"), "AUXILIARY_VISION_API_KEY");
        assert_eq!(aux_api_key_env("my_task"), "AUXILIARY_MY_TASK_API_KEY");
        assert_eq!(aux_api_key_env("delegation"), "HERMES_DELEGATION_API_KEY");
        assert!(aux_api_key_env("My_Task").starts_with("AUXILIARY_MY_TASK_"));
        assert!(aux_api_key_env("My_Task").ends_with("_API_KEY"));
        assert_ne!(aux_api_key_env("My_Task"), aux_api_key_env("my_task"));
    }

    #[test]
    fn endpoint_and_provider_names_are_hashed_and_distinct() {
        assert!(
            endpoint_api_key_env("http://localhost:11434/v1")
                .starts_with("HERMES_CUSTOM_LOCALHOST_11434_")
        );
        assert_ne!(
            endpoint_api_key_env("http://h:9/old/v1"),
            endpoint_api_key_env("http://h:9/new/v1")
        );
        assert_ne!(
            endpoint_api_key_env("https://my-host.com/v1"),
            endpoint_api_key_env("https://my.host.com/v1")
        );
        assert_ne!(
            endpoint_api_key_env("https://a.com/x_y/v1"),
            endpoint_api_key_env("https://a.com/x/y/v1")
        );
        assert_ne!(
            endpoint_api_key_env("https://a.com:8443/v1"),
            endpoint_api_key_env("https://a.com/8443")
        );
        assert_ne!(
            provider_name_key_env("my-host"),
            provider_name_key_env("my_host")
        );
    }

    #[test]
    fn config_paths_classify_credentials() {
        let raw = json!({
            "providers": {"lab.example": {"base_url": "https://lab.example/v1"}},
            "custom_providers": [
                {"name": "a", "base_url": "https://a.example/v1"},
                {"name": "one"},
            ],
        });
        let parts = document::split_key_path("providers.lab.example.api_key").unwrap();
        assert_eq!(
            config_path_api_key_env(&parts, &raw),
            Some(provider_name_key_env("lab.example"))
        );
        let parts = document::split_key_path("custom_providers.0.api_key").unwrap();
        assert_eq!(
            config_path_api_key_env(&parts, &raw),
            Some(endpoint_api_key_env("https://a.example/v1"))
        );
        let parts = document::split_key_path("custom_providers.1.api_key").unwrap();
        assert_eq!(
            config_path_api_key_env(&parts, &raw),
            Some(provider_name_key_env("one"))
        );
        let parts = document::split_key_path("model.api_key").unwrap();
        assert_eq!(
            config_path_api_key_env(&parts, &raw),
            Some("HERMES_MODEL_API_KEY".to_owned())
        );
    }

    #[test]
    fn explicit_references_are_kept() {
        assert_eq!(
            secret_ref_for("HERMES_MODEL_API_KEY", &json!("${MY_OWN_KEY}")),
            json!("${MY_OWN_KEY}")
        );
        assert_eq!(
            secret_ref_for("HERMES_MODEL_API_KEY", &json!("sk-secret")),
            json!("${HERMES_MODEL_API_KEY}")
        );
        assert!(is_env_reference(&json!("${env:FOO}")));
        assert!(!is_env_reference(&json!("prefix ${FOO}")));
    }
}
