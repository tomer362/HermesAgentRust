//! Shared RoomLink transport, catalog and scoped-grant primitives.
//!
//! Mirrors the bounded grant authority of upstream `gateway/hosted_room_peer.py` and
//! `gateway/hosted_room_execution_policy.py` so the API server's `/v1/room-members/*` routes and
//! the TUI JSON-RPC `groups.peer.*` methods verify and mint the exact same tokens, catalogs and
//! reservations. The signing secret lives in the installation root and is never exposed through
//! config or capability responses.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub const PROTOCOL_VERSION: i64 = 2;
pub const MAX_TOKEN_BYTES: usize = 16 * 1024;
pub const MAX_DISPATCH_GRANT_TTL_SECONDS: f64 = 24.0 * 60.0 * 60.0;
pub const MAX_STATUS_GRANT_TTL_SECONDS: f64 = 30.0 * 24.0 * 60.0 * 60.0;
pub const MAX_DISPATCH_GRANT_TTL: f64 = MAX_DISPATCH_GRANT_TTL_SECONDS;
pub const MAX_STATUS_GRANT_TTL: f64 = MAX_STATUS_GRANT_TTL_SECONDS;
pub const GRANT_PERMISSIONS: [&str; 4] = ["approve", "dispatch", "status", "stop"];
pub const ROOM_IDENTITY_FIELDS: [&str; 5] = [
    "room_id",
    "home_install_id",
    "authority_gateway_id",
    "authority_epoch",
    "member_id",
];
pub const EXPOSED_IDENTITY_FIELDS: [&str; 5] = [
    "room_id",
    "home_install_id",
    "authority_gateway_id",
    "authority_epoch",
    "member_id",
];

/// Link modes the pinned gateway actually implements for hosted-room peer traffic.
pub const SUPPORTED_LINK_MODES: &[&str] = &["direct"];

/// Whether a transport mode may carry a hosted-room member dispatch.
pub fn link_mode_supported(mode: &str) -> bool {
    SUPPORTED_LINK_MODES
        .iter()
        .any(|supported| supported.eq_ignore_ascii_case(mode.trim()))
}

pub fn link_modes_json() -> Value {
    Value::Array(
        SUPPORTED_LINK_MODES
            .iter()
            .map(|mode| Value::String((*mode).to_owned()))
            .collect(),
    )
}

/// Refuse relay/overlay/pull/desktop transports explicitly; unexpected modes fail closed.
pub fn require_dispatch_link_mode(mode: &str) -> Result<(), String> {
    if link_mode_supported(mode) {
        Ok(())
    } else {
        Err(format!(
            "hosted room link mode {mode:?} is not supported; only direct links are accepted"
        ))
    }
}

/// Validate a RoomLink endpoint: HTTPS anywhere, plaintext HTTP only toward loopback. Relay
/// schemes and query/fragment/userinfo forms are refused.
pub fn validate_room_link_url(raw: &str) -> Option<(String, String)> {
    let raw = raw.trim().trim_end_matches('/').to_owned();
    let (scheme, rest) = raw.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if rest.contains('?') || rest.contains('#') {
        return None;
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (host, tail) = stripped.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some(port) if !port.is_empty() => Some(port),
            Some(_) => return None,
            None if tail.is_empty() => None,
            None => return None,
        };
        (host, port)
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host, (!port.is_empty()).then_some(port)),
            None => (authority, None),
        }
    };
    if let Some(port) = port
        && port.parse::<u16>().is_err()
    {
        return None;
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    match scheme.to_ascii_lowercase().as_str() {
        "https" => Some((raw, "tls".to_owned())),
        "http" => {
            let loopback = host == "localhost"
                || host.ends_with(".localhost")
                || host == "::1"
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback());
            loopback.then(|| (raw, "loopback".to_owned()))
        }
        _ => None,
    }
}

/// Validate a RoomLink endpoint with the upstream error wording used by registration.
pub fn validate_target_url(raw: &str) -> Result<(String, String), String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("target_url is invalid".to_owned());
    }
    if let Some(validated) = validate_room_link_url(raw) {
        return Ok(validated);
    }
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("http://") {
        let authority = raw
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or("")
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("");
        let host = authority
            .rsplit_once(':')
            .map(|(host, _)| host)
            .unwrap_or(authority)
            .trim_end_matches('.');
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host.ends_with(".localhost")
            || host == "::1"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        if !loopback && !authority.contains('@') {
            return Err("target_url must use https outside the local machine".to_owned());
        }
    }
    if raw.contains('?') || raw.contains('#') {
        return Err("target_url must not include query or fragment".to_owned());
    }
    Err("target_url is invalid".to_owned())
}

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn canonical_json(value: &Value) -> String {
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

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

pub fn b64url_encode(bytes: &[u8]) -> String {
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

pub fn b64url_decode(value: &str) -> Option<Vec<u8>> {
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

pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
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

pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0u8, |acc, (left, right)| acc | (left ^ right))
            == 0
}

pub fn validate_identifier(value: &str, label: &str) -> Result<String, String> {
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

pub fn launch_home(profile_root: &Path) -> PathBuf {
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

/// Served profile name for a profile root: a path under `profiles/<name>` names the profile,
/// otherwise the launch `HERMES_PROFILE` (or `default`).
pub fn profile_name_for_root(profile_root: &Path) -> String {
    let root = profile_root
        .canonicalize()
        .unwrap_or_else(|_| profile_root.to_path_buf());
    if root
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("profiles")
        && let Some(name) = root.file_name().and_then(|name| name.to_str())
        && !name.trim().is_empty()
    {
        return name.to_owned();
    }
    std::env::var("HERMES_PROFILE")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "default".to_owned())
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

const ROOM_GRANT_SECRET_FILE: &str = ".room-link-grant-secret";

pub fn grant_secret(profile_root: &Path) -> Result<Vec<u8>, String> {
    let home = launch_home(profile_root);
    fs::create_dir_all(&home).map_err(|error| error.to_string())?;
    let path = home.join(ROOM_GRANT_SECRET_FILE);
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

/// Whether this installation has, or can mint, its RoomLink signing secret without creating it.
pub fn grant_secret_available(profile_root: &Path) -> bool {
    let home = launch_home(profile_root);
    let path = home.join(ROOM_GRANT_SECRET_FILE);
    match fs::metadata(&path) {
        Ok(metadata) => metadata.len() == 32,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut candidate = Some(home.as_path());
            while let Some(directory) = candidate {
                if let Ok(metadata) = fs::metadata(directory) {
                    return metadata.is_dir() && !metadata.permissions().readonly();
                }
                candidate = directory.parent();
            }
            false
        }
        Err(_) => false,
    }
}

pub fn local_install_id(profile_root: &Path) -> Result<String, String> {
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

pub fn local_authority_gateway_id(profile_root: &Path) -> Result<String, String> {
    Ok(format!("install:{}", local_install_id(profile_root)?))
}

pub fn config_document(profile_root: &Path) -> Value {
    let Ok(raw) = hermes_config::profile_config::read_config(profile_root) else {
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

pub fn execution_policy(profile_root: &Path, target_profile: &str) -> Result<Value, String> {
    let target_profile = validate_identifier(target_profile, "target_profile")?;
    let document = config_document(profile_root);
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

pub fn endpoint_mapping(profile_root: &Path, target_profile: &str) -> Value {
    let env_override = std::env::var("HERMES_ROOM_LINK_URL").ok();
    let own = config_document(profile_root)
        .get("gateway")
        .and_then(|gateway| gateway.get("room_link_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    let configured = if let Some(override_url) = env_override {
        Some(override_url)
    } else if let Some(own) = own {
        Some(own)
    } else if target_profile != "default" {
        let root = launch_home(profile_root);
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
    let Some(raw) = configured else {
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

pub fn local_room_catalog(
    profile_root: &Path,
    target_profile: &str,
    installation_id: &str,
) -> Result<(Value, Value), String> {
    let policy = execution_policy(profile_root, target_profile)?;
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
        endpoint_mapping(profile_root, target_profile),
    );
    let digest = sha256_hex(canonical_json(&Value::Object(catalog.clone())).as_bytes());
    catalog.insert("catalog_digest".to_owned(), json!(digest));
    Ok((policy, Value::Object(catalog)))
}

#[derive(Clone, Debug)]
pub struct RoomIdentity {
    pub room_id: String,
    pub home_install_id: String,
    pub authority_gateway_id: String,
    pub authority_epoch: i64,
    pub member_id: String,
}

#[derive(Clone, Debug)]
pub struct GrantClaims {
    pub payload: Map<String, Value>,
    pub issued_at: f64,
    pub status_expires_at: f64,
    pub permissions: Vec<String>,
}

impl GrantClaims {
    pub fn identity(&self) -> Result<RoomIdentity, String> {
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

    pub fn text(&self, key: &str) -> Result<String, String> {
        self.payload
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("{key} is invalid"))
    }

    pub fn scope(&self) -> Result<hermes_sqlite::RoomGrantScope, String> {
        Ok(hermes_sqlite::RoomGrantScope {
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

    pub fn hard_expiry(&self) -> f64 {
        self.status_expires_at
    }
}

#[allow(clippy::too_many_arguments)]
pub fn issue_room_grant(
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

pub fn decode_room_grant(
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
    object
        .get("authority_epoch")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 1)
        .ok_or_else(|| "authority_epoch must be a positive integer".to_owned())?;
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

/// Read a grant's unverified claims scope for revocation/registration fences.
pub fn room_grant_matches_scope(
    token: &str,
    room_id: &str,
    member_id: &str,
    home_install_id: &str,
    authority_gateway_id: &str,
    authority_epoch: i64,
) -> bool {
    let Some((encoded, _)) = token.split_once('.') else {
        return false;
    };
    let Some(bytes) = b64url_decode(encoded) else {
        return false;
    };
    let Ok(Value::Object(claims)) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    claims.get("room_id").and_then(Value::as_str) == Some(room_id)
        && claims.get("member_id").and_then(Value::as_str) == Some(member_id)
        && claims.get("home_install_id").and_then(Value::as_str) == Some(home_install_id)
        && claims.get("authority_gateway_id").and_then(Value::as_str) == Some(authority_gateway_id)
        && claims.get("authority_epoch").and_then(Value::as_i64) == Some(authority_epoch)
}

pub fn float_field(value: Option<&Value>) -> Result<Option<f64>, String> {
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

pub fn identity_from_body(body: &Map<String, Value>) -> Result<RoomIdentity, String> {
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

fn validate_digest(value: Option<&Value>, label: &str) -> Result<String, String> {
    let text = value
        .and_then(Value::as_str)
        .filter(|digest| digest.len() == 64 && digest.chars().all(|ch| ch.is_ascii_hexdigit()))
        .ok_or_else(|| format!("{label} must be a sha256 digest"))?;
    Ok(text.to_owned())
}

fn validate_execution_policy_value(value: &Value) -> Result<Value, String> {
    let Some(object) = value.as_object() else {
        return Err("execution policy fields are invalid".to_owned());
    };
    let fields: std::collections::HashSet<&str> = [
        "version",
        "target_profile",
        "enabled_toolsets",
        "approval_mode",
        "max_iterations",
        "policy_digest",
    ]
    .into_iter()
    .collect();
    let keys: std::collections::HashSet<&str> = object.keys().map(String::as_str).collect();
    if keys != fields {
        return Err("execution policy fields are invalid".to_owned());
    }
    if object.get("version").and_then(Value::as_i64) != Some(1) {
        return Err("execution policy version is unsupported".to_owned());
    }
    let target_profile = object
        .get("target_profile")
        .and_then(Value::as_str)
        .map(|profile| validate_identifier(profile, "target_profile"))
        .transpose()?
        .ok_or_else(|| "target_profile is invalid".to_owned())?;
    let Some(raw_toolsets) = object.get("enabled_toolsets").and_then(Value::as_array) else {
        return Err("enabled_toolsets are invalid".to_owned());
    };
    if raw_toolsets.is_empty() || raw_toolsets.len() > 128 {
        return Err("enabled_toolsets are invalid".to_owned());
    }
    let mut toolsets = Vec::with_capacity(raw_toolsets.len());
    for item in raw_toolsets {
        let name = item
            .as_str()
            .ok_or_else(|| "enabled_toolset is invalid".to_owned())?;
        toolsets.push(validate_identifier(name, "enabled_toolset")?);
    }
    toolsets.sort();
    let before_dedupe = toolsets.len();
    toolsets.dedup();
    if toolsets.len() != before_dedupe || !toolsets.iter().any(|toolset| toolset == "bot_room") {
        return Err("enabled_toolsets are invalid".to_owned());
    }
    let approval_mode = object
        .get("approval_mode")
        .and_then(Value::as_str)
        .map(|mode| mode.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(approval_mode.as_str(), "manual" | "smart" | "off") {
        return Err("approval_mode is invalid".to_owned());
    }
    let max_iterations = object
        .get("max_iterations")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 1)
        .ok_or_else(|| "max_iterations is invalid".to_owned())?;
    let supplied =
        validate_digest(object.get("policy_digest"), "policy_digest")?.to_ascii_lowercase();
    let unsigned = json!({
        "version": 1,
        "target_profile": target_profile,
        "enabled_toolsets": toolsets,
        "approval_mode": approval_mode,
        "max_iterations": max_iterations,
    });
    if supplied != sha256_hex(canonical_json(&unsigned).as_bytes()) {
        return Err("policy_digest does not match the execution policy".to_owned());
    }
    Ok(json!({
        "version": 1,
        "target_profile": target_profile,
        "enabled_toolsets": toolsets,
        "approval_mode": approval_mode,
        "max_iterations": max_iterations,
        "policy_digest": supplied,
    }))
}

/// Validate an incoming RoomLink capability catalog (exact fields, digest, endpoint and policy).
pub fn validate_room_catalog(value: &Value) -> Result<Value, String> {
    let Some(object) = value.as_object() else {
        return Err("capability catalog must be an object".to_owned());
    };
    let required: std::collections::HashSet<&str> = [
        "installation_id",
        "protocol_versions",
        "link_modes",
        "persistent_process",
        "text",
        "attachments",
        "execution_policy",
        "catalog_digest",
    ]
    .into_iter()
    .collect();
    let keys: std::collections::HashSet<&str> = object.keys().map(String::as_str).collect();
    let missing: Vec<&str> = required.difference(&keys).copied().collect();
    if !missing.is_empty() {
        let mut missing = missing;
        missing.sort_unstable();
        return Err(format!(
            "capability catalog is missing fields: {}",
            missing.join(", ")
        ));
    }
    if let Some(unknown) = keys
        .iter()
        .find(|key| !required.contains(*key) && **key != "endpoint")
    {
        return Err(format!("capability catalog has unknown fields: {unknown}"));
    }
    let installation_id = object
        .get("installation_id")
        .and_then(Value::as_str)
        .map(|id| validate_identifier(id, "installation_id"))
        .transpose()?
        .ok_or_else(|| "installation_id is invalid".to_owned())?;
    let Some(versions) = object.get("protocol_versions").and_then(Value::as_array) else {
        return Err("protocol_versions must be a non-empty list".to_owned());
    };
    if versions.is_empty()
        || versions
            .iter()
            .any(|version| version.as_i64().is_none_or(|value| value < 1))
    {
        return Err("protocol_versions must be a non-empty list".to_owned());
    }
    let Some(link_modes) = object.get("link_modes").and_then(Value::as_array) else {
        return Err("link_modes must be a non-empty list".to_owned());
    };
    if link_modes.is_empty()
        || link_modes.iter().any(|mode| {
            mode.as_str().is_none_or(|mode| {
                !matches!(mode, "direct" | "overlay" | "relay" | "pull" | "desktop")
            })
        })
    {
        return Err("link_modes contains an unsupported mode".to_owned());
    }
    for field in ["persistent_process", "text", "attachments"] {
        if object.get(field).and_then(Value::as_bool).is_none() {
            return Err(format!("{field} must be a boolean"));
        }
    }
    let policy = validate_execution_policy_value(
        object
            .get("execution_policy")
            .ok_or_else(|| "execution_policy fields are invalid".to_owned())?,
    )?;
    if object.contains_key("endpoint") {
        let endpoint = object
            .get("endpoint")
            .and_then(Value::as_object)
            .ok_or_else(|| "endpoint capability is invalid".to_owned())?;
        let available = endpoint
            .get("available")
            .and_then(Value::as_bool)
            .ok_or_else(|| "endpoint capability is invalid".to_owned())?;
        if available {
            let expected: std::collections::HashSet<&str> =
                ["available", "url", "transport_security"]
                    .into_iter()
                    .collect();
            let keys: std::collections::HashSet<&str> =
                endpoint.keys().map(String::as_str).collect();
            if keys != expected {
                return Err("endpoint capability fields are invalid".to_owned());
            }
            let url = endpoint
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| "endpoint capability is invalid".to_owned())?;
            let (_, security) = validate_room_link_url(url)
                .ok_or_else(|| "endpoint capability is invalid".to_owned())?;
            if endpoint.get("transport_security").and_then(Value::as_str) != Some(security.as_str())
            {
                return Err("endpoint transport_security does not match its URL".to_owned());
            }
        } else {
            let expected: std::collections::HashSet<&str> =
                ["available", "reason"].into_iter().collect();
            let keys: std::collections::HashSet<&str> =
                endpoint.keys().map(String::as_str).collect();
            if keys != expected {
                return Err("endpoint capability fields are invalid".to_owned());
            }
            endpoint
                .get("reason")
                .and_then(Value::as_str)
                .map(|reason| validate_identifier(reason, "endpoint.reason"))
                .transpose()?;
        }
    }
    let supplied = validate_digest(object.get("catalog_digest"), "catalog_digest")?;
    let mut unsigned = object.clone();
    unsigned.remove("catalog_digest");
    if sha256_hex(canonical_json(&Value::Object(unsigned)).as_bytes()) != supplied {
        return Err("catalog_digest does not match the catalog".to_owned());
    }
    let mut normalized = object.clone();
    normalized.insert("installation_id".to_owned(), json!(installation_id));
    normalized.insert("execution_policy".to_owned(), policy);
    normalized.insert("catalog_digest".to_owned(), json!(supplied));
    Ok(Value::Object(normalized))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_links_only_and_relay_modes_fail_closed() {
        assert!(link_mode_supported("direct"));
        assert!(!link_mode_supported("relay"));
        assert!(!link_mode_supported("pull"));
        assert!(!link_mode_supported("overlay"));
        assert!(!link_mode_supported("desktop"));
        assert_eq!(link_modes_json(), json!(["direct"]));
        assert!(require_dispatch_link_mode("relay").is_err());
        assert!(require_dispatch_link_mode("direct").is_ok());
    }

    #[test]
    fn endpoints_reject_relay_and_plaintext_non_loopback() {
        assert_eq!(
            validate_room_link_url("https://peer.example.test/room"),
            Some(("https://peer.example.test/room".into(), "tls".into()))
        );
        assert_eq!(
            validate_room_link_url("http://127.0.0.1:8080/room"),
            Some(("http://127.0.0.1:8080/room".into(), "loopback".into()))
        );
        assert!(validate_room_link_url("http://peer.example.test:8080").is_none());
        assert!(validate_room_link_url("relay://peer.example.test/room").is_none());
        assert!(validate_room_link_url("https://user@peer.example.test").is_none());
        assert!(validate_room_link_url("https://peer.example.test/?relay=1").is_none());
        assert_eq!(
            validate_target_url("http://peer.example.test:8377").unwrap_err(),
            "target_url must use https outside the local machine"
        );
    }

    #[test]
    fn grant_round_trip_and_catalog_digest_validation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("tester");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("config.yaml"), "{}\n").unwrap();
        let installation = local_authority_gateway_id(&root).unwrap();
        let (policy, catalog) = local_room_catalog(&root, "tester", &installation).unwrap();
        let validated = validate_room_catalog(&catalog).unwrap();
        assert_eq!(validated["installation_id"], installation);
        assert_eq!(validated["protocol_versions"], json!([2]));
        let secret = grant_secret(&root).unwrap();
        let identity = RoomIdentity {
            room_id: "room-1".into(),
            home_install_id: "install-home".into(),
            authority_gateway_id: "install-home".into(),
            authority_epoch: 1,
            member_id: "m1".into(),
        };
        let permissions = GRANT_PERMISSIONS
            .iter()
            .map(|p| (*p).to_owned())
            .collect::<Vec<_>>();
        let digest = policy["policy_digest"].as_str().unwrap();
        let (token, _) = issue_room_grant(
            &secret,
            "grant-1",
            &identity,
            &installation,
            "tester",
            digest,
            &permissions,
            100.0,
            3600.0,
            Some(4060.0),
        )
        .unwrap();
        let claims = decode_room_grant(&secret, &token, "status", 101.0).unwrap();
        assert_eq!(claims.text("room_id").unwrap(), "room-1");
        assert!(room_grant_matches_scope(
            &token,
            "room-1",
            "m1",
            "install-home",
            "install-home",
            1
        ));
        assert!(decode_room_grant(&secret, &format!("{token}x"), "status", 101.0).is_err());
        let mut tampered = catalog.clone();
        tampered["text"] = json!(false);
        assert_eq!(
            validate_room_catalog(&tampered).unwrap_err(),
            "catalog_digest does not match the catalog"
        );
    }
}
