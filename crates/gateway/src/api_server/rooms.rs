//! RoomLink room-member grant routes (`/v1/room-members/*`).
//!
//! Mirrors the bounded grant authority surface of the pinned API server: API-key invitations
//! mint an HMAC-signed scoped bearer grant and reserve the peer room in shared-state.db; a
//! grant authenticates capabilities/refresh/revoke/run-close, fails closed on revocation,
//! superseded authority, expiry and wrong target profile, and keeps the signing secret
//! installation-owned in `.room-link-grant-secret`.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use hermes_sqlite::{
    FindOrClose, RoomGrantScope, SqliteRunStore, hosted_room_authority_permits,
    peer_room_grant_is_current, reserve_peer_room, revoke_room_grant_scope, room_grant_is_revoked,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::{GatewayState, auth_error, authorized};
use crate::hosted_room::{link_modes_json, validate_room_link_url};

const PROTOCOL_VERSION: i64 = 2;
const MAX_TOKEN_BYTES: usize = 16 * 1024;
const MAX_DISPATCH_GRANT_TTL_SECONDS: f64 = 24.0 * 60.0 * 60.0;
const MAX_STATUS_GRANT_TTL_SECONDS: f64 = 30.0 * 24.0 * 60.0 * 60.0;
const GRANT_PERMISSIONS: [&str; 4] = ["approve", "dispatch", "status", "stop"];
const ROOM_IDENTITY_FIELDS: [&str; 5] = [
    "room_id",
    "home_install_id",
    "authority_gateway_id",
    "authority_epoch",
    "member_id",
];
const EXPOSED_IDENTITY_FIELDS: [&str; 5] = [
    "room_id",
    "home_install_id",
    "authority_gateway_id",
    "authority_epoch",
    "member_id",
];

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn redact(message: &str) -> String {
    hermes_tools::redact::redact_sensitive_text(message, true)
}

fn json_error(status: StatusCode, message: &str, err_type: &str, code: Option<&str>) -> Response {
    (
        status,
        Json(json!({"error": {
            "message": redact(message),
            "type": err_type,
            "param": null,
            "code": code,
        }})),
    )
        .into_response()
}

fn error_response(status: StatusCode, message: &str, code: Option<&str>) -> Response {
    json_error(status, message, "invalid_request_error", code)
}

fn parse_json_object(body: &Bytes) -> Result<Map<String, Value>, Response> {
    if body.is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(error_response(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
            None,
        )),
        Err(_) => Err(error_response(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
            None,
        )),
    }
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let fields = entries
                .into_iter()
                .map(|(key, value)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_default(),
                        canonical_json(value)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{fields}}}")
        }
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn b64url_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0] as u32;
        let b = chunk.get(1).copied().unwrap_or(0) as u32;
        let c = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (a << 16) | (b << 8) | c;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

fn b64url_decode(value: &str) -> Option<Vec<u8>> {
    fn val(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'-' | b'+' => Some(62),
            b'_' | b'/' => Some(63),
            _ => None,
        }
    }
    let trimmed = value.trim_end_matches('=');
    if trimmed.len() % 4 == 1 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i < bytes.len() {
        let a = val(bytes[i])? as u32;
        let b = if i + 1 < bytes.len() {
            val(bytes[i + 1])? as u32
        } else {
            0
        };
        let c = if i + 2 < bytes.len() {
            val(bytes[i + 2])? as u32
        } else {
            0
        };
        let d = if i + 3 < bytes.len() {
            val(bytes[i + 3])? as u32
        } else {
            0
        };
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push((triple >> 16) as u8);
        if i + 2 < bytes.len() {
            out.push((triple >> 8) as u8);
        }
        if i + 3 < bytes.len() {
            out.push(triple as u8);
        }
        i += 4;
    }
    Some(out)
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        block[..32].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    let mut outer = Sha256::new();
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for index in 0..64 {
        ipad[index] ^= block[index];
        opad[index] ^= block[index];
    }
    inner.update(ipad);
    inner.update(message);
    let inner_digest = inner.finalize();
    outer.update(opad);
    outer.update(inner_digest);
    let digest = outer.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len() && bool::from(left.ct_eq(right))
}

fn launch_home(profile_root: &Path) -> PathBuf {
    let root = profile_root
        .canonicalize()
        .unwrap_or_else(|_| profile_root.to_path_buf());
    if root
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("profiles")
        && let Some(home) = root.parent().and_then(Path::parent)
    {
        return home.to_path_buf();
    }
    root
}

fn private_file_options(options: &mut fs::OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = options;
}

fn grant_secret(profile_root: &Path) -> Result<Vec<u8>, String> {
    let home = launch_home(profile_root);
    fs::create_dir_all(&home).map_err(|error| error.to_string())?;
    let path = home.join(".room-link-grant-secret");
    let read = |path: &Path| -> Result<Vec<u8>, String> {
        let bytes = fs::read(path).map_err(|error| error.to_string())?;
        if bytes.len() != 32 {
            return Err("gateway RoomLink secret is invalid".to_owned());
        }
        Ok(bytes)
    };
    let material = match read(&path) {
        Ok(bytes) => bytes,
        Err(error) if !path.exists() => {
            let mut material = vec![0u8; 32];
            SystemRandom::new()
                .fill(&mut material)
                .map_err(|_| "failed to generate room grant secret".to_owned())?;
            let temporary = home.join(format!(
                ".room-link-grant-secret.{}.{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            private_file_options(&mut options);
            match options.open(&temporary) {
                Ok(mut file) => {
                    let _ = file.write_all(&material);
                    let _ = file.sync_all();
                    match fs::hard_link(&temporary, &path) {
                        Ok(()) => {}
                        Err(_) if path.exists() => {
                            material = read(&path)?;
                        }
                        Err(_) => {
                            // Filesystem without hard links: publish with create_new fallback.
                            let mut fallback = fs::OpenOptions::new();
                            fallback.write(true).create_new(true);
                            private_file_options(&mut fallback);
                            match fallback.open(&path) {
                                Ok(mut file) => {
                                    let _ = file.write_all(&material);
                                    let _ = file.sync_all();
                                }
                                Err(_) => material = read(&path)?,
                            }
                        }
                    }
                    let _ = fs::remove_file(&temporary);
                    material
                }
                Err(_) => {
                    let _ = error;
                    read(&path)?
                }
            }
        }
        Err(error) if error == "gateway RoomLink secret is invalid" => return Err(error),
        Err(error) => return Err(error),
    };
    let derived = hmac_sha256(&material, b"hermes-hosted-room-installation-grant-v1");
    Ok(derived.to_vec())
}

fn local_install_id(profile_root: &Path) -> Result<String, String> {
    let home = launch_home(profile_root);
    fs::create_dir_all(&home).map_err(|error| error.to_string())?;
    let path = home.join("install_id");
    let read = |path: &Path| -> Option<String> {
        let text = fs::read_to_string(path).ok()?;
        let value = text.trim().to_ascii_lowercase();
        (value.len() == 32 && value.chars().all(|ch| ch.is_ascii_hexdigit())).then_some(value)
    };
    if let Some(existing) = read(&path) {
        return Ok(existing);
    }
    let value = uuid::Uuid::new_v4().simple().to_string();
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    private_file_options(&mut options);
    match options.open(&path) {
        Ok(mut file) => {
            let _ = file.write_all(format!("{value}\n").as_bytes());
            let _ = file.sync_all();
            Ok(value)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            read(&path).ok_or_else(|| "stable gateway install identity is unavailable".to_owned())
        }
        Err(error) => Err(error.to_string()),
    }
}

fn local_authority_gateway_id(profile_root: &Path) -> Result<String, String> {
    Ok(format!("install:{}", local_install_id(profile_root)?))
}

fn served_profile(state: &GatewayState) -> String {
    state
        .profile_name
        .clone()
        .unwrap_or_else(|| "default".to_owned())
}

fn validate_identifier(value: &str, label: &str) -> Result<String, String> {
    let value = value.trim();
    let mut chars = value.chars();
    let valid_start = chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric());
    let valid_rest = chars
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '@' | '/' | '-'));
    if !valid_start || !valid_rest || value.len() > 256 {
        return Err(format!("{label} is invalid"));
    }
    Ok(value.to_owned())
}

fn config_document(profile_root: &Path) -> Value {
    let Ok(raw) = hermes_tools::profile_config::read_config(profile_root) else {
        return json!({});
    };
    hermes_config::document::merged_config(&raw)
        .or_else(|_| hermes_config::document::parse_document(&raw))
        .unwrap_or_else(|_| json!({}))
}

fn identifier_list(value: &Value) -> Vec<String> {
    value
        .get("platform_toolsets")
        .and_then(|toolsets| toolsets.get("api_server"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_else(|| {
            vec![
                "bot_room".to_owned(),
                "cronjob".to_owned(),
                "file".to_owned(),
                "memory".to_owned(),
                "skills".to_owned(),
                "terminal".to_owned(),
                "todo".to_owned(),
                "web".to_owned(),
            ]
        })
}

fn execution_policy(state: &GatewayState, target_profile: &str) -> Result<Value, String> {
    let target_profile = validate_identifier(target_profile, "target_profile")?;
    let document = config_document(&state.profile_root);
    let mut toolsets: Vec<String> = identifier_list(&document)
        .into_iter()
        .filter_map(|name| validate_identifier(&name, "enabled_toolset").ok())
        .filter(|name| hermes_config::toolsets::toolset_allowed_for_platform(name, "api_server"))
        .collect();
    toolsets.push("bot_room".to_owned());
    toolsets.sort();
    toolsets.dedup();
    if toolsets.is_empty() || toolsets.len() > 128 {
        return Err("enabled_toolsets are invalid".to_owned());
    }
    let configured_mode = document
        .get("approvals")
        .and_then(|approvals| approvals.get("mode"))
        .and_then(Value::as_str)
        .map(|mode| mode.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "smart".to_owned());
    let approval_mode = if hermes_tools::write_file::process_yolo() {
        "off".to_owned()
    } else if matches!(configured_mode.as_str(), "manual" | "smart" | "off") {
        configured_mode
    } else {
        "manual".to_owned()
    };
    let max_iterations = document
        .get("agent")
        .and_then(|agent| agent.get("max_turns"))
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or(90);
    let unsigned = json!({
        "version": 1,
        "target_profile": target_profile,
        "enabled_toolsets": toolsets,
        "approval_mode": approval_mode,
        "max_iterations": max_iterations,
    });
    let digest = sha256_hex(canonical_json(&unsigned).as_bytes());
    let mut policy = unsigned.as_object().cloned().unwrap_or_default();
    policy.insert("policy_digest".to_owned(), json!(digest));
    Ok(Value::Object(policy))
}

fn endpoint_mapping(state: &GatewayState, target_profile: &str) -> Value {
    let env_override = std::env::var("HERMES_ROOM_LINK_URL").ok();
    let own = config_document(&state.profile_root)
        .get("gateway")
        .and_then(|gateway| gateway.get("room_link_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    let mut configured = if let Some(override_url) = env_override {
        Some(override_url)
    } else if let Some(own) = own {
        Some(own)
    } else if target_profile != "default" {
        let root = launch_home(&state.profile_root);
        let root_doc = config_document(&root);
        let root_url = root_doc
            .get("gateway")
            .and_then(|gateway| gateway.get("room_link_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned);
        root_url.map(|url| format!("{}/p/{target_profile}", url.trim_end_matches('/')))
    } else {
        None
    };
    let Some(raw) = configured.take() else {
        return json!({"available": false, "reason": "not_configured"});
    };
    match validate_room_link_url(&raw) {
        Some((url, transport_security)) => json!({
            "available": true,
            "url": url,
            "transport_security": transport_security,
        }),
        None => json!({"available": false, "reason": "invalid_configuration"}),
    }
}

fn local_room_catalog(
    state: &GatewayState,
    target_profile: &str,
    installation_id: &str,
) -> Result<(Value, Value), String> {
    let policy = execution_policy(state, target_profile)?;
    if policy.get("approval_mode").and_then(Value::as_str) == Some("off") {
        return Err("remote room execution requires manual or smart approvals".to_owned());
    }
    let installation_id = validate_identifier(installation_id, "installation_id")?;
    let persistent_process = std::env::var("HERMES_DESKTOP").as_deref() != Ok("1");
    let mut catalog = Map::new();
    catalog.insert("installation_id".to_owned(), json!(installation_id));
    catalog.insert("protocol_versions".to_owned(), json!([PROTOCOL_VERSION]));
    catalog.insert("link_modes".to_owned(), link_modes_json());
    catalog.insert("persistent_process".to_owned(), json!(persistent_process));
    catalog.insert("text".to_owned(), json!(true));
    catalog.insert("attachments".to_owned(), json!(false));
    catalog.insert("execution_policy".to_owned(), policy.clone());
    catalog.insert(
        "endpoint".to_owned(),
        endpoint_mapping(state, target_profile),
    );
    let mut unsigned = catalog.clone();
    let digest = sha256_hex(canonical_json(&Value::Object(unsigned.clone())).as_bytes());
    let _ = &mut unsigned;
    catalog.insert("catalog_digest".to_owned(), json!(digest));
    Ok((policy, Value::Object(catalog)))
}

#[allow(clippy::too_many_arguments)]
fn issue_room_grant(
    secret: &[u8],
    grant_id: &str,
    identity: &RoomIdentity,
    target_install_id: &str,
    target_profile: &str,
    execution_policy_digest: &str,
    permissions: &[String],
    issued_at: f64,
    ttl_seconds: f64,
    status_expires_at: Option<f64>,
) -> Result<(String, Value), String> {
    if secret.len() < 32 {
        return Err("room grant secret must be at least 32 bytes".to_owned());
    }
    let bounded_status_expiry = status_expires_at.unwrap_or(issued_at + ttl_seconds);
    if !issued_at.is_finite()
        || ttl_seconds <= 0.0
        || ttl_seconds > MAX_DISPATCH_GRANT_TTL_SECONDS
        || !bounded_status_expiry.is_finite()
        || bounded_status_expiry < issued_at + ttl_seconds
        || bounded_status_expiry > issued_at + MAX_STATUS_GRANT_TTL_SECONDS
    {
        return Err("room grant lifetime is invalid".to_owned());
    }
    let mut allowed: Vec<String> = permissions.to_vec();
    allowed.sort();
    allowed.dedup();
    if allowed.is_empty()
        || allowed
            .iter()
            .any(|permission| !GRANT_PERMISSIONS.contains(&permission.as_str()))
    {
        return Err("room grant permissions are invalid".to_owned());
    }
    if execution_policy_digest.len() != 64
        || !execution_policy_digest
            .chars()
            .all(|ch| ch.is_ascii_hexdigit())
    {
        return Err("execution_policy_digest must be a sha256 digest".to_owned());
    }
    let payload = json!({
        "version": PROTOCOL_VERSION,
        "grant_id": validate_identifier(grant_id, "grant_id")?,
        "room_id": identity.room_id,
        "home_install_id": identity.home_install_id,
        "authority_gateway_id": identity.authority_gateway_id,
        "authority_epoch": identity.authority_epoch,
        "member_id": identity.member_id,
        "target_install_id": target_install_id,
        "target_profile": target_profile,
        "execution_policy_digest": execution_policy_digest,
        "permissions": allowed,
        "issued_at": issued_at,
        "expires_at": issued_at + ttl_seconds,
        "status_expires_at": bounded_status_expiry,
    });
    let encoded_bytes = canonical_json(&payload).into_bytes();
    let signature = hmac_sha256(secret, &encoded_bytes);
    let token = format!(
        "{}.{}",
        b64url_encode(&encoded_bytes),
        b64url_encode(&signature)
    );
    if token.len() > MAX_TOKEN_BYTES {
        return Err("room grant is too large".to_owned());
    }
    Ok((token, payload))
}

#[derive(Clone, Debug)]
struct RoomIdentity {
    room_id: String,
    home_install_id: String,
    authority_gateway_id: String,
    authority_epoch: i64,
    member_id: String,
}

#[derive(Clone, Debug)]
struct GrantClaims {
    payload: Map<String, Value>,
    issued_at: f64,
    status_expires_at: f64,
    permissions: Vec<String>,
}

impl GrantClaims {
    fn identity(&self) -> Result<RoomIdentity, String> {
        Ok(RoomIdentity {
            room_id: self.text("room_id")?,
            home_install_id: self.text("home_install_id")?,
            authority_gateway_id: self.text("authority_gateway_id")?,
            authority_epoch: self
                .payload
                .get("authority_epoch")
                .and_then(Value::as_i64)
                .ok_or("authority_epoch is invalid")?,
            member_id: self.text("member_id")?,
        })
    }

    fn text(&self, key: &str) -> Result<String, String> {
        self.payload
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("{key} is invalid"))
    }

    fn scope(&self) -> Result<RoomGrantScope, String> {
        Ok(RoomGrantScope {
            room_id: self.text("room_id")?,
            home_install_id: self.text("home_install_id")?,
            authority_gateway_id: self.text("authority_gateway_id")?,
            authority_epoch: self
                .payload
                .get("authority_epoch")
                .and_then(Value::as_i64)
                .ok_or("authority_epoch is invalid")?,
            member_id: self.text("member_id")?,
            target_install_id: self.text("target_install_id")?,
            target_profile: self.text("target_profile")?,
            issued_at: self.issued_at,
        })
    }

    fn hard_expiry(&self) -> f64 {
        self.status_expires_at
    }
}

fn decode_room_grant(
    secret: &[u8],
    token: &str,
    permission: &str,
    at: f64,
) -> Result<GrantClaims, String> {
    if token.is_empty() || token.len() > MAX_TOKEN_BYTES {
        return Err("room grant is invalid".to_owned());
    }
    let (encoded, supplied_signature) = token
        .split_once('.')
        .ok_or_else(|| "room grant is invalid".to_owned())?;
    let encoded_bytes =
        b64url_decode(encoded).ok_or_else(|| "room grant encoding is invalid".to_owned())?;
    let supplied_signature = b64url_decode(supplied_signature)
        .ok_or_else(|| "room grant encoding is invalid".to_owned())?;
    let expected_signature = hmac_sha256(secret, &encoded_bytes);
    if !constant_time_eq(&expected_signature, &supplied_signature) {
        return Err("room grant signature is invalid".to_owned());
    }
    let payload: Value = serde_json::from_slice(&encoded_bytes)
        .map_err(|_| "room grant payload is invalid".to_owned())?;
    let Some(object) = payload.as_object().cloned() else {
        return Err("room grant fields are invalid".to_owned());
    };
    let required: std::collections::HashSet<&str> = [
        "version",
        "grant_id",
        "room_id",
        "home_install_id",
        "authority_gateway_id",
        "authority_epoch",
        "member_id",
        "target_install_id",
        "target_profile",
        "execution_policy_digest",
        "permissions",
        "issued_at",
        "expires_at",
    ]
    .into_iter()
    .collect();
    let keys: std::collections::HashSet<&str> = object.keys().map(String::as_str).collect();
    let unknown = keys
        .iter()
        .any(|key| !required.contains(*key) && *key != "status_expires_at");
    if !required.is_subset(&keys) || unknown {
        return Err("room grant fields are invalid".to_owned());
    }
    let issued_at = object
        .get("issued_at")
        .and_then(Value::as_f64)
        .ok_or_else(|| "room grant lifetime is invalid".to_owned())?;
    let expires_at = object
        .get("expires_at")
        .and_then(Value::as_f64)
        .ok_or_else(|| "room grant lifetime is invalid".to_owned())?;
    let status_expires_at = object
        .get("status_expires_at")
        .and_then(Value::as_f64)
        .unwrap_or(expires_at);
    if !(issued_at.is_finite()
        && expires_at.is_finite()
        && status_expires_at.is_finite()
        && issued_at < expires_at
        && expires_at <= status_expires_at)
    {
        return Err("room grant lifetime is invalid".to_owned());
    }
    let operation_expiry = if matches!(permission, "approve" | "status" | "stop") {
        status_expires_at
    } else {
        expires_at
    };
    if at < issued_at - 30.0 || at >= operation_expiry {
        return Err("room grant is expired or not active".to_owned());
    }
    let permissions: Vec<String> = object
        .get("permissions")
        .and_then(Value::as_array)
        .ok_or_else(|| "room grant does not allow this operation".to_owned())?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if !permissions.iter().any(|item| item == permission) {
        return Err("room grant does not allow this operation".to_owned());
    }
    for key in [
        "grant_id",
        "room_id",
        "home_install_id",
        "authority_gateway_id",
        "member_id",
        "target_install_id",
        "target_profile",
    ] {
        let value = object
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{key} is invalid"))?;
        validate_identifier(value, key)?;
    }
    let epoch = object
        .get("authority_epoch")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 1)
        .ok_or_else(|| "authority_epoch must be a positive integer".to_owned())?;
    let _ = epoch;
    let digest = object
        .get("execution_policy_digest")
        .and_then(Value::as_str)
        .filter(|digest| digest.len() == 64 && digest.chars().all(|ch| ch.is_ascii_hexdigit()))
        .ok_or_else(|| "execution_policy_digest must be a sha256 digest".to_owned())?;
    let _ = digest;
    Ok(GrantClaims {
        payload: object,
        issued_at,
        status_expires_at,
        permissions,
    })
}

fn room_grant_token(headers: &HeaderMap) -> String {
    let Some(value) = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
    else {
        return String::new();
    };
    let (scheme, token) = value.trim().split_once(' ').unwrap_or((value, ""));
    if scheme.eq_ignore_ascii_case("hermesroom") {
        token.trim().to_owned()
    } else {
        String::new()
    }
}

fn grant_error_response(error: GrantError) -> Response {
    match error {
        GrantError::Reauth(_) => json_error(
            StatusCode::FORBIDDEN,
            "Room authorization needs to be renewed.",
            "gateway_auth_error",
            Some("room_reauthorization_required"),
        ),
        GrantError::Invalid(_) => json_error(
            StatusCode::UNAUTHORIZED,
            "Room authorization is invalid or expired.",
            "gateway_auth_error",
            Some("invalid_room_grant"),
        ),
        GrantError::Store(_) => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Room grant store is unavailable.",
            "server_error",
            Some("room_grant_store_unavailable"),
        ),
    }
}

#[allow(dead_code)]
#[derive(Debug)]
enum GrantError {
    Reauth(String),
    Invalid(String),
    Store(String),
}

fn local_target(
    state: &GatewayState,
    claims: &GrantClaims,
) -> Result<(String, String), GrantError> {
    let profile = served_profile(state);
    let installation_id =
        local_authority_gateway_id(&state.profile_root).map_err(GrantError::Store)?;
    let target_profile = claims.text("target_profile").map_err(GrantError::Invalid)?;
    let target_install_id = claims
        .text("target_install_id")
        .map_err(GrantError::Invalid)?;
    if target_profile != profile || target_install_id != installation_id {
        return Err(GrantError::Invalid(
            "room grant target does not match this profile".to_owned(),
        ));
    }
    Ok((profile, installation_id))
}

fn verify_claims(
    state: &GatewayState,
    headers: &HeaderMap,
    permission: &str,
) -> Result<GrantClaims, GrantError> {
    let token = room_grant_token(headers);
    if token.is_empty() {
        return Err(GrantError::Invalid("room grant is missing".to_owned()));
    }
    let secret = grant_secret(&state.profile_root).map_err(GrantError::Store)?;
    let claims =
        decode_room_grant(&secret, &token, permission, now()).map_err(GrantError::Invalid)?;
    let scope = claims.scope().map_err(GrantError::Invalid)?;
    let at = now();
    if room_grant_is_revoked(&state.profile_root, &scope, at).map_err(GrantError::Store)? {
        return Err(GrantError::Reauth("room grant is revoked".to_owned()));
    }
    if !peer_room_grant_is_current(&state.profile_root, &scope, at).map_err(GrantError::Store)? {
        return Err(GrantError::Reauth(
            "room grant is no longer current".to_owned(),
        ));
    }
    let room_id = claims.text("room_id").map_err(GrantError::Invalid)?;
    let authority_gateway_id = claims
        .text("authority_gateway_id")
        .map_err(GrantError::Invalid)?;
    let authority_epoch = claims
        .payload
        .get("authority_epoch")
        .and_then(Value::as_i64)
        .ok_or_else(|| GrantError::Invalid("authority_epoch is invalid".to_owned()))?;
    if !hosted_room_authority_permits(
        &state.profile_root,
        &room_id,
        &authority_gateway_id,
        authority_epoch,
    )
    .map_err(GrantError::Store)?
    {
        return Err(GrantError::Reauth("room authority changed".to_owned()));
    }
    Ok(claims)
}

fn identity_from_body(body: &Map<String, Value>) -> Result<RoomIdentity, String> {
    let text = |key: &str| -> Result<String, String> {
        let value = body.get(key).ok_or_else(|| format!("{key} is missing"))?;
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Bool(true) => "True".to_owned(),
            Value::Bool(false) => "False".to_owned(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        validate_identifier(&text, key)
    };
    let authority_epoch = match body.get("authority_epoch") {
        Some(Value::Number(number)) => number
            .as_i64()
            .filter(|value| *value >= 1)
            .ok_or_else(|| "authority_epoch must be a positive integer".to_owned())?,
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|value| *value >= 1)
            .ok_or_else(|| "authority_epoch must be a positive integer".to_owned())?,
        Some(Value::Bool(true)) => 1,
        Some(Value::Bool(false)) => {
            return Err("authority_epoch must be a positive integer".to_owned());
        }
        _ => return Err("authority_epoch must be a positive integer".to_owned()),
    };
    Ok(RoomIdentity {
        room_id: text("room_id")?,
        home_install_id: text("home_install_id")?,
        authority_gateway_id: text("authority_gateway_id")?,
        authority_epoch,
        member_id: text("member_id")?,
    })
}

fn float_field(value: Option<&Value>) -> Result<Option<f64>, String> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|number| number.is_finite())
    .ok_or_else(|| "numeric value is invalid".to_owned())?;
    Ok(Some(number))
}

/// `POST /v1/room-members/invitations`.
pub(super) async fn issue_invitation(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let required: std::collections::HashSet<&str> = ROOM_IDENTITY_FIELDS.into_iter().collect();
    let allowed: std::collections::HashSet<&str> = required
        .iter()
        .copied()
        .chain(["grant_id", "ttl_seconds", "status_ttl_seconds"])
        .collect();
    let keys: std::collections::HashSet<&str> = map.keys().map(String::as_str).collect();
    if !required.is_subset(&keys) || keys.iter().any(|key| !allowed.contains(*key)) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Invitation is missing required room authority fields.",
            Some("invalid_room_invitation"),
        );
    }
    let profile = served_profile(&state);
    let target_install_id = match local_authority_gateway_id(&state.profile_root) {
        Ok(id) => id,
        Err(error) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &error,
                Some("invalid_room_invitation"),
            );
        }
    };
    let result = (|| -> Result<Value, String> {
        let identity = identity_from_body(&map)?;
        if !hosted_room_authority_permits(
            &state.profile_root,
            &identity.room_id,
            &identity.authority_gateway_id,
            identity.authority_epoch,
        )? {
            return Err("room authority changed".to_owned());
        }
        let ttl = float_field(map.get("ttl_seconds"))?.unwrap_or(3600.0);
        if !(60.0..=MAX_DISPATCH_GRANT_TTL_SECONDS).contains(&ttl) {
            return Err("ttl_seconds must be between 60 and 86400".to_owned());
        }
        let status_ttl = float_field(map.get("status_ttl_seconds"))?.unwrap_or(ttl);
        if !(ttl..=MAX_STATUS_GRANT_TTL_SECONDS).contains(&status_ttl) {
            return Err(
                "status_ttl_seconds must be at least ttl_seconds and no more than 2592000"
                    .to_owned(),
            );
        }
        let grant_id = map
            .get("grant_id")
            .filter(|value| !value.is_null())
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("grant-{}", uuid::Uuid::new_v4().simple()));
        let (policy, catalog) = local_room_catalog(&state, &profile, &target_install_id)?;
        let policy_digest = policy
            .get("policy_digest")
            .and_then(Value::as_str)
            .ok_or("execution policy digest is missing")?;
        let secret = grant_secret(&state.profile_root)?;
        let permissions: Vec<String> = GRANT_PERMISSIONS
            .iter()
            .map(|permission| (*permission).to_owned())
            .collect();
        let at = now();
        let (token, payload) = issue_room_grant(
            &secret,
            &grant_id,
            &identity,
            &target_install_id,
            &profile,
            policy_digest,
            &permissions,
            at,
            ttl,
            Some(at + status_ttl),
        )?;
        let claims = decode_room_grant(&secret, &token, "status", at)?;
        let scope = claims.scope()?;
        reserve_peer_room(&state.profile_root, &scope, claims.hard_expiry(), at)?;
        Ok(json!({
            "grant": token,
            "target_profile": profile,
            "catalog": catalog,
            "expires_at": payload.get("expires_at"),
            "status_expires_at": payload.get("status_expires_at"),
        }))
    })();
    match result {
        Ok(invitation) => {
            let mut response = json!({"object": "hermes.room_member.invitation"});
            if let (Some(target), Some(invitation)) =
                (response.as_object_mut(), invitation.as_object())
            {
                for (key, value) in invitation {
                    target.insert(key.clone(), value.clone());
                }
            }
            (StatusCode::CREATED, Json(response)).into_response()
        }
        Err(error) => error_response(
            StatusCode::BAD_REQUEST,
            &error,
            Some("invalid_room_invitation"),
        ),
    }
}

/// `GET /v1/room-members/capabilities`.
pub(super) async fn capabilities(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    let result = (|| -> Result<Value, GrantError> {
        let claims = verify_claims(&state, &headers, "status")?;
        let (profile, installation_id) = local_target(&state, &claims)?;
        let (_, catalog) =
            local_room_catalog(&state, &profile, &installation_id).map_err(GrantError::Invalid)?;
        let mut response = Map::new();
        response.insert(
            "object".to_owned(),
            json!("hermes.room_member.capabilities"),
        );
        for field in EXPOSED_IDENTITY_FIELDS {
            if let Some(value) = claims.payload.get(field) {
                response.insert(field.to_owned(), value.clone());
            }
        }
        response.insert("target_profile".to_owned(), json!(profile));
        response.insert("catalog".to_owned(), catalog);
        Ok(Value::Object(response))
    })();
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(error) => grant_error_response(error),
    }
}

/// `POST /v1/room-members/grants/refresh`.
pub(super) async fn refresh(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    if map.keys().any(|key| key != "ttl_seconds") {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Grant refresh accepts only ttl_seconds.",
            Some("invalid_room_grant_refresh"),
        );
    }
    let result = (|| -> Result<Value, GrantError> {
        let claims = verify_claims(&state, &headers, "dispatch")?;
        let (profile, installation_id) = local_target(&state, &claims)?;
        let at = now();
        let hard_expiry = claims.hard_expiry();
        let remaining = hard_expiry - at;
        let requested = float_field(map.get("ttl_seconds"))
            .map_err(GrantError::Invalid)?
            .unwrap_or(MAX_DISPATCH_GRANT_TTL_SECONDS);
        if remaining <= 0.0 || requested <= 0.0 {
            return Err(GrantError::Invalid(
                "room grant renewal horizon expired".to_owned(),
            ));
        }
        let dispatch_ttl = requested.min(MAX_DISPATCH_GRANT_TTL_SECONDS).min(remaining);
        let policy = execution_policy(&state, &profile).map_err(GrantError::Invalid)?;
        let policy_digest = policy
            .get("policy_digest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let claimed_digest = claims
            .payload
            .get("execution_policy_digest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if policy_digest != claimed_digest {
            return Err(GrantError::Reauth(
                "room execution policy changed".to_owned(),
            ));
        }
        let identity = claims.identity().map_err(GrantError::Invalid)?;
        let secret = grant_secret(&state.profile_root).map_err(GrantError::Store)?;
        let (token, payload) = issue_room_grant(
            &secret,
            &format!("grant-refresh-{}", uuid::Uuid::new_v4().simple()),
            &identity,
            &installation_id,
            &profile,
            policy_digest,
            &claims.permissions,
            at,
            dispatch_ttl,
            Some(hard_expiry),
        )
        .map_err(GrantError::Invalid)?;
        Ok(json!({
            "object": "hermes.room_member.grant",
            "grant": token,
            "expires_at": payload.get("expires_at"),
            "status_expires_at": hard_expiry,
            "execution_policy": policy,
        }))
    })();
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(error) => grant_error_response(error),
    }
}

/// `POST /v1/room-members/grants/revoke`.
pub(super) async fn revoke(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    if !map.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Grant revoke accepts no fields.",
            Some("invalid_room_grant_revoke"),
        );
    }
    let result = (|| -> Result<Value, GrantError> {
        let token = room_grant_token(&headers);
        if token.is_empty() {
            return Err(GrantError::Invalid("room grant is missing".to_owned()));
        }
        let secret = grant_secret(&state.profile_root).map_err(GrantError::Store)?;
        let claims =
            decode_room_grant(&secret, &token, "status", now()).map_err(GrantError::Invalid)?;
        let _ = local_target(&state, &claims)?;
        let scope = claims.scope().map_err(GrantError::Invalid)?;
        revoke_room_grant_scope(&state.profile_root, &scope, claims.hard_expiry(), now())
            .map_err(GrantError::Store)?;
        Ok(json!({
            "object": "hermes.room_member.grant.revocation",
            "revoked": true,
        }))
    })();
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(error) => grant_error_response(error),
    }
}

fn room_run_scope(claims: &GrantClaims) -> Result<String, String> {
    let parts = [
        claims.text("room_id")?,
        claims.text("home_install_id")?,
        claims.text("authority_gateway_id")?,
        claims
            .payload
            .get("authority_epoch")
            .and_then(Value::as_i64)
            .map(|epoch| epoch.to_string())
            .ok_or("authority_epoch is invalid")?,
        claims.text("member_id")?,
        claims.text("target_install_id")?,
        claims.text("target_profile")?,
    ];
    Ok(sha256_hex(parts.join("\0").as_bytes()))
}

/// `POST /v1/room-members/runs/close`.
pub(super) async fn run_close(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let claims = match verify_claims(&state, &headers, "stop") {
        Ok(claims) => claims,
        Err(error) => return grant_error_response(error),
    };
    if let Err(error) = local_target(&state, &claims) {
        return grant_error_response(error);
    }
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let keys: std::collections::HashSet<&str> = map.keys().map(String::as_str).collect();
    let expected: std::collections::HashSet<&str> =
        ["task_id", "execution_generation"].into_iter().collect();
    let task_id = map
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|task_id| !task_id.is_empty());
    let generation = map
        .get("execution_generation")
        .and_then(Value::as_i64)
        .filter(|generation| {
            *generation >= 1
                && !map
                    .get("execution_generation")
                    .is_some_and(Value::is_boolean)
        });
    let (Some(task_id), Some(generation)) = (task_id, generation) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Run close takes task_id and execution_generation.",
            Some("invalid_room_run_close"),
        );
    };
    if keys != expected {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Run close takes task_id and execution_generation.",
            Some("invalid_room_run_close"),
        );
    }
    let scope = match room_run_scope(&claims) {
        Ok(scope) => scope,
        Err(error) => return grant_error_response(GrantError::Invalid(error)),
    };
    let root = state.profile_root.clone();
    let key = format!("room:{task_id}:{generation}");
    let result = tokio::task::spawn_blocking(move || -> Result<FindOrClose, String> {
        let store = SqliteRunStore::open(root, hermes_sqlite::RETENTION_SECONDS)
            .map_err(|error| error.to_string())?;
        store
            .find_or_close(&scope, &key, now())
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(Ok(FindOrClose::Closed)) => Json(json!({
            "object": "hermes.room_member.run_close",
            "closed": true,
        }))
        .into_response(),
        Ok(Ok(FindOrClose::Found(record))) => Json(json!({
            "object": "hermes.room_member.run_close",
            "closed": false,
            "run_id": record.run_id,
        }))
        .into_response(),
        Ok(Err(error)) => {
            eprintln!("[api_server] room run close store error: {error}");
            json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Run store is unavailable.",
                "server_error",
                Some("run_store_unavailable"),
            )
        }
        Err(error) => {
            eprintln!("[api_server] room run close worker error: {error}");
            json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Run store is unavailable.",
                "server_error",
                Some("run_store_unavailable"),
            )
        }
    }
}

/// Authenticate a `/v1/runs` control request: a room grant on the `Authorization: HermesRoom`
/// scheme uses its scoped run namespace, otherwise the gateway API key uses the listener scope.
pub(super) fn authorize_run(
    state: &GatewayState,
    headers: &HeaderMap,
    permission: Option<&str>,
) -> Result<String, Response> {
    let token = room_grant_token(headers);
    if token.is_empty() || permission.is_none() {
        if !authorized(headers, &state.api_key) {
            return Err(auth_error());
        }
        return Ok(state.idempotency_scope.to_string());
    }
    let permission = permission.unwrap_or("status");
    let claims = verify_claims(state, headers, permission).map_err(grant_error_response)?;
    if let Err(error) = local_target(state, &claims) {
        return Err(grant_error_response(error));
    }
    room_run_scope(&claims).map_err(|error| grant_error_response(GrantError::Invalid(error)))
}

/// `/v1/runs` control auth with the dashboard surface as an alternate principal. An API-key
/// or room-grant failure keeps its existing error shape; a valid dashboard token/cookie runs
/// through the dashboard host/auth/CSRF gate and shares the listener's run scope.
pub(super) fn authorize_run_request(
    state: &GatewayState,
    headers: &HeaderMap,
    permission: Option<&str>,
    method: &Method,
    uri: &Uri,
) -> Result<String, Response> {
    match authorize_run(state, headers, permission) {
        Ok(owner) => Ok(owner),
        Err(api_error) => {
            if !super::dashboard::is_dashboard_authenticated(state, headers) {
                return Err(api_error);
            }
            if let Err(response) =
                super::dashboard::gate_check(state, method, uri.path(), uri.query(), headers)
            {
                return Err(response);
            }
            Ok(state.idempotency_scope.to_string())
        }
    }
}

fn dispatch_error(status: StatusCode, code: &str, message: &str) -> Response {
    json_error(status, message, "invalid_request_error", Some(code))
}

fn dispatch_digest(value: &Value, field: &str) -> Result<String, String> {
    let text = value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{field} must be a sha256 digest"))?;
    if text.len() != 64 || !text.chars().all(|ch| matches!(ch, '0'..='9' | 'a'..='f')) {
        return Err(format!("{field} must be a sha256 digest"));
    }
    Ok(text.to_owned())
}

fn dispatch_positive_int(value: &Value, field: &str) -> Result<i64, String> {
    value
        .get(field)
        .and_then(Value::as_i64)
        .filter(|number| *number >= 1)
        .ok_or_else(|| format!("{field} must be a positive integer"))
}

fn dispatch_identifier(value: &Value, field: &str) -> Result<String, String> {
    let text = value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{field} must be a string"))?;
    validate_identifier(text, field)
}

/// Validate and normalize a RoomLink dispatch sent to `POST /v1/runs`, returning the body with
/// the hidden member session selected. Non-room bodies pass through untouched.
pub(super) async fn normalize_run_dispatch(
    state: &GatewayState,
    headers: &HeaderMap,
    body: Value,
) -> Result<Value, Response> {
    let token = room_grant_token(headers);
    if token.is_empty() {
        if body.as_object().is_some_and(|map| {
            map.contains_key("hosted_room_dispatch") || map.contains_key("_room_execution_policy")
        }) {
            return Err(dispatch_error(
                StatusCode::FORBIDDEN,
                "room_grant_required",
                "hosted_room_dispatch and _room_execution_policy require a room grant.",
            ));
        }
        return Ok(body);
    }
    let Some(map) = body.as_object() else {
        return Err(dispatch_error(
            StatusCode::BAD_REQUEST,
            "invalid_room_dispatch",
            "Room dispatch accepts only input and hosted_room_dispatch.",
        ));
    };
    if map
        .keys()
        .any(|key| key != "input" && key != "hosted_room_dispatch")
    {
        return Err(dispatch_error(
            StatusCode::BAD_REQUEST,
            "invalid_room_dispatch",
            "Room dispatch accepts only input and hosted_room_dispatch.",
        ));
    }
    let claims = verify_claims(state, headers, "dispatch").map_err(grant_error_response)?;
    let (profile, installation_id) = local_target(state, &claims).map_err(grant_error_response)?;
    let result = (|| -> Result<Value, String> {
        let dispatch = map
            .get("hosted_room_dispatch")
            .and_then(Value::as_object)
            .ok_or_else(|| "hosted_room_dispatch must be an object".to_owned())?;
        let required: std::collections::HashSet<&str> = [
            "protocol_version",
            "room_id",
            "home_install_id",
            "authority_gateway_id",
            "authority_epoch",
            "member_id",
            "target_install_id",
            "target_profile",
            "task_id",
            "execution_generation",
            "source_event_seq",
            "cancellation_scope_id",
            "prompt",
            "prompt_digest",
            "capability_digest",
            "execution_policy_digest",
            "trace_id",
        ]
        .into_iter()
        .collect();
        let keys: std::collections::HashSet<&str> = dispatch.keys().map(String::as_str).collect();
        if let Some(mode) = dispatch.get("link_mode").and_then(Value::as_str)
            && let Err(error) = crate::hosted_room::require_dispatch_link_mode(mode)
        {
            return Err(error);
        }
        if keys != required {
            let missing: Vec<&str> = required.difference(&keys).copied().collect();
            let unknown: Vec<&str> = keys.difference(&required).copied().collect();
            if !missing.is_empty() {
                return Err(format!("dispatch missing fields: {}", missing.join(", ")));
            }
            if !unknown.is_empty() {
                return Err(format!("dispatch unknown fields: {}", unknown.join(", ")));
            }
        }
        let dispatch_value = Value::Object(dispatch.clone());
        let protocol_version = dispatch_positive_int(&dispatch_value, "protocol_version")?;
        let authority_epoch = dispatch_positive_int(&dispatch_value, "authority_epoch")?;
        let execution_generation = dispatch_positive_int(&dispatch_value, "execution_generation")?;
        let _source_event_seq = dispatch_positive_int(&dispatch_value, "source_event_seq")?;
        let room_id = dispatch_identifier(&dispatch_value, "room_id")?;
        let home_install_id = dispatch_identifier(&dispatch_value, "home_install_id")?;
        let authority_gateway_id = dispatch_identifier(&dispatch_value, "authority_gateway_id")?;
        let member_id = dispatch_identifier(&dispatch_value, "member_id")?;
        let target_install_id = dispatch_identifier(&dispatch_value, "target_install_id")?;
        let target_profile = dispatch_identifier(&dispatch_value, "target_profile")?;
        let task_id = dispatch_identifier(&dispatch_value, "task_id")?;
        let _cancellation_scope_id = dispatch_identifier(&dispatch_value, "cancellation_scope_id")?;
        let _trace_id = dispatch_identifier(&dispatch_value, "trace_id")?;
        let prompt = dispatch
            .get("prompt")
            .and_then(Value::as_str)
            .ok_or_else(|| "prompt must be a non-empty string".to_owned())?;
        if prompt.trim().is_empty() {
            return Err("prompt must be a non-empty string".to_owned());
        }
        if prompt.len() > 256 * 1024 {
            return Err("prompt is too large".to_owned());
        }
        let prompt_digest = dispatch_digest(&dispatch_value, "prompt_digest")?;
        if sha256_hex(prompt.as_bytes()) != prompt_digest {
            return Err("prompt_digest does not match prompt".to_owned());
        }
        let capability_digest = dispatch_digest(&dispatch_value, "capability_digest")?;
        let execution_policy_digest = dispatch_digest(&dispatch_value, "execution_policy_digest")?;
        if claims.payload.get("version").and_then(Value::as_i64) != Some(protocol_version) {
            return Err("room grant protocol does not match dispatch".to_owned());
        }
        let claim_epoch = claims
            .payload
            .get("authority_epoch")
            .and_then(Value::as_i64);
        let claim_text = |key: &str| claims.payload.get(key).and_then(Value::as_str);
        let scope_mismatch = claim_text("room_id") != Some(room_id.as_str())
            || claim_text("home_install_id") != Some(home_install_id.as_str())
            || claim_text("authority_gateway_id") != Some(authority_gateway_id.as_str())
            || claim_text("member_id") != Some(member_id.as_str())
            || claim_text("target_install_id") != Some(target_install_id.as_str())
            || claim_text("target_profile") != Some(target_profile.as_str())
            || claim_text("execution_policy_digest") != Some(execution_policy_digest.as_str())
            || claim_epoch != Some(authority_epoch);
        if scope_mismatch {
            return Err("room grant scope does not match dispatch".to_owned());
        }
        if target_profile != profile || target_install_id != installation_id {
            return Err("room dispatch target does not match this profile".to_owned());
        }
        let (policy, catalog) = local_room_catalog(state, &profile, &installation_id)?;
        let policy_digest = policy
            .get("policy_digest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !constant_time_eq(policy_digest.as_bytes(), execution_policy_digest.as_bytes()) {
            return Err("room execution policy changed".to_owned());
        }
        let catalog_digest = catalog
            .get("catalog_digest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !constant_time_eq(catalog_digest.as_bytes(), capability_digest.as_bytes()) {
            return Err("room capability catalog changed".to_owned());
        }
        match map.get("input") {
            None | Some(Value::Null) => {}
            Some(Value::String(input)) if input == prompt => {}
            Some(_) => return Err("room dispatch input does not match its prompt".to_owned()),
        }
        let expected_key = format!("room:{task_id}:{execution_generation}");
        let supplied_key = headers
            .get("Idempotency-Key")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .unwrap_or("");
        if supplied_key != expected_key {
            return Err("room dispatch idempotency key is invalid".to_owned());
        }
        let seed = format!("{home_install_id}\0{room_id}\0{member_id}\0{target_profile}");
        let session_id = format!("room_{}", &sha256_hex(seed.as_bytes())[..32]);
        let title = format!("Group: {room_id}");
        let root = state.profile_root.clone();
        let existing = hermes_sqlite::get_session_api(&root, &session_id)
            .map_err(|error| error.to_string())?;
        if let Some(existing) = existing {
            if existing.title.as_deref() != Some(title.as_str()) {
                return Err("room member session conflicts with another session".to_owned());
            }
        } else {
            match hermes_sqlite::create_session_api(
                &root,
                hermes_sqlite::NewSession {
                    id: Some(session_id.clone()),
                    source: "bot_room".to_owned(),
                    title: Some(title),
                    system_prompt: None,
                    model: None,
                    model_config: None,
                    hidden: true,
                    parent_session_id: None,
                },
            ) {
                Ok(_) | Err(hermes_sqlite::SessionResourceError::Exists(_)) => {}
                Err(hermes_sqlite::SessionResourceError::Deleted(_)) => {
                    return Err("room member session was deleted".to_owned());
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(json!({
            "input": prompt,
            "session_id": session_id,
            "hosted_room_dispatch": dispatch_value,
            "_room_execution_policy": policy,
        }))
    })();
    match result {
        Ok(normalized) => Ok(normalized),
        Err(message) => {
            let lowered = message.to_ascii_lowercase();
            if lowered.contains("execution policy") {
                Err(dispatch_error(
                    StatusCode::FORBIDDEN,
                    "room_execution_policy_changed",
                    "Room execution policy changed; reauthorization is required.",
                ))
            } else if lowered.contains("capability catalog") {
                Err(dispatch_error(
                    StatusCode::FORBIDDEN,
                    "room_capability_catalog_changed",
                    "Room capability catalog changed; reauthorization is required.",
                ))
            } else {
                Err(dispatch_error(
                    StatusCode::FORBIDDEN,
                    "invalid_room_dispatch",
                    &message,
                ))
            }
        }
    }
}
