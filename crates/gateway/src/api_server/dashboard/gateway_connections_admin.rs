//! Saved gateway connections and reach routes (`/api/gateway-connections*`,
//! `/webapp/gateway-connections/oauth/callback`).
//!
//! Bounded port of upstream `hermes_cli/gateway_connections.py`,
//! `gateway_connections_normalize.py`, `web_routers/gateway_connections.py` and the OAuth half of
//! `web_routers/gateway_connections_reach.py`: the machine-level `gateway-connections.json` store
//! (0600 atomic writes, corrupt backup aside, revision counter, secret redaction), CRUD +
//! launch-mode/primary/last-used mutations, OAuth PKCE native sign-in (flights + token store) and
//! the reachability probe. SSH tunnels/remote-serve lifecycle remain a bounded gap.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::super::GatewayState;
use super::{json_error, scope, state_write_lock};

const STORE_NAME: &str = "gateway-connections.json";
const TOKENS_NAME: &str = "gateway-connection-tokens.json";
const LOCAL_ID: &str = "local";
const REGISTRY_VERSION: i64 = 2;
const CALLBACK_PATH: &str = "/webapp/gateway-connections/oauth/callback";
const LOGIN_TTL_SECONDS: f64 = 600.0;
const MAX_FLIGHTS: usize = 64;
const MAX_QUARANTINED: usize = 20;

#[derive(Clone, Debug)]
pub(super) struct OAuthFlight {
    pub(super) connection_id: String,
    pub(super) base_url: String,
    verifier: String,
    redirect_uri: String,
    authorize_url: String,
    expires_at: f64,
}

#[derive(Clone, Debug)]
enum StoreError {
    NotFound(String),
    BadRequest(String),
    Busy(String),
}

fn store_root(state: &GatewayState) -> PathBuf {
    scope::state_root(&state.profile_root)
}

fn store_path(root: &Path) -> PathBuf {
    root.join(STORE_NAME)
}

fn tokens_path(root: &Path) -> PathBuf {
    root.join(TOKENS_NAME)
}

fn store_error_response(error: StoreError) -> Response {
    match error {
        StoreError::NotFound(message) => json_error(StatusCode::NOT_FOUND, message),
        StoreError::BadRequest(message) => json_error(StatusCode::BAD_REQUEST, message),
        StoreError::Busy(message) => json_error(StatusCode::SERVICE_UNAVAILABLE, message),
    }
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn js_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(|value| value.to_string())
            .or_else(|| number.as_f64().map(|value| value.to_string()))
            .unwrap_or_default(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| js_string(Some(item)))
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

fn label_key(label: &str) -> String {
    label.trim().to_lowercase()
}

fn label_slug(label: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in label.trim().to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug: String = slug.trim_matches('-').chars().take(48).collect();
    if slug.is_empty() {
        "connection".to_owned()
    } else {
        slug
    }
}

fn unique_label(candidate: &str, taken: &[String]) -> String {
    let base: String = candidate.trim().chars().take(60).collect();
    if base.is_empty() {
        return "Connection".to_owned();
    }
    let used: Vec<String> = taken.iter().map(|label| label_key(label)).collect();
    if !used.contains(&label_key(&base)) {
        return base;
    }
    let mut n = 2;
    loop {
        let next = format!("{base} {n}");
        if !used.contains(&label_key(&next)) {
            return next;
        }
        n += 1;
    }
}

fn connection_id_for_label(label: &str, taken: &[String]) -> String {
    let base = label_slug(label);
    if base != LOCAL_ID && !taken.iter().any(|id| id == &base) {
        return base;
    }
    let mut n = 2;
    loop {
        let next = format!("{base}-{n}");
        if next != LOCAL_ID && !taken.iter().any(|id| id == &next) {
            return next;
        }
        n += 1;
    }
}

fn atomic_write_json(path: &Path, value: &Value) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "store path has no parent directory".to_owned())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let rendered = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    use std::io::Write;
    temp.write_all(&rendered)
        .and_then(|()| temp.write_all(b"\n"))
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
    }
    temp.persist(path)
        .map_err(|error| error.error.to_string())?;
    Ok(())
}

fn read_doc(path: &Path) -> Result<(Option<Map<String, Value>>, bool), StoreError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((None, false)),
        Err(error) => {
            return Err(StoreError::Busy(format!(
                "gateway connections store is unreadable: {error}"
            )));
        }
    };
    let text = text.trim_start_matches('\u{feff}');
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Ok((Some(map), false)),
        _ => Ok((None, true)),
    }
}

fn revision_of(doc: Option<&Map<String, Value>>) -> i64 {
    doc.and_then(|doc| doc.get("revision"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

fn normalize_remote_base_url(raw: &str) -> Result<String, StoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StoreError::BadRequest(
            "Remote gateway URL is required.".to_owned(),
        ));
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = reqwest::Url::parse(&candidate).map_err(|error| {
        StoreError::BadRequest(format!("Remote gateway URL is not valid: {error}"))
    })?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(StoreError::BadRequest(format!(
            "Remote gateway URL must be http:// or https://, got {scheme}:"
        )));
    }
    let host = parsed
        .host_str()
        .map(|host| {
            if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]")
            } else {
                host.to_owned()
            }
        })
        .ok_or_else(|| {
            StoreError::BadRequest("Remote gateway URL is not valid: Invalid URL".to_owned())
        })?;
    let userinfo = match (parsed.username(), parsed.password()) {
        ("", None) => String::new(),
        (user, None) => format!("{user}@"),
        (user, Some(password)) => format!("{user}:{password}@"),
    };
    let default_port = if scheme == "http" { 80 } else { 443 };
    let port_part = parsed
        .port()
        .filter(|port| *port != default_port)
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let path = parsed.path().trim_end_matches('/');
    Ok(format!("{scheme}://{userinfo}{host}{port_part}{path}")
        .trim_end_matches('/')
        .to_owned())
}

fn host_label_from_base_url(raw: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(raw).ok()?;
    let host = parsed.host_str()?;
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    match parsed.port() {
        Some(port) if port != 80 && port != 443 => Some(format!("{host}:{port}")),
        _ => Some(host),
    }
}

fn header_name_allowed(name: &str) -> bool {
    const FORBIDDEN: [&str; 13] = [
        "authorization",
        "connection",
        "content-length",
        "content-type",
        "cookie",
        "host",
        "origin",
        "referer",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "x-hermes-session-token",
    ];
    !name.is_empty()
        && !FORBIDDEN.contains(&name.to_ascii_lowercase().as_str())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

fn sanitize_header_value(value: &str) -> String {
    value
        .chars()
        .filter(|ch| *ch != '\r' && *ch != '\n')
        .collect::<String>()
        .trim()
        .to_owned()
}

fn normalize_headers(raw: &Value) -> Value {
    let mut out = Map::new();
    if let Some(object) = raw.as_object() {
        for (name, secret) in object {
            let name = name.trim();
            if !header_name_allowed(name) {
                continue;
            }
            match secret {
                Value::String(text) => {
                    let value = sanitize_header_value(text);
                    if !value.is_empty() {
                        out.insert(
                            name.to_owned(),
                            json!({"encoding": "plain", "value": value}),
                        );
                    }
                }
                Value::Object(envelope) => {
                    let encoding = envelope
                        .get("encoding")
                        .and_then(Value::as_str)
                        .unwrap_or("plain");
                    let value = envelope.get("value").and_then(Value::as_str).unwrap_or("");
                    if !value.is_empty() && matches!(encoding, "" | "plain" | "safeStorage") {
                        out.insert(
                            name.to_owned(),
                            json!({
                                "encoding": if encoding.is_empty() { "plain" } else { encoding },
                                "value": value,
                            }),
                        );
                    }
                }
                _ => {}
            }
        }
    }
    Value::Object(out)
}

fn plain_secret(secret: Option<&Value>) -> String {
    match secret {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(map)) => {
            if map.get("encoding").and_then(Value::as_str) == Some("safeStorage") {
                return String::new();
            }
            map.get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        }
        _ => String::new(),
    }
}

fn token_preview(token: &str) -> Option<String> {
    if token.is_empty() {
        return None;
    }
    if token.chars().count() <= 8 {
        Some("set".to_owned())
    } else {
        let tail: String = token
            .chars()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        Some(format!("...{tail}"))
    }
}

fn stored_auth_mode(kind: &str, auth_mode: Option<&str>, token: Option<&Value>) -> String {
    let has_token = token.is_some_and(|value| !plain_secret(Some(value)).is_empty());
    if (kind == "cloud" && !has_token) || auth_mode == Some("oauth") {
        "oauth".to_owned()
    } else {
        "token".to_owned()
    }
}

fn parse_ssh_host(raw: &str) -> (String, String, Option<u16>) {
    let mut host = raw.trim();
    if host.len() >= 4 && host[..4].eq_ignore_ascii_case("ssh ") {
        host = host[4..].trim();
    }
    let (user, rest) = match host.split_once('@') {
        Some((user, rest)) => (user.to_owned(), rest),
        None => (String::new(), host),
    };
    let (host_part, port) = if rest.starts_with('[') {
        match rest.split_once(']') {
            Some((host, trailing)) => {
                let port = trailing
                    .strip_prefix(':')
                    .and_then(|value| value.parse::<u16>().ok());
                (host.trim_start_matches('[').to_owned(), port)
            }
            None => (rest.trim_start_matches('[').to_owned(), None),
        }
    } else if rest.matches(':').count() == 1 {
        match rest.rsplit_once(':') {
            Some((host, raw_port)) if raw_port.chars().all(|ch| ch.is_ascii_digit()) => {
                (host.to_owned(), raw_port.parse::<u16>().ok())
            }
            _ => (rest.to_owned(), None),
        }
    } else {
        (rest.to_owned(), None)
    };
    (host_part, user, port)
}

fn normalize_ssh_fields(
    host: &str,
    user: &str,
    port: Option<i64>,
    key_path: &str,
    remote_hermes_path: &str,
    remote_profile: &str,
) -> Result<Map<String, Value>, StoreError> {
    let (parsed_host, parsed_user, parsed_port) = parse_ssh_host(host);
    if parsed_host.trim().is_empty() {
        return Err(StoreError::BadRequest(
            "SSH connections need a host.".to_owned(),
        ));
    }
    let mut out = Map::new();
    out.insert("host".to_owned(), json!(parsed_host));
    let user = if user.trim().is_empty() {
        parsed_user
    } else {
        user.trim().to_owned()
    };
    if !user.is_empty() {
        out.insert("user".to_owned(), json!(user));
    }
    let explicit_port = port
        .filter(|value| *value > 0 && *value <= 65535)
        .map(|value| value as u16);
    let effective = explicit_port.or(parsed_port);
    if let Some(effective) = effective
        && effective != 22
    {
        out.insert("port".to_owned(), json!(effective));
    }
    if !key_path.trim().is_empty() {
        out.insert("keyPath".to_owned(), json!(key_path.trim()));
    }
    if !remote_hermes_path.trim().is_empty() {
        out.insert(
            "remoteHermesPath".to_owned(),
            json!(remote_hermes_path.trim()),
        );
    }
    let remote_profile = remote_profile.trim();
    if !remote_profile.is_empty()
        && remote_profile
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
        && !matches!(remote_profile, "hermes" | "test" | "tmp" | "root" | "sudo")
    {
        out.insert("remoteProfile".to_owned(), json!(remote_profile));
    }
    Ok(out)
}

fn normalize_registry(doc: Option<&Map<String, Value>>) -> Value {
    let parsed = doc.cloned().unwrap_or_default();
    let mut connections: Vec<Value> = Vec::new();
    let mut quarantined: Vec<Value> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    let quarantine = |reason: &str, entry: Value, quarantined: &mut Vec<Value>| {
        if quarantined.len() < MAX_QUARANTINED {
            quarantined.push(json!({"reason": reason, "entry": entry}));
        }
    };
    if let Some(items) = parsed.get("quarantined").and_then(Value::as_array) {
        for item in items {
            if let Some(object) = item.as_object()
                && let Some(entry) = object.get("entry")
            {
                quarantine(
                    object
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown"),
                    entry.clone(),
                    &mut quarantined,
                );
            }
        }
    }
    let raw_connections = parsed
        .get("connections")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for item in raw_connections {
        let Some(entry) = item.as_object() else {
            quarantine("entry-malformed", item, &mut quarantined);
            continue;
        };
        let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
        if !matches!(kind, "local" | "remote" | "cloud" | "ssh") {
            quarantine("entry-unrecognized-kind", item.clone(), &mut quarantined);
            continue;
        }
        let mut label = entry
            .get("label")
            .map(|value| js_string(Some(value)).trim().to_owned())
            .unwrap_or_default();
        if label.is_empty() {
            label = if kind == "ssh" {
                entry
                    .get("host")
                    .map(|value| js_string(Some(value)))
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "ssh".to_owned())
            } else {
                entry
                    .get("url")
                    .and_then(Value::as_str)
                    .and_then(host_label_from_base_url)
                    .unwrap_or_else(|| kind.to_owned())
            };
        }
        label = unique_label(&label, &labels);
        let id_value = entry
            .get("id")
            .map(|value| js_string(Some(value)).trim().to_owned())
            .unwrap_or_default();
        let mut cid = if kind == "local" {
            LOCAL_ID.to_owned()
        } else {
            id_value
        };
        if cid.is_empty() || (ids.contains(&cid) && kind != "local") {
            cid = connection_id_for_label(&label, &ids);
        }
        if ids.contains(&cid) {
            continue;
        }
        let mut clean = Map::new();
        clean.insert("id".to_owned(), json!(cid));
        clean.insert("kind".to_owned(), json!(kind));
        clean.insert("label".to_owned(), json!(label));
        let mut invalid = None;
        match kind {
            "remote" | "cloud" => {
                let raw_url = entry
                    .get("url")
                    .map(|value| js_string(Some(value)))
                    .unwrap_or_default();
                if raw_url.trim().is_empty() {
                    invalid = Some("entry-missing-url");
                } else {
                    match normalize_remote_base_url(&raw_url) {
                        Ok(url) => {
                            clean.insert("url".to_owned(), json!(url));
                            clean.insert(
                                "authMode".to_owned(),
                                json!(stored_auth_mode(
                                    kind,
                                    entry.get("authMode").and_then(Value::as_str),
                                    entry.get("token")
                                )),
                            );
                            if let Some(token) = entry.get("token") {
                                clean.insert("token".to_owned(), token.clone());
                            }
                            if let Some(headers) = entry.get("headers") {
                                let headers = normalize_headers(headers);
                                if headers.as_object().is_some_and(|map| !map.is_empty()) {
                                    clean.insert("headers".to_owned(), headers);
                                }
                            }
                            if kind == "cloud" {
                                for field in ["name", "org"] {
                                    let value = entry
                                        .get(field)
                                        .map(|value| js_string(Some(value)).trim().to_owned())
                                        .unwrap_or_default();
                                    if !value.is_empty() {
                                        clean.insert(field.to_owned(), json!(value));
                                    }
                                }
                            }
                        }
                        Err(_) => invalid = Some("entry-invalid-url"),
                    }
                }
            }
            "ssh" => {
                let host = entry
                    .get("host")
                    .map(|value| js_string(Some(value)))
                    .unwrap_or_default();
                let user = entry
                    .get("user")
                    .map(|value| js_string(Some(value)))
                    .unwrap_or_default();
                let port = entry.get("port").and_then(|value| {
                    value
                        .as_i64()
                        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
                });
                match normalize_ssh_fields(
                    &host,
                    &user,
                    port,
                    entry.get("keyPath").and_then(Value::as_str).unwrap_or(""),
                    entry
                        .get("remoteHermesPath")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    entry
                        .get("remoteProfile")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                ) {
                    Ok(fields) => {
                        clean.extend(fields);
                        if let Some(token) = entry.get("token") {
                            clean.insert("token".to_owned(), token.clone());
                        }
                    }
                    Err(_) => invalid = Some("entry-missing-ssh-host"),
                }
            }
            _ => {}
        }
        if let Some(reason) = invalid {
            quarantine(reason, item, &mut quarantined);
            continue;
        }
        labels.push(label_key(clean["label"].as_str().unwrap_or("")));
        ids.push(cid);
        connections.push(Value::Object(clean));
    }
    if !connections
        .iter()
        .any(|connection| connection.get("kind").and_then(Value::as_str) == Some("local"))
    {
        connections.insert(
            0,
            json!({"id": LOCAL_ID, "kind": "local", "label": "This device"}),
        );
    }
    let ids: Vec<String> = connections
        .iter()
        .filter_map(|connection| {
            connection
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let stored_primary = parsed
        .get("primary")
        .map(|value| js_string(Some(value)).trim().to_owned())
        .unwrap_or_default();
    let primary = if ids.contains(&stored_primary) {
        stored_primary
    } else {
        LOCAL_ID.to_owned()
    };
    let stored_last = parsed
        .get("lastUsed")
        .map(|value| js_string(Some(value)).trim().to_owned())
        .unwrap_or_default();
    let last_used = if ids.contains(&stored_last) {
        stored_last
    } else {
        primary.clone()
    };
    let launch_mode = if parsed.get("launchMode").and_then(Value::as_str) == Some("last-used") {
        "last-used"
    } else {
        "primary"
    };
    let mut out = json!({
        "version": REGISTRY_VERSION,
        "primary": primary,
        "launchMode": launch_mode,
        "lastUsed": last_used,
        "connections": connections,
    });
    if !quarantined.is_empty() {
        out["quarantined"] = Value::Array(quarantined);
    }
    out
}

fn read_registry(root: &Path) -> Result<Value, StoreError> {
    let (doc, _corrupt) = read_doc(&store_path(root))?;
    let mut registry = normalize_registry(doc.as_ref());
    registry["revision"] = json!(revision_of(doc.as_ref()));
    Ok(registry)
}

fn public_connection(entry: &Value) -> Value {
    let mut out = Map::new();
    if let Some(object) = entry.as_object() {
        for (key, value) in object {
            if !matches!(key.as_str(), "token" | "headers" | "ownerTokens") {
                out.insert(key.clone(), value.clone());
            }
        }
        let token = plain_secret(object.get("token"));
        out.insert("tokenSet".to_owned(), json!(!token.is_empty()));
        out.insert(
            "tokenPreview".to_owned(),
            token_preview(&token).map_or(Value::Null, Value::String),
        );
        let header_names: Vec<String> = object
            .get("headers")
            .and_then(Value::as_object)
            .map(|headers| headers.keys().cloned().collect())
            .unwrap_or_default();
        out.insert("headerNames".to_owned(), json!(header_names));
    }
    Value::Object(out)
}

fn public_registry(registry: &Value) -> Value {
    let quarantined: Vec<Value> = registry
        .get("quarantined")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let object = item.as_object()?;
                    let label = object
                        .get("entry")
                        .and_then(Value::as_object)
                        .and_then(|entry| entry.get("label"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    Some(json!({
                        "reason": object.get("reason").and_then(Value::as_str).unwrap_or("unknown"),
                        "label": label,
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    let connections: Vec<Value> = registry
        .get("connections")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(public_connection).collect())
        .unwrap_or_default();
    json!({
        "version": registry.get("version").cloned().unwrap_or(json!(REGISTRY_VERSION)),
        "primary": registry.get("primary").cloned().unwrap_or(json!(LOCAL_ID)),
        "launchMode": registry.get("launchMode").cloned().unwrap_or(json!("primary")),
        "lastUsed": registry.get("lastUsed").cloned().unwrap_or(json!(LOCAL_ID)),
        "secureTokenStorage": true,
        "connections": connections,
        "quarantined": quarantined,
    })
}

fn registry_doc(registry: &Value, revision: i64, carried: Option<&Map<String, Value>>) -> Value {
    let mut doc = Map::new();
    doc.insert("version".to_owned(), json!(REGISTRY_VERSION));
    doc.insert("revision".to_owned(), json!(revision));
    if let Some(carried) = carried {
        for key in ["importedFrom", "importNotices", "quarantinedOverflow"] {
            if let Some(value) = carried.get(key) {
                doc.insert(key.to_owned(), value.clone());
            }
        }
    }
    for key in [
        "primary",
        "launchMode",
        "lastUsed",
        "connections",
        "quarantined",
    ] {
        if let Some(value) = registry.get(key) {
            doc.insert(key.to_owned(), value.clone());
        }
    }
    Value::Object(doc)
}

fn mutate_registry<T>(
    root: &Path,
    change: impl FnOnce(&mut Value) -> Result<T, StoreError>,
) -> Result<(Value, T), StoreError> {
    let _guard = state_write_lock();
    let path = store_path(root);
    let (doc, corrupt) = read_doc(&path)?;
    let current = normalize_registry(doc.as_ref());
    let mut updated = current.clone();
    let extra = change(&mut updated)?;
    let normalized = normalize_registry(updated.as_object());
    let revision = revision_of(doc.as_ref());
    let changed = normalized != current || doc.is_none();
    let final_revision = if changed { revision + 1 } else { revision };
    if changed {
        if corrupt && let Ok(bytes) = std::fs::read(&path) {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis());
            let backup = path.with_file_name(format!("{STORE_NAME}.corrupt-{stamp}"));
            let _ = std::fs::write(backup, bytes);
        }
        let document = registry_doc(&normalized, final_revision, doc.as_ref());
        atomic_write_json(&path, &document).map_err(StoreError::Busy)?;
    }
    let mut result = normalized;
    result["revision"] = json!(final_revision);
    Ok((result, extra))
}

fn token_doc(root: &Path) -> Result<Value, StoreError> {
    let path = tokens_path(root);
    let (doc, _corrupt) = read_doc(&path)?;
    let doc = doc.unwrap_or_default();
    let tokens = doc
        .get("tokens")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let unbound = doc
        .get("unbound")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let undecrypted = doc
        .get("undecrypted")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Ok(json!({
        "version": 1,
        "revision": revision_of(Some(&doc)),
        "tokens": Value::Object(tokens),
        "unbound": Value::Object(unbound),
        "undecrypted": Value::Object(undecrypted),
    }))
}

fn entry_by_id<'a>(registry: &'a Value, id: &str) -> Option<&'a Value> {
    registry
        .get("connections")
        .and_then(Value::as_array)?
        .iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
}

fn require_entry(registry: &Value, id: &str) -> Result<Value, StoreError> {
    entry_by_id(registry, id)
        .cloned()
        .ok_or_else(|| StoreError::NotFound(format!("No connection with id \"{id}\".")))
}

fn entry_url(entry: &Value) -> Option<String> {
    let raw = entry.get("url").and_then(Value::as_str)?;
    normalize_remote_base_url(raw).ok()
}

fn read_tokens(root: &Path, connection_id: &str) -> Result<Option<Value>, StoreError> {
    let registry = read_registry(root)?;
    let Some(entry) = entry_by_id(&registry, connection_id) else {
        return Ok(None);
    };
    let Some(url) = entry_url(entry) else {
        return Ok(None);
    };
    let doc = token_doc(root)?;
    let mut found = doc
        .get("tokens")
        .and_then(Value::as_object)
        .and_then(|tokens| tokens.get(connection_id))
        .cloned();
    if found.is_none() {
        found = doc
            .get("unbound")
            .and_then(Value::as_object)
            .and_then(|unbound| unbound.get(&url))
            .cloned()
            .map(|mut value| {
                if let Some(object) = value.as_object_mut() {
                    object.insert("baseUrl".to_owned(), json!(url));
                }
                value
            });
    }
    let Some(Value::Object(tokens)) = found else {
        return Ok(None);
    };
    let access = tokens
        .get("accessToken")
        .and_then(Value::as_str)
        .unwrap_or("");
    let bound = tokens
        .get("baseUrl")
        .and_then(Value::as_str)
        .and_then(|raw| normalize_remote_base_url(raw).ok());
    if access.is_empty() || bound.as_deref() != Some(url.as_str()) {
        return Ok(None);
    }
    Ok(Some(Value::Object(tokens)))
}

fn write_tokens(
    root: &Path,
    connection_id: &str,
    token_set: Option<Value>,
    issued_by: Option<&str>,
) -> Result<(), StoreError> {
    let _guard = state_write_lock();
    let registry = read_registry(root)?;
    let entry = require_entry(&registry, connection_id)?;
    let url = entry_url(&entry);
    if token_set.is_some() && url.is_none() {
        return Err(StoreError::BadRequest(format!(
            "\"{}\" has no gateway address to sign in to.",
            entry
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or(connection_id)
        )));
    }
    if let (Some(token_set), Some(issued_by)) = (token_set.as_ref(), issued_by) {
        let issued = normalize_remote_base_url(issued_by)
            .map_err(|_| StoreError::BadRequest("Could not validate token issuer.".to_owned()))?;
        if url.as_deref() != Some(issued.as_str()) {
            return Err(StoreError::BadRequest(format!(
                "\"{}\" changed address while signing in; sign in again.",
                entry
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or(connection_id)
            )));
        }
        if token_set
            .get("accessToken")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
        {
            return Err(StoreError::BadRequest(
                "A token set needs an accessToken.".to_owned(),
            ));
        }
    }
    let path = tokens_path(root);
    let mut doc = token_doc(root)?;
    if let Some(url) = url.as_deref()
        && let Some(unbound) = doc.get_mut("unbound").and_then(Value::as_object_mut)
    {
        unbound.remove(url);
    }
    let tokens = doc
        .get_mut("tokens")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| StoreError::Busy("token store is malformed".to_owned()))?;
    match token_set {
        Some(mut set) => {
            if let (Some(object), Some(url)) = (set.as_object_mut(), url.as_ref()) {
                object.insert("baseUrl".to_owned(), json!(url));
            }
            tokens.insert(connection_id.to_owned(), set);
        }
        None => {
            tokens.remove(connection_id);
        }
    }
    let revision = doc.get("revision").and_then(Value::as_i64).unwrap_or(0) + 1;
    doc["revision"] = json!(revision);
    atomic_write_json(&path, &doc).map_err(StoreError::Busy)
}

fn drop_tokens(root: &Path, ids: &[String]) {
    if ids.is_empty() || !tokens_path(root).exists() {
        return;
    }
    let Ok(mut doc) = token_doc(root) else {
        return;
    };
    let Some(tokens) = doc.get_mut("tokens").and_then(Value::as_object_mut) else {
        return;
    };
    let mut changed = false;
    for id in ids {
        changed |= tokens.remove(id).is_some();
    }
    if !changed {
        return;
    }
    let revision = doc.get("revision").and_then(Value::as_i64).unwrap_or(0) + 1;
    doc["revision"] = json!(revision);
    let _ = atomic_write_json(&tokens_path(root), &doc);
}

pub(super) fn relay_store_root(state: &GatewayState) -> PathBuf {
    store_root(state)
}

#[derive(Clone, Debug)]
pub(super) struct RelayOAuthTokens {
    pub(super) access_token: String,
    pub(super) refresh_token: String,
    pub(super) expires_at: i64,
    pub(super) provider: String,
    pub(super) base_url: String,
}

#[derive(Clone, Debug)]
pub(super) struct RelayConnectionSnapshot {
    pub(super) connection_id: String,
    pub(super) label: String,
    pub(super) kind: String,
    pub(super) base_url: Option<String>,
    pub(super) auth_mode: String,
    pub(super) headers: HashMap<String, String>,
    pub(super) token: String,
    pub(super) oauth: Option<RelayOAuthTokens>,
}

fn store_error_text(error: StoreError) -> String {
    match error {
        StoreError::NotFound(message)
        | StoreError::BadRequest(message)
        | StoreError::Busy(message) => message,
    }
}

fn parse_relay_oauth_tokens(value: &Value) -> Option<RelayOAuthTokens> {
    let access_token = value
        .get("accessToken")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if access_token.is_empty() {
        return None;
    }
    let expires_at = value
        .get("expiresAt")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_f64().map(|number| number as i64))
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(0);
    Some(RelayOAuthTokens {
        access_token,
        refresh_token: value
            .get("refreshToken")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        expires_at,
        provider: value
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        base_url: value
            .get("baseUrl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim_end_matches('/')
            .to_owned(),
    })
}

/// One registry read for the Webapp relay proxy: saved credential material for `connection_id`
/// (never exposed to public routes). `local` and unknown ids answer `None`.
pub(super) fn relay_snapshot(
    root: &Path,
    connection_id: &str,
) -> Result<Option<RelayConnectionSnapshot>, String> {
    let registry = read_registry(root).map_err(store_error_text)?;
    let Some(entry) = entry_by_id(&registry, connection_id) else {
        return Ok(None);
    };
    let kind = entry
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if kind == "local" {
        return Ok(None);
    }
    let label = entry
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or(connection_id)
        .to_owned();
    let auth_mode = entry
        .get("authMode")
        .and_then(Value::as_str)
        .unwrap_or("token")
        .to_owned();
    let oauth = if matches!(kind.as_str(), "remote" | "cloud") && auth_mode == "oauth" {
        read_tokens(root, connection_id)
            .map_err(store_error_text)?
            .as_ref()
            .and_then(parse_relay_oauth_tokens)
    } else {
        None
    };
    Ok(Some(RelayConnectionSnapshot {
        connection_id: connection_id.to_owned(),
        label,
        kind: kind.clone(),
        base_url: entry_url(entry),
        auth_mode,
        headers: connection_headers(entry),
        token: plain_secret(entry.get("token")),
        oauth,
    }))
}

/// What `connection_id` currently names (URL, SSH host or id), or `None` once removed: the relay
/// checks this after dialing so a connection removed mid-dial does not keep a live socket.
pub(super) fn relay_entry_identity(root: &Path, connection_id: &str) -> Option<String> {
    let registry = read_registry(root).ok()?;
    let entry = entry_by_id(&registry, connection_id)?;
    entry
        .get("url")
        .and_then(Value::as_str)
        .or_else(|| entry.get("host").and_then(Value::as_str))
        .map(str::to_owned)
        .or_else(|| entry.get("id").and_then(Value::as_str).map(str::to_owned))
}

pub(super) fn relay_parse_oauth_token_response(body: &Value) -> Result<Value, String> {
    parse_token_response(body)
}

pub(super) fn relay_write_oauth_tokens(
    root: &Path,
    connection_id: &str,
    token_set: Value,
    issued_by: &str,
) -> Result<(), String> {
    write_tokens(root, connection_id, Some(token_set), Some(issued_by)).map_err(store_error_text)
}

pub(super) fn relay_drop_oauth_tokens(root: &Path, connection_id: &str) {
    drop_tokens(root, &[connection_id.to_owned()]);
}

#[derive(Clone, Debug)]
enum NormalizedEntryInput {
    Local,
    Remote(Value),
    Ssh(Value),
}

fn connection_id_for_input(input_id: Option<&str>, label: &str, registry: &Value) -> String {
    if let Some(id) = input_id.map(str::trim).filter(|id| !id.is_empty()) {
        return id.to_owned();
    }
    let taken: Vec<String> = registry
        .get("connections")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    connection_id_for_label(label, &taken)
}

fn check_label(label: &str, input_id: Option<&str>, registry: &Value) -> Result<(), StoreError> {
    if label.is_empty() {
        return Err(StoreError::BadRequest(
            "Every connection needs a name. Give this instance a device name (e.g. \"Homelab\", \"Work laptop\").".to_owned(),
        ));
    }
    if label.chars().count() > 64 {
        return Err(StoreError::BadRequest(
            "Connection name is too long (max 64 characters).".to_owned(),
        ));
    }
    let key = label_key(label);
    if let Some(items) = registry.get("connections").and_then(Value::as_array) {
        for existing in items {
            if existing.get("id").and_then(Value::as_str) == input_id {
                continue;
            }
            let existing_label = existing.get("label").and_then(Value::as_str).unwrap_or("");
            if label_key(existing_label) == key {
                return Err(StoreError::BadRequest(format!(
                    "A connection named \"{existing_label}\" already exists. Connection names must be unique."
                )));
            }
        }
    }
    Ok(())
}

fn url_key(value: &str) -> String {
    value.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn ssh_key(entry: &Value) -> String {
    format!(
        "{}@{}:{}::{}",
        entry
            .get("user")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase(),
        entry
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase(),
        entry.get("port").and_then(Value::as_i64).unwrap_or(22),
        entry
            .get("remoteProfile")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
    )
}

fn normalize_connection_input(
    payload: &Map<String, Value>,
    existing: Option<&Value>,
    registry: &Value,
) -> Result<(String, NormalizedEntryInput), StoreError> {
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .or_else(|| existing.and_then(|entry| entry.get("kind").and_then(Value::as_str)))
        .unwrap_or("");
    let input_id = payload
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let mut merged = payload.clone();
    if let Some(existing) = existing
        && existing.get("kind").and_then(Value::as_str) == Some(kind)
    {
        let inherit = |field: &str, merged: &mut Map<String, Value>| {
            if !merged.contains_key(field)
                && let Some(value) = existing.get(field)
            {
                merged.insert(field.to_owned(), value.clone());
            }
        };
        for field in [
            "url",
            "authMode",
            "org",
            "host",
            "keyPath",
            "remoteHermesPath",
            "remoteProfile",
            "headers",
            "user",
        ] {
            inherit(field, &mut merged);
        }
        if !merged.contains_key("port")
            && let Some(port) = existing.get("port")
        {
            merged.insert("port".to_owned(), port.clone());
        }
        if kind == "cloud" {
            let same_url = match (merged.get("url"), existing.get("url")) {
                (Some(left), Some(right)) => match (
                    normalize_remote_base_url(&js_string(Some(left))),
                    normalize_remote_base_url(&js_string(Some(right))),
                ) {
                    (Ok(left), Ok(right)) => left == right,
                    _ => false,
                },
                _ => false,
            };
            if same_url
                && !merged.contains_key("name")
                && let Some(name) = existing.get("name")
            {
                merged.insert("name".to_owned(), name.clone());
            }
        }
    }
    if existing.is_none() {
        for field in [
            "url",
            "authMode",
            "org",
            "host",
            "keyPath",
            "remoteHermesPath",
            "remoteProfile",
            "headers",
            "user",
            "port",
        ] {
            if !payload.contains_key(field) {
                merged.remove(field);
            }
        }
    }
    let token_text = payload
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let token_value = if !token_text.is_empty() {
        Some(json!({"encoding": "plain", "value": token_text}))
    } else {
        existing.and_then(|entry| entry.get("token").cloned())
    };
    let mut label = payload
        .get("label")
        .and_then(Value::as_str)
        .or_else(|| existing.and_then(|entry| entry.get("label").and_then(Value::as_str)))
        .unwrap_or("")
        .trim()
        .to_owned();
    if label.is_empty() {
        label = existing
            .and_then(|entry| entry.get("label").and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_owned();
    }
    let check_id =
        input_id.or_else(|| existing.and_then(|entry| entry.get("id").and_then(Value::as_str)));
    check_label(&label, check_id, registry)?;
    let cid = connection_id_for_input(check_id, &label, registry);
    match kind {
        "local" => Ok((LOCAL_ID.to_owned(), NormalizedEntryInput::Local)),
        "remote" | "cloud" => {
            if input_id == Some(LOCAL_ID) {
                return Err(StoreError::BadRequest(
                    "The id \"local\" is reserved for the local connection.".to_owned(),
                ));
            }
            let raw_url = merged
                .get("url")
                .map(|value| js_string(Some(value)))
                .unwrap_or_default();
            let url = normalize_remote_base_url(&raw_url)?;
            if let Some(items) = registry.get("connections").and_then(Value::as_array) {
                for other in items {
                    let other_kind = other.get("kind").and_then(Value::as_str).unwrap_or("");
                    if matches!(other_kind, "remote" | "cloud")
                        && other.get("id").and_then(Value::as_str) != check_id
                        && other
                            .get("url")
                            .and_then(Value::as_str)
                            .is_some_and(|existing_url| url_key(existing_url) == url_key(&url))
                    {
                        return Err(StoreError::BadRequest(format!(
                            "A connection to this gateway URL already exists (\"{}\").",
                            other.get("label").and_then(Value::as_str).unwrap_or("")
                        )));
                    }
                }
            }
            let auth_mode = stored_auth_mode(
                kind,
                merged.get("authMode").and_then(Value::as_str),
                token_value.as_ref(),
            );
            let mut entry = Map::new();
            entry.insert("id".to_owned(), json!(cid));
            entry.insert("kind".to_owned(), json!(kind));
            entry.insert("label".to_owned(), json!(label));
            entry.insert("url".to_owned(), json!(url));
            entry.insert("authMode".to_owned(), json!(auth_mode));
            if kind == "remote" && auth_mode == "token" {
                if let Some(token) = token_value.as_ref() {
                    let plain = plain_secret(Some(token));
                    let kept_envelope = token.get("encoding").and_then(Value::as_str)
                        == Some("safeStorage")
                        && existing.is_some_and(|existing| existing.get("token") == Some(token));
                    if plain.is_empty() && !kept_envelope {
                        return Err(StoreError::BadRequest(
                            "Remote gateway session token is required.".to_owned(),
                        ));
                    }
                    entry.insert("token".to_owned(), token.clone());
                } else if existing
                    .and_then(|existing| existing.get("authMode").and_then(Value::as_str))
                    .is_none_or(|mode| mode != "oauth")
                {
                    return Err(StoreError::BadRequest(
                        "Remote gateway session token is required.".to_owned(),
                    ));
                }
            }
            if let Some(headers) = merged.get("headers") {
                let headers = normalize_headers(headers);
                if headers.as_object().is_some_and(|map| !map.is_empty()) {
                    entry.insert("headers".to_owned(), headers);
                }
            }
            if kind == "cloud" {
                for field in ["name", "org"] {
                    let value = merged
                        .get(field)
                        .map(|value| js_string(Some(value)).trim().to_owned())
                        .unwrap_or_default();
                    if !value.is_empty() {
                        entry.insert(field.to_owned(), json!(value));
                    }
                }
            }
            Ok((cid, NormalizedEntryInput::Remote(Value::Object(entry))))
        }
        "ssh" => {
            if input_id == Some(LOCAL_ID) {
                return Err(StoreError::BadRequest(
                    "The id \"local\" is reserved for the local connection.".to_owned(),
                ));
            }
            let host = merged
                .get("host")
                .map(|value| js_string(Some(value)))
                .unwrap_or_default();
            let user = merged
                .get("user")
                .map(|value| js_string(Some(value)))
                .unwrap_or_default();
            let port = merged.get("port").and_then(|value| {
                value
                    .as_i64()
                    .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
            });
            let fields = normalize_ssh_fields(
                &host,
                &user,
                port,
                merged.get("keyPath").and_then(Value::as_str).unwrap_or(""),
                merged
                    .get("remoteHermesPath")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                merged
                    .get("remoteProfile")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )?;
            let mut entry = Map::new();
            entry.insert("id".to_owned(), json!(cid));
            entry.insert("kind".to_owned(), json!("ssh"));
            entry.insert("label".to_owned(), json!(label));
            entry.extend(fields);
            if let Some(token) = token_value.as_ref() {
                entry.insert("token".to_owned(), token.clone());
            }
            let candidate = Value::Object(entry.clone());
            if let Some(items) = registry.get("connections").and_then(Value::as_array) {
                for other in items {
                    if other.get("kind").and_then(Value::as_str) == Some("ssh")
                        && other.get("id").and_then(Value::as_str) != check_id
                        && ssh_key(other) == ssh_key(&candidate)
                    {
                        return Err(StoreError::BadRequest(format!(
                            "A connection to this SSH host already exists (\"{}\").",
                            other.get("label").and_then(Value::as_str).unwrap_or("")
                        )));
                    }
                }
            }
            Ok((cid, NormalizedEntryInput::Ssh(Value::Object(entry))))
        }
        other => Err(StoreError::BadRequest(format!(
            "Unknown connection kind: {}",
            if other.is_empty() { "undefined" } else { other }
        ))),
    }
}

fn save_connection_entry(
    root: &Path,
    payload: &Map<String, Value>,
) -> Result<(Value, Value, bool), StoreError> {
    let existing_id = payload
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let before = {
        let registry = read_registry(root)?;
        existing_id
            .as_deref()
            .and_then(|id| entry_by_id(&registry, id))
            .cloned()
    };
    let (registry, entry) = mutate_registry(root, |registry| {
        let existing = existing_id
            .as_deref()
            .and_then(|id| entry_by_id(registry, id))
            .cloned();
        let (cid, normalized) = normalize_connection_input(payload, existing.as_ref(), registry)?;
        let entry = match normalized {
            NormalizedEntryInput::Local => {
                json!({"id": LOCAL_ID, "kind": "local", "label": payload.get("label").and_then(Value::as_str).unwrap_or("This device").trim()})
            }
            NormalizedEntryInput::Remote(value) | NormalizedEntryInput::Ssh(value) => value,
        };
        let _ = cid;
        let mut connections = registry
            .get("connections")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let entry_id = entry
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if let Some(index) = connections
            .iter()
            .position(|item| item.get("id").and_then(Value::as_str) == Some(entry_id.as_str()))
        {
            let keep_owner = entry.get("kind").and_then(Value::as_str) == Some("ssh")
                && connections[index].get("kind").and_then(Value::as_str) == Some("ssh")
                && !entry.get("ownerTokens").is_some();
            let mut entry = entry.clone();
            if keep_owner
                && let Some(owner_tokens) = connections[index].get("ownerTokens")
                && let Some(object) = entry.as_object_mut()
            {
                object.insert("ownerTokens".to_owned(), owner_tokens.clone());
            }
            connections[index] = entry.clone();
        } else {
            connections.push(entry.clone());
        }
        registry["connections"] = Value::Array(connections);
        Ok(entry)
    })?;
    let saved_id = entry
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let before_dial = before.as_ref().map(|entry| {
        (
            entry.get("kind").cloned(),
            entry.get("url").cloned(),
            entry.get("authMode").cloned(),
            entry.get("ownerTokens").cloned(),
        )
    });
    let after_dial = (
        entry.get("kind").cloned(),
        entry.get("url").cloned(),
        entry.get("authMode").cloned(),
        entry.get("ownerTokens").cloned(),
    );
    let dial_moved = before_dial.is_some() && before_dial != Some(after_dial);
    if dial_moved {
        drop_tokens(root, &[saved_id]);
    }
    Ok((public_connection(&entry), registry, dial_moved))
}

// ---- HTTP handlers -------------------------------------------------------

/// `GET /api/gateway-connections`.
pub(super) async fn list_connections(State(state): State<GatewayState>) -> Response {
    let root = store_root(&state);
    let result =
        tokio::task::spawn_blocking(move || read_registry(&root).map(|reg| public_registry(&reg)))
            .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => store_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read gateway connections",
        ),
    }
}

/// `POST /api/gateway-connections`.
pub(super) async fn save_connection(State(state): State<GatewayState>, body: Bytes) -> Response {
    let payload: Map<String, Value> = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(map)) => map,
        _ => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "A connection save needs a JSON object.",
            );
        }
    };
    let root = store_root(&state);
    let result = tokio::task::spawn_blocking(move || save_connection_entry(&root, &payload)).await;
    match result {
        Ok(Ok((connection, registry, dial_moved))) => {
            if dial_moved && let Some(id) = connection.get("id").and_then(Value::as_str) {
                super::webapp_relay_admin::close_gateway_sockets(&state, id);
            }
            Json(json!({
                "ok": true,
                "connection": connection,
                "registry": public_registry(&registry),
            }))
            .into_response()
        }
        Ok(Err(error)) => store_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save gateway connection",
        ),
    }
}

/// `DELETE /api/gateway-connections/{connection_id}`.
pub(super) async fn remove_connection(
    State(state): State<GatewayState>,
    AxumPath(connection_id): AxumPath<String>,
) -> Response {
    let root = store_root(&state);
    let close_id = connection_id.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, StoreError> {
        let current = require_entry(&read_registry(&root)?, &connection_id)?;
        if current.get("kind").and_then(Value::as_str) == Some("local") {
            return Err(StoreError::BadRequest(
                "The local connection cannot be removed.".to_owned(),
            ));
        }
        let (registry, _) = mutate_registry(&root, |registry| {
            let mut connections = registry
                .get("connections")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            connections.retain(|entry| {
                entry.get("id").and_then(Value::as_str) != Some(connection_id.as_str())
            });
            registry["connections"] = Value::Array(connections);
            if registry.get("primary").and_then(Value::as_str) == Some(connection_id.as_str()) {
                registry["primary"] = json!(LOCAL_ID);
            }
            if registry.get("lastUsed").and_then(Value::as_str) == Some(connection_id.as_str()) {
                registry["lastUsed"] = registry["primary"].clone();
            }
            Ok(())
        })?;
        drop_tokens(&root, &[connection_id]);
        Ok(registry)
    })
    .await;
    match result {
        Ok(Ok(registry)) => {
            super::webapp_relay_admin::close_gateway_sockets(&state, &close_id);
            {
                let mut flights = state
                    .dashboard
                    .gateway_oauth_flights
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                flights.retain(|_, flight| flight.connection_id != close_id);
            }
            Json(json!({"ok": true, "registry": public_registry(&registry)})).into_response()
        }
        Ok(Err(error)) => store_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to remove gateway connection",
        ),
    }
}

/// `POST /api/gateway-connections/launch-mode`.
pub(super) async fn set_launch_mode(State(state): State<GatewayState>, body: Bytes) -> Response {
    let mode = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| value.get("mode").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let root = store_root(&state);
    let result = tokio::task::spawn_blocking(move || {
        if !matches!(mode.as_str(), "primary" | "last-used") {
            return Err(StoreError::BadRequest(format!(
                "Unknown connection launch mode \"{mode}\"."
            )));
        }
        let (registry, _) = mutate_registry(&root, |registry| {
            registry["launchMode"] = json!(mode);
            Ok(())
        })?;
        Ok(registry)
    })
    .await;
    match result {
        Ok(Ok(registry)) => {
            Json(json!({"ok": true, "registry": public_registry(&registry)})).into_response()
        }
        Ok(Err(error)) => store_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to set connection launch mode",
        ),
    }
}

/// `POST /api/gateway-connections/last-used`.
pub(super) async fn set_last_used(State(state): State<GatewayState>, body: Bytes) -> Response {
    let id = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| value.get("id").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let root = store_root(&state);
    let result = tokio::task::spawn_blocking(move || {
        let (registry, _) = mutate_registry(&root, |registry| {
            require_entry(registry, &id)?;
            registry["lastUsed"] = json!(id);
            Ok(())
        })?;
        Ok(registry)
    })
    .await;
    match result {
        Ok(Ok(registry)) => {
            Json(json!({"ok": true, "registry": public_registry(&registry)})).into_response()
        }
        Ok(Err(error)) => store_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to set last-used connection",
        ),
    }
}

/// `POST /api/gateway-connections/{connection_id}/primary`.
pub(super) async fn set_primary(
    State(state): State<GatewayState>,
    AxumPath(connection_id): AxumPath<String>,
) -> Response {
    let root = store_root(&state);
    let result = tokio::task::spawn_blocking(move || {
        let (registry, _) = mutate_registry(&root, |registry| {
            require_entry(registry, &connection_id)?;
            registry["primary"] = json!(connection_id);
            Ok(())
        })?;
        Ok(registry)
    })
    .await;
    match result {
        Ok(Ok(registry)) => {
            Json(json!({"ok": true, "registry": public_registry(&registry)})).into_response()
        }
        Ok(Err(error)) => store_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to set primary connection",
        ),
    }
}

fn connection_headers(entry: &Value) -> HashMap<String, String> {
    entry
        .get("headers")
        .and_then(Value::as_object)
        .map(|headers| {
            headers
                .iter()
                .filter_map(|(name, secret)| {
                    let value = sanitize_header_value(&plain_secret(Some(secret)));
                    (!value.is_empty()).then(|| (name.clone(), value))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `POST /api/gateway-connections/{connection_id}/test`.
pub(super) async fn test_connection(
    State(state): State<GatewayState>,
    AxumPath(connection_id): AxumPath<String>,
) -> Response {
    let root = store_root(&state);
    let result = tokio::task::spawn_blocking(move || -> Result<Value, StoreError> {
        let registry = read_registry(&root)?;
        let entry = require_entry(&registry, &connection_id)?;
        let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "local" {
            return Ok(json!({"ok": true, "baseUrl": null, "version": super::super::VERSION}));
        }
        if kind == "ssh" {
            return Err(StoreError::Busy(
                "SSH tunnels are not available in this build.".to_owned(),
            ));
        }
        let base_url = entry_url(&entry).ok_or_else(|| {
            StoreError::BadRequest("This connection has no gateway address.".to_owned())
        })?;
        let mut headers = connection_headers(&entry);
        let auth_mode = entry
            .get("authMode")
            .and_then(Value::as_str)
            .unwrap_or("token");
        if auth_mode == "oauth" {
            let tokens = read_tokens(&root, &connection_id)?.ok_or_else(|| {
                StoreError::BadRequest(
                    "This connection is not signed in. Sign in to it first.".to_owned(),
                )
            })?;
            let access = tokens
                .get("accessToken")
                .and_then(Value::as_str)
                .unwrap_or("");
            headers.insert("Authorization".to_owned(), format!("Bearer {access}"));
        } else {
            let token = plain_secret(entry.get("token"));
            if token.is_empty() {
                return Err(StoreError::BadRequest(
                    "This connection has no saved session token. Edit the connection and paste one."
                        .to_owned(),
                ));
            }
            headers.insert("X-Hermes-Session-Token".to_owned(), token);
        }
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                StoreError::BadRequest(format!("Could not reach the gateway: {error}"))
            })?;
        let mut request = client.get(format!("{base_url}/api/status"));
        for (name, value) in &headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = request.send().map_err(|error| {
            StoreError::BadRequest(format!("Could not reach the gateway: {error}"))
        })?;
        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            return Err(StoreError::BadRequest(format!(
                "The gateway refused the saved credential (HTTP {status})."
            )));
        }
        if status >= 400 {
            return Err(StoreError::BadRequest(format!(
                "The gateway answered HTTP {status}."
            )));
        }
        let body: Value = response.json().unwrap_or_else(|_| json!({}));
        Ok(json!({
            "ok": true,
            "baseUrl": base_url,
            "version": body.get("version").cloned().unwrap_or(Value::Null),
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => store_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to test gateway connection",
        ),
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&value[index + 1..index + 3], 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        if bytes[index] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[index]);
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn endpoint(base_url: &str, path: &str) -> String {
    format!("{}{}", base_url.trim_end_matches('/'), path)
}

fn base64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn random_bytes(count: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(count + 16);
    while bytes.len() < count {
        bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    bytes.truncate(count);
    bytes
}

fn loopback_redirect(bound_host: &str, bound_port: u16) -> String {
    let host = if bound_host.trim_matches(['[', ']']) == "::1" {
        "[::1]"
    } else {
        "127.0.0.1"
    };
    format!("http://{host}:{bound_port}{CALLBACK_PATH}")
}

fn host_and_port(headers: &HeaderMap) -> (String, Option<u16>) {
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return (String::new(), None);
    };
    let host = host.trim();
    if let Some(rest) = host.strip_prefix('[')
        && let Some((addr, trailing)) = rest.split_once(']')
    {
        let port = trailing
            .strip_prefix(':')
            .and_then(|value| value.parse::<u16>().ok());
        return (addr.to_owned(), port);
    }
    match host.rsplit_once(':') {
        Some((name, raw_port)) if raw_port.chars().all(|ch| ch.is_ascii_digit()) => {
            (name.to_owned(), raw_port.parse::<u16>().ok())
        }
        _ => (host.to_owned(), None),
    }
}

fn flight_view(flight: &OAuthFlight) -> Value {
    json!({
        "authorizeUrl": flight.authorize_url,
        "redirectUri": flight.redirect_uri,
        "expiresAt": flight.expires_at as i64,
    })
}

fn gc_flights(flights: &mut HashMap<String, OAuthFlight>) {
    let now = now_seconds();
    flights.retain(|_, flight| flight.expires_at > now);
}

/// `POST /api/gateway-connections/{connection_id}/oauth/start`.
pub(super) async fn oauth_start(
    State(state): State<GatewayState>,
    AxumPath(connection_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let provider = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("provider")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let (bound_host, bound_port) = host_and_port(&headers);
    let Some(bound_port) = bound_port else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "This gateway's listener has not bound a port yet.",
        );
    };
    let root = store_root(&state);
    let redirect_uri = loopback_redirect(&bound_host, bound_port);
    let flights_lock = Arc::clone(&state.dashboard.gateway_oauth_flights);
    enum StartError {
        Store(StoreError),
        OAuth(String),
    }
    let result = tokio::task::spawn_blocking(move || -> Result<Value, StartError> {
        let registry = read_registry(&root).map_err(StartError::Store)?;
        let entry = require_entry(&registry, &connection_id).map_err(StartError::Store)?;
        let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
        if !matches!(kind, "remote" | "cloud")
            || entry.get("authMode").and_then(Value::as_str) != Some("oauth")
        {
            return Err(StartError::Store(StoreError::BadRequest(format!(
                "\"{}\" does not sign in with OAuth.",
                entry.get("label").and_then(Value::as_str).unwrap_or(&connection_id)
            ))));
        }
        let base_url = entry_url(&entry).ok_or_else(|| {
            StartError::Store(StoreError::BadRequest(
                "This connection has no gateway address.".to_owned(),
            ))
        })?;
        {
            let mut flights = flights_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            gc_flights(&mut flights);
            if let Some(existing) = flights.values().find(|flight| {
                flight.connection_id == connection_id
                    && flight.base_url == base_url
                    && flight.redirect_uri == redirect_uri
            }) {
                return Ok(flight_view(existing));
            }
        }
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| StartError::OAuth(format!("Could not reach {base_url}: {error}")))?;
        let mut status_request = client.get(endpoint(&base_url, "/api/status"));
        for (name, value) in connection_headers(&entry) {
            status_request = status_request.header(name.as_str(), value.as_str());
        }
        let response = status_request
            .send()
            .map_err(|error| StartError::OAuth(format!("Could not reach {base_url}: {error}")))?;
        if response.status().as_u16() != 200 {
            return Err(StartError::OAuth(format!(
                "{base_url} answered /api/status with {}.",
                response.status().as_u16()
            )));
        }
        let status: Value = response
            .json()
            .map_err(|_| StartError::OAuth(format!("{base_url} did not answer /api/status with JSON.")))?;
        let supports = status
            .get("auth_flows")
            .and_then(Value::as_array)
            .is_some_and(|flows| flows.iter().any(|flow| flow.as_str() == Some("native_pkce")));
        if !supports {
            return Err(StartError::OAuth(format!(
                "{base_url} does not offer native sign-in (no interactive sign-in provider, or an older Hermes). Update that gateway or connect with a session token."
            )));
        }
        let verifier = base64url(&random_bytes(32));
        let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
        let state_token = base64url(&random_bytes(24));
        let mut authorize = format!(
            "{}?code_challenge={}&code_challenge_method=S256&redirect_uri={}&state={}",
            endpoint(&base_url, "/auth/native/authorize"),
            super::percent_encode(&challenge),
            super::percent_encode(&redirect_uri),
            super::percent_encode(&state_token)
        );
        if !provider.trim().is_empty() {
            authorize.push_str(&format!("&provider={}", super::percent_encode(provider.trim())));
        }
        let expires_at = now_seconds() + LOGIN_TTL_SECONDS;
        let flight = OAuthFlight {
            connection_id: connection_id.clone(),
            base_url: base_url.clone(),
            verifier,
            redirect_uri: redirect_uri.clone(),
            authorize_url: authorize.clone(),
            expires_at,
        };
        let view = flight_view(&flight);
        let mut flights = flights_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        gc_flights(&mut flights);
        if flights.len() >= MAX_FLIGHTS {
            return Err(StartError::OAuth(
                "Too many sign-ins are in progress; finish or wait for one.".to_owned(),
            ));
        }
        flights.insert(state_token, flight);
        let mut payload = view;
        payload["ok"] = json!(true);
        Ok(payload)
    })
    .await;
    match result {
        Ok(Ok(mut view)) => {
            view["ok"] = json!(true);
            Json(view).into_response()
        }
        Ok(Err(StartError::Store(error))) => store_error_response(error),
        Ok(Err(StartError::OAuth(message))) => json_error(StatusCode::BAD_GATEWAY, message),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to start gateway sign-in",
        ),
    }
}

fn parse_token_response(body: &Value) -> Result<Value, String> {
    let access = body
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    if access.is_empty() {
        return Err("The gateway's token response has no access token.".to_owned());
    }
    let expires_at = body
        .get("expires_at")
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))
        })
        .unwrap_or(0.0);
    Ok(json!({
        "accessToken": access,
        "refreshToken": body.get("refresh_token").and_then(Value::as_str).unwrap_or(""),
        "expiresAt": expires_at as i64,
        "provider": body.get("provider").and_then(Value::as_str).unwrap_or(""),
        "userId": body.get("user_id").and_then(Value::as_str).unwrap_or(""),
    }))
}

fn complete_sign_in(
    root: &Path,
    flights_lock: &Arc<std::sync::Mutex<HashMap<String, OAuthFlight>>>,
    code: &str,
    state_token: &str,
    error: &str,
    error_description: &str,
    connection_id: &str,
) -> Result<Value, StoreError> {
    let flight = {
        let mut flights = flights_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        gc_flights(&mut flights);
        let Some(flight) = flights.get(state_token) else {
            return Err(StoreError::BadRequest(
                "This sign-in is unknown or expired. Start it again from Settings → Gateways."
                    .to_owned(),
            ));
        };
        if !connection_id.is_empty() && flight.connection_id != connection_id {
            return Err(StoreError::BadRequest(
                "That redirect belongs to another connection's sign-in.".to_owned(),
            ));
        }
        let flight = flight.clone();
        flights.remove(state_token);
        flight
    };
    if !error.is_empty() {
        let detail = if error_description.is_empty() {
            String::new()
        } else {
            format!(" ({error_description})")
        };
        return Err(StoreError::BadRequest(format!(
            "The gateway refused the sign-in: {error}{detail}"
        )));
    }
    if code.is_empty() {
        return Err(StoreError::BadRequest(
            "The sign-in redirect carried no authorization code.".to_owned(),
        ));
    }
    let registry = read_registry(root)?;
    let entry = entry_by_id(&registry, &flight.connection_id)
        .cloned()
        .ok_or_else(|| {
            StoreError::BadRequest(
                "The connection changed while signing in; sign in again.".to_owned(),
            )
        })?;
    let current_url = entry_url(&entry);
    if current_url.as_deref() != Some(flight.base_url.as_str()) {
        return Err(StoreError::BadRequest(
            "The connection changed while signing in; sign in again.".to_owned(),
        ));
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| {
            StoreError::BadRequest(format!(
                "Could not reach {} to finish signing in: {error}",
                flight.base_url
            ))
        })?;
    let mut request = client
        .post(endpoint(&flight.base_url, "/auth/native/token"))
        .json(&json!({"code": code, "code_verifier": flight.verifier}));
    for (name, value) in connection_headers(&entry) {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = request.send().map_err(|error| {
        StoreError::BadRequest(format!(
            "Could not reach {} to finish signing in: {error}",
            flight.base_url
        ))
    })?;
    if response.status().as_u16() != 200 {
        return Err(StoreError::BadRequest(format!(
            "{} refused the sign-in code ({}).",
            flight.base_url,
            response.status().as_u16()
        )));
    }
    let body: Value = response.json().unwrap_or_else(|_| json!({}));
    let tokens = parse_token_response(&body).map_err(StoreError::BadRequest)?;
    let provider = tokens
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let user_id = tokens
        .get("userId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    write_tokens(
        root,
        &flight.connection_id,
        Some(tokens),
        Some(&flight.base_url),
    )?;
    Ok(json!({
        "connectionId": flight.connection_id,
        "provider": provider,
        "userId": user_id,
    }))
}

/// `POST /api/gateway-connections/{connection_id}/oauth/complete`.
pub(super) async fn oauth_complete(
    State(state): State<GatewayState>,
    AxumPath(connection_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let callback = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| value.get("url").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let parsed = match reqwest::Url::parse(callback.trim()) {
        Ok(parsed) => parsed,
        Err(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "That address is not a Hermes gateway sign-in redirect.",
            );
        }
    };
    if parsed.path().trim_end_matches('/') != CALLBACK_PATH {
        return json_error(
            StatusCode::BAD_REQUEST,
            "That address is not a Hermes gateway sign-in redirect.",
        );
    }
    let mut code = String::new();
    let mut state_token = String::new();
    let mut error = String::new();
    let mut error_description = String::new();
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "code" if code.is_empty() => code = value.into_owned(),
            "state" if state_token.is_empty() => state_token = value.into_owned(),
            "error" if error.is_empty() => error = value.into_owned(),
            "error_description" if error_description.is_empty() => {
                error_description = value.into_owned();
            }
            _ => {}
        }
    }
    let root = store_root(&state);
    let flights = Arc::clone(&state.dashboard.gateway_oauth_flights);
    let result = tokio::task::spawn_blocking(move || {
        complete_sign_in(
            &root,
            &flights,
            &code,
            &state_token,
            &error,
            &error_description,
            &connection_id,
        )
    })
    .await;
    match result {
        Ok(Ok(mut value)) => {
            value["ok"] = json!(true);
            Json(value).into_response()
        }
        Ok(Err(error)) => store_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to complete gateway sign-in",
        ),
    }
}

/// `GET /api/gateway-connections/{connection_id}/oauth`.
pub(super) async fn oauth_status(
    State(state): State<GatewayState>,
    AxumPath(connection_id): AxumPath<String>,
) -> Response {
    let root = store_root(&state);
    let flights = Arc::clone(&state.dashboard.gateway_oauth_flights);
    let result = tokio::task::spawn_blocking(move || -> Result<Value, StoreError> {
        let registry = read_registry(&root)?;
        require_entry(&registry, &connection_id)?;
        let tokens = read_tokens(&root, &connection_id)?;
        let pending = {
            let mut flights = flights
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            gc_flights(&mut flights);
            flights
                .values()
                .any(|flight| flight.connection_id == connection_id)
        };
        let token_map = tokens.as_ref().and_then(Value::as_object);
        Ok(json!({
            "ok": true,
            "signedIn": token_map.is_some(),
            "provider": token_map.and_then(|map| map.get("provider")).and_then(Value::as_str).unwrap_or(""),
            "userId": token_map.and_then(|map| map.get("userId")).and_then(Value::as_str).unwrap_or(""),
            "expiresAt": token_map.and_then(|map| map.get("expiresAt")).cloned().unwrap_or(json!(0)),
            "pending": pending,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => store_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read gateway sign-in status",
        ),
    }
}

/// `DELETE /api/gateway-connections/{connection_id}/oauth`.
pub(super) async fn oauth_sign_out(
    State(state): State<GatewayState>,
    AxumPath(connection_id): AxumPath<String>,
) -> Response {
    let root = store_root(&state);
    let flights = Arc::clone(&state.dashboard.gateway_oauth_flights);
    let result = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
        let registry = read_registry(&root)?;
        require_entry(&registry, &connection_id)?;
        {
            let mut flights = flights
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            flights.retain(|_, flight| flight.connection_id != connection_id);
        }
        write_tokens(&root, &connection_id, None, None)
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true})).into_response(),
        Ok(Err(error)) => store_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to sign out gateway connection",
        ),
    }
}

fn html_page(title: &str, body: &str, status: StatusCode) -> Response {
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>{title}</title><body style=\"font:15px system-ui;margin:3rem;text-align:center\"><h2>{title}</h2><p>{body}</p>"
    );
    let mut response = (status, html).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `GET /webapp/gateway-connections/oauth/callback`.
pub(super) async fn oauth_callback(
    State(state): State<GatewayState>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    let params: HashMap<String, String> = query
        .as_deref()
        .map(|query| {
            query
                .split('&')
                .map(|pair| {
                    let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                    (percent_decode(key), percent_decode(value))
                })
                .collect()
        })
        .unwrap_or_default();
    let code = params.get("code").cloned().unwrap_or_default();
    let state_token = params.get("state").cloned().unwrap_or_default();
    let error = params.get("error").cloned().unwrap_or_default();
    let error_description = params.get("error_description").cloned().unwrap_or_default();
    let root = store_root(&state);
    let flights = Arc::clone(&state.dashboard.gateway_oauth_flights);
    let result = tokio::task::spawn_blocking(move || {
        complete_sign_in(
            &root,
            &flights,
            &code,
            &state_token,
            &error,
            &error_description,
            "",
        )
    })
    .await;
    match result {
        Ok(Ok(_)) => html_page(
            "&#10003; Signed in",
            "You can close this tab and return to Hermes.",
            StatusCode::OK,
        ),
        Ok(Err(
            StoreError::BadRequest(message)
            | StoreError::NotFound(message)
            | StoreError::Busy(message),
        )) => html_page(
            "Sign-in failed",
            &html_escape(&message),
            StatusCode::BAD_REQUEST,
        ),
        Err(_) => html_page(
            "Sign-in failed",
            "Could not complete sign-in.",
            StatusCode::BAD_REQUEST,
        ),
    }
}

fn require_ssh_entry(root: &Path, connection_id: &str) -> Result<Value, StoreError> {
    let registry = read_registry(root)?;
    let entry = require_entry(&registry, connection_id)?;
    if entry.get("kind").and_then(Value::as_str) != Some("ssh") {
        return Err(StoreError::BadRequest(format!(
            "\"{}\" is not an SSH connection.",
            entry
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or(connection_id)
        )));
    }
    Ok(entry)
}

/// `GET /api/gateway-connections/{connection_id}/ssh`.
pub(super) async fn ssh_status(
    State(state): State<GatewayState>,
    AxumPath(connection_id): AxumPath<String>,
) -> Response {
    let root = store_root(&state);
    let result =
        tokio::task::spawn_blocking(move || require_ssh_entry(&root, &connection_id)).await;
    match result {
        Ok(Ok(_)) => Json(json!({"ok": true, "connected": false})).into_response(),
        Ok(Err(error)) => store_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read SSH connection status",
        ),
    }
}

/// `POST /api/gateway-connections/{connection_id}/ssh`.
pub(super) async fn ssh_connect(
    State(state): State<GatewayState>,
    AxumPath(connection_id): AxumPath<String>,
) -> Response {
    let root = store_root(&state);
    let result =
        tokio::task::spawn_blocking(move || require_ssh_entry(&root, &connection_id)).await;
    match result {
        Ok(Ok(_)) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"detail": {
                "message": "SSH tunnels are not available in this build.",
                "kind": "not_supported",
            }})),
        )
            .into_response(),
        Ok(Err(error)) => store_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to start SSH connection",
        ),
    }
}

/// `DELETE /api/gateway-connections/{connection_id}/ssh`.
pub(super) async fn ssh_disconnect(
    State(state): State<GatewayState>,
    AxumPath(connection_id): AxumPath<String>,
) -> Response {
    let root = store_root(&state);
    let result =
        tokio::task::spawn_blocking(move || require_ssh_entry(&root, &connection_id)).await;
    match result {
        Ok(Ok(_)) => Json(json!({"ok": true, "disconnected": false})).into_response(),
        Ok(Err(error)) => store_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to disconnect SSH connection",
        ),
    }
}

#[cfg(test)]
impl super::DashboardState {
    #[allow(dead_code)]
    pub(in crate::api_server::dashboard) fn clear_gateway_oauth_flights(&self) {
        self.gateway_oauth_flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{delete, get, post};
    axum::Router::new()
        .route(
            "/api/gateway-connections",
            get(list_connections).post(save_connection),
        )
        .route(
            "/api/gateway-connections/launch-mode",
            post(set_launch_mode),
        )
        .route("/api/gateway-connections/last-used", post(set_last_used))
        .route(
            "/api/gateway-connections/{connection_id}",
            delete(remove_connection),
        )
        .route(
            "/api/gateway-connections/{connection_id}/primary",
            post(set_primary),
        )
        .route(
            "/api/gateway-connections/{connection_id}/test",
            post(test_connection),
        )
        .route(
            "/api/gateway-connections/{connection_id}/oauth",
            get(oauth_status).delete(oauth_sign_out),
        )
        .route(
            "/api/gateway-connections/{connection_id}/oauth/start",
            post(oauth_start),
        )
        .route(
            "/api/gateway-connections/{connection_id}/oauth/complete",
            post(oauth_complete),
        )
        .route(CALLBACK_PATH, get(oauth_callback))
        .route(
            "/api/gateway-connections/{connection_id}/ssh",
            get(ssh_status).post(ssh_connect).delete(ssh_disconnect),
        )
}
