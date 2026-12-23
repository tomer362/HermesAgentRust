//! Cron job HTTP routes (`/api/jobs`) and the Chronos fire webhook (`/api/cron/fire`).
//!
//! Job CRUD/actions operate on the profile's `cron/jobs.json` under the upstream jobs lock via
//! the model-facing cron store; manual `run` queues the job for the next scheduler tick (the
//! Rust port has no in-process manual runner). The fire webhook authenticates a NAS-minted
//! asymmetric JWT against the launch home's `cron.chronos` config (never the profile's, and
//! never API_SERVER_KEY), fails closed on every malformed/unverifiable input, honours ESTOP,
//! and deduplicates a redelivered `fire_at` occurrence through the durable cron claims store.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use hermes_sqlite::{CronOutcome, SqliteCronClaims};
use hermes_tools::cronjob_manage::{
    api_cron_create, api_cron_get, api_cron_list, api_cron_pause, api_cron_remove, api_cron_resume,
    api_cron_trigger, api_cron_update, scan_cron_prompt,
};
use ring::signature;
use serde_json::{Map, Value, json};

use super::{GatewayState, auth_error, authorized};

const MAX_NAME_LENGTH: usize = 200;
const MAX_PROMPT_LENGTH: usize = 5000;
const UPDATE_ALLOWED_FIELDS: [&str; 9] = [
    "name", "schedule", "prompt", "deliver", "skills", "skill", "repeat", "enabled", "timezone",
];
const FIRE_PURPOSE: &str = "cron_fire";
const JWT_LEEWAY: f64 = 30.0;
const FIRE_RETRY_AFTER_SECONDS: u32 = 60;

fn now_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn redact(message: &str) -> String {
    hermes_tools::redact::redact_sensitive_text(message, true)
}

fn cron_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": redact(message)}))).into_response()
}

fn json_object(body: &Bytes) -> Result<Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(cron_error(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
        )),
        Err(error) => Err(cron_error(StatusCode::BAD_REQUEST, &error.to_string())),
    }
}

fn valid_job_id(job_id: &str) -> bool {
    job_id.len() == 12
        && job_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn job_id_guard(job_id: &str) -> Result<(), Response> {
    if valid_job_id(job_id) {
        Ok(())
    } else {
        Err(cron_error(StatusCode::BAD_REQUEST, "Invalid job ID format"))
    }
}

fn validate_prompt(prompt: &str) -> Option<Response> {
    if prompt.chars().count() > MAX_PROMPT_LENGTH {
        return Some(cron_error(
            StatusCode::BAD_REQUEST,
            &format!("Prompt must be \u{2264} {MAX_PROMPT_LENGTH} characters"),
        ));
    }
    if !prompt.is_empty()
        && let Some(error) = scan_cron_prompt(prompt)
    {
        return Some(cron_error(StatusCode::BAD_REQUEST, &error));
    }
    None
}

async fn off_loop<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| error.to_string())?
}

/// `GET /api/jobs`.
pub(super) async fn list(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let include_disabled = query
        .get("include_disabled")
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1"))
        .unwrap_or(false);
    let root = state.profile_root.clone();
    match off_loop(move || api_cron_list(&root, include_disabled)).await {
        Ok(jobs) => Json(json!({"jobs": jobs})).into_response(),
        Err(error) => cron_error(StatusCode::INTERNAL_SERVER_ERROR, &error),
    }
}

fn request_origin(headers: &HeaderMap) -> Value {
    let mut origin = Map::new();
    origin.insert("platform".to_owned(), json!("api_server"));
    origin.insert("chat_id".to_owned(), json!("api"));
    for (header, key) in [
        ("x-forwarded-for", "forwarded_for"),
        ("x-real-ip", "real_ip"),
        ("user-agent", "user_agent"),
        ("x-hermes-peer-principal", "peer_principal"),
    ] {
        if let Some(value) = headers
            .get(header)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let max = if key == "user_agent" { 300 } else { 200 };
            let cleaned: String = value.replace(['\r', '\n'], " ").chars().take(max).collect();
            origin.insert(key.to_owned(), json!(cleaned));
        }
    }
    Value::Object(origin)
}

/// `POST /api/jobs`.
pub(super) async fn create(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let map = match json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let name = match map.get("name") {
        Some(Value::String(text)) => text.trim().to_owned(),
        None | Some(Value::Null) => String::new(),
        Some(_) => return cron_error(StatusCode::BAD_REQUEST, "Name must be a string"),
    };
    if name.is_empty() {
        return cron_error(StatusCode::BAD_REQUEST, "Name is required");
    }
    if name.chars().count() > MAX_NAME_LENGTH {
        return cron_error(
            StatusCode::BAD_REQUEST,
            &format!("Name must be \u{2264} {MAX_NAME_LENGTH} characters"),
        );
    }
    let schedule = match map.get("schedule") {
        Some(Value::String(text)) => text.trim().to_owned(),
        None | Some(Value::Null) => String::new(),
        Some(_) => return cron_error(StatusCode::BAD_REQUEST, "Schedule must be a string"),
    };
    if schedule.is_empty() {
        return cron_error(StatusCode::BAD_REQUEST, "Schedule is required");
    }
    let prompt = match map.get("prompt") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return cron_error(StatusCode::BAD_REQUEST, "Prompt must be a string"),
    };
    if let Some(response) = validate_prompt(&prompt) {
        return response;
    }
    if let Some(repeat) = map.get("repeat")
        && !repeat.is_null()
        && !(repeat.is_i64() && repeat.as_i64().is_some_and(|value| value >= 1))
    {
        return cron_error(StatusCode::BAD_REQUEST, "Repeat must be a positive integer");
    }
    let mut arguments = Map::new();
    arguments.insert("action".to_owned(), json!("create"));
    arguments.insert("name".to_owned(), json!(name));
    arguments.insert("schedule".to_owned(), json!(schedule));
    arguments.insert("prompt".to_owned(), json!(prompt));
    arguments.insert(
        "deliver".to_owned(),
        map.get("deliver")
            .cloned()
            .unwrap_or_else(|| json!("local")),
    );
    for key in [
        "paused",
        "paused_reason",
        "timezone",
        "repeat",
        "skills",
        "skill",
    ] {
        if let Some(value) = map.get(key).filter(|value| !value.is_null()) {
            arguments.insert(key.to_owned(), value.clone());
        }
    }
    let origin = request_origin(&headers);
    let root = state.profile_root.clone();
    let value = Value::Object(arguments);
    match off_loop(move || api_cron_create(&root, &value, Some(origin))).await {
        Ok(job) => Json(json!({"job": job})).into_response(),
        Err(error) => cron_error(StatusCode::BAD_REQUEST, &error),
    }
}

/// `GET /api/jobs/{job_id}`.
pub(super) async fn get(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    if let Err(response) = job_id_guard(&job_id) {
        return response;
    }
    let root = state.profile_root.clone();
    let id = job_id.clone();
    match off_loop(move || api_cron_get(&root, &id)).await {
        Ok(Some(job)) => Json(json!({"job": job})).into_response(),
        Ok(None) => cron_error(StatusCode::NOT_FOUND, "Job not found"),
        Err(error) => cron_error(StatusCode::INTERNAL_SERVER_ERROR, &error),
    }
}

/// `PATCH /api/jobs/{job_id}`.
pub(super) async fn update(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    if let Err(response) = job_id_guard(&job_id) {
        return response;
    }
    let map = match json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let mut sanitized = Map::new();
    for (key, value) in map {
        if UPDATE_ALLOWED_FIELDS.contains(&key.as_str()) {
            sanitized.insert(key, value);
        }
    }
    if sanitized.is_empty() {
        return cron_error(StatusCode::BAD_REQUEST, "No valid fields to update");
    }
    for key in ["name", "prompt", "schedule"] {
        if let Some(value) = sanitized.get(key)
            && !value.is_string()
        {
            let label = format!("{}{}", key[..1].to_ascii_uppercase(), &key[1..]);
            return cron_error(
                StatusCode::BAD_REQUEST,
                &format!("{label} must be a string"),
            );
        }
    }
    if let Some(Value::String(name)) = sanitized.get("name")
        && name.chars().count() > MAX_NAME_LENGTH
    {
        return cron_error(
            StatusCode::BAD_REQUEST,
            &format!("Name must be \u{2264} {MAX_NAME_LENGTH} characters"),
        );
    }
    if let Some(Value::String(prompt)) = sanitized.get("prompt")
        && let Some(response) = validate_prompt(prompt)
    {
        return response;
    }
    if let Some(enabled) = sanitized.get("enabled")
        && !enabled.is_boolean()
    {
        return cron_error(StatusCode::BAD_REQUEST, "enabled must be a boolean");
    }
    let root = state.profile_root.clone();
    let id = job_id.clone();
    match off_loop(move || api_cron_update(&root, &id, &sanitized)).await {
        Ok(Some(job)) => Json(json!({"job": job})).into_response(),
        Ok(None) => cron_error(StatusCode::NOT_FOUND, "Job not found"),
        Err(error) => cron_error(StatusCode::BAD_REQUEST, &error),
    }
}

/// `DELETE /api/jobs/{job_id}`.
pub(super) async fn delete(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    if let Err(response) = job_id_guard(&job_id) {
        return response;
    }
    let root = state.profile_root.clone();
    let id = job_id.clone();
    match off_loop(move || api_cron_remove(&root, &id)).await {
        Ok(true) => Json(json!({"ok": true})).into_response(),
        Ok(false) => cron_error(StatusCode::NOT_FOUND, "Job not found"),
        Err(error) => cron_error(StatusCode::INTERNAL_SERVER_ERROR, &error),
    }
}

/// `POST /api/jobs/{job_id}/pause`.
pub(super) async fn pause(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    if let Err(response) = job_id_guard(&job_id) {
        return response;
    }
    let root = state.profile_root.clone();
    let id = job_id.clone();
    match off_loop(move || api_cron_pause(&root, &id, None)).await {
        Ok(Some(job)) => Json(json!({"job": job})).into_response(),
        Ok(None) => cron_error(StatusCode::NOT_FOUND, "Job not found"),
        Err(error) => cron_error(StatusCode::BAD_REQUEST, &error),
    }
}

/// `POST /api/jobs/{job_id}/resume`.
pub(super) async fn resume(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    if let Err(response) = job_id_guard(&job_id) {
        return response;
    }
    let root = state.profile_root.clone();
    let id = job_id.clone();
    match off_loop(move || api_cron_resume(&root, &id)).await {
        Ok(Some(job)) => Json(json!({"job": job})).into_response(),
        Ok(None) => cron_error(StatusCode::NOT_FOUND, "Job not found"),
        Err(error) => cron_error(StatusCode::BAD_REQUEST, &error),
    }
}

/// `POST /api/jobs/{job_id}/run`.
pub(super) async fn run(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    if let Err(response) = job_id_guard(&job_id) {
        return response;
    }
    let mut extra_prompt = None;
    if !body.is_empty()
        && let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&body)
        && let Some(raw) = map.get("prompt").filter(|value| !value.is_null())
    {
        let prompt = match raw {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        if let Some(response) = validate_prompt(&prompt) {
            return response;
        }
        if !prompt.is_empty() {
            extra_prompt = Some(prompt);
        }
    }
    let root = state.profile_root.clone();
    let id = job_id.clone();
    match off_loop(move || api_cron_trigger(&root, &id, extra_prompt.as_deref())).await {
        Ok(Some(job)) => Json(json!({"job": job})).into_response(),
        Ok(None) => cron_error(StatusCode::NOT_FOUND, "Job not found"),
        Err(error) => cron_error(StatusCode::BAD_REQUEST, &error),
    }
}

// -- Chronos fire webhook ---------------------------------------------------------------------

fn launch_home(profile_root: &Path) -> PathBuf {
    // `/state/profiles/<name>` -> launch home `/state`; a standalone home is itself.
    if profile_root
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("profiles")
        && let Some(home) = profile_root.parent().and_then(Path::parent)
    {
        return home.to_path_buf();
    }
    profile_root.to_path_buf()
}

fn chronos_settings(profile_root: &Path) -> (String, Option<String>, Option<String>) {
    let home = launch_home(profile_root);
    let config_path = home.join("config.yaml");
    let Ok(source) = std::fs::read_to_string(&config_path) else {
        return (String::new(), None, None);
    };
    let Ok(document) = hermes_config::document::parse_document(&source) else {
        return (String::new(), None, None);
    };
    let chronos = document.get("cron").and_then(|cron| cron.get("chronos"));
    let text = |key: &str| {
        chronos
            .and_then(|chronos| chronos.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    (
        text("expected_audience").unwrap_or_default(),
        text("nas_jwks_url"),
        text("portal_url"),
    )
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
    let mut out = Vec::with_capacity(trimmed.len() * 3 / 4);
    let bytes = trimmed.as_bytes();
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

struct Der<'a> {
    data: &'a [u8],
}

impl<'a> Der<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn read(&mut self) -> Option<(u8, &'a [u8])> {
        let (&tag, rest) = self.data.split_first()?;
        let (&first, mut rest) = rest.split_first()?;
        let length = if first & 0x80 == 0 {
            first as usize
        } else {
            let count = (first & 0x7f) as usize;
            if count == 0 || count > 4 || rest.len() < count {
                return None;
            }
            let mut value = 0usize;
            for byte in &rest[..count] {
                value = value.checked_mul(256)?.checked_add(*byte as usize)?;
            }
            rest = &rest[count..];
            value
        };
        if rest.len() < length {
            return None;
        }
        let (content, remaining) = rest.split_at(length);
        self.data = remaining;
        Some((tag, content))
    }
}

fn parse_rsa_der_n_e(der: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut outer = Der::new(der);
    let (tag, seq) = outer.read()?;
    if tag != 0x30 {
        return None;
    }
    let mut top = Der::new(seq);
    let (first_tag, first) = top.read()?;
    let trim = |bytes: &[u8]| -> Vec<u8> {
        let mut slice = bytes;
        while slice.len() > 1 && slice[0] == 0 {
            slice = &slice[1..];
        }
        slice.to_vec()
    };
    match first_tag {
        0x30 => {
            // SubjectPublicKeyInfo: AlgorithmIdentifier then BIT STRING -> RSAPublicKey.
            let (bit_tag, bit) = top.read()?;
            if bit_tag != 0x03 || bit.is_empty() || bit[0] != 0 {
                return None;
            }
            let mut inner = Der::new(&bit[1..]);
            let (inner_tag, content) = inner.read()?;
            if inner_tag != 0x30 {
                return None;
            }
            parse_rsa_sequence_content(content)
        }
        0x02 => {
            // PKCS#1 RSAPublicKey: first INTEGER is modulus; read exponent next.
            let (e_tag, e) = top.read()?;
            if e_tag != 0x02 {
                return None;
            }
            Some((trim(first), trim(e)))
        }
        _ => None,
    }
}

fn parse_rsa_sequence_content(content: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut inner = Der::new(content);
    let (n_tag, n) = inner.read()?;
    let (e_tag, e) = inner.read()?;
    if n_tag != 0x02 || e_tag != 0x02 {
        return None;
    }
    let trim = |bytes: &[u8]| -> Vec<u8> {
        let mut slice = bytes;
        while slice.len() > 1 && slice[0] == 0 {
            slice = &slice[1..];
        }
        slice.to_vec()
    };
    Some((trim(n), trim(e)))
}

fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    let mut body = String::new();
    let mut inside = false;
    for line in pem.lines() {
        let line = line.trim();
        if line.starts_with("-----BEGIN") {
            inside = true;
            continue;
        }
        if line.starts_with("-----END") {
            break;
        }
        if inside {
            body.push_str(line);
        }
    }
    if body.is_empty() {
        return None;
    }
    // Standard base64 decode through the same table (both +/ and -_ accepted).
    b64url_decode(&body)
}

const JWKS_CACHE_TTL: Duration = Duration::from_secs(300);
const JWKS_CACHE_MAX_ENTRIES: usize = 16;
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_SECP384R1: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];

struct CachedJwks {
    value: Value,
    fetched_at: Instant,
}

fn jwks_cache() -> &'static Mutex<HashMap<String, CachedJwks>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedJwks>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn fetch_jwks(url: &str) -> Option<Value> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let response = client
        .get(url)
        .header("Accept", "application/json")
        .header("User-Agent", "HermesAgent/1.0")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<Value>().await.ok()
}

/// Process-wide JWKS cache keyed by URL (upstream `_JWK_CLIENTS` parity): a fresh client
/// per fire re-fetched the key set on every delivery. Returns `(jwks, from_cache)`.
async fn fetch_jwks_cached(url: &str, force: bool) -> Option<(Value, bool)> {
    if !force {
        let cache = jwks_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cache.get(url)
            && entry.fetched_at.elapsed() < JWKS_CACHE_TTL
        {
            return Some((entry.value.clone(), true));
        }
    }
    let value = fetch_jwks(url).await?;
    let mut cache = jwks_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !cache.contains_key(url)
        && cache.len() >= JWKS_CACHE_MAX_ENTRIES
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.fetched_at)
            .map(|(key, _)| key.clone())
    {
        cache.remove(&oldest);
    }
    cache.insert(
        url.to_owned(),
        CachedJwks {
            value: value.clone(),
            fetched_at: Instant::now(),
        },
    );
    Some((value, false))
}

fn jwk_rsa_components(key: &Value) -> Option<(Vec<u8>, Vec<u8>)> {
    if key.get("kty").and_then(Value::as_str) != Some("RSA") {
        return None;
    }
    let n = b64url_decode(key.get("n")?.as_str()?)?;
    let e = b64url_decode(key.get("e")?.as_str()?)?;
    if n.is_empty() || e.is_empty() {
        return None;
    }
    Some((n, e))
}

fn jwk_ec_components(key: &Value, curve: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    if key.get("kty").and_then(Value::as_str) != Some("EC") {
        return None;
    }
    if key.get("crv").and_then(Value::as_str) != Some(curve) {
        return None;
    }
    let size = match curve {
        "P-256" => 32,
        "P-384" => 48,
        _ => return None,
    };
    let x = b64url_decode(key.get("x")?.as_str()?)?;
    let y = b64url_decode(key.get("y")?.as_str()?)?;
    if x.len() != size || y.len() != size {
        return None;
    }
    Some((x, y))
}

fn verify_rsa(alg: &str, n: &[u8], e: &[u8], message: &[u8], signature_bytes: &[u8]) -> bool {
    let components = signature::RsaPublicKeyComponents { n, e };
    match alg {
        "RS256" => components
            .verify(
                &signature::RSA_PKCS1_2048_8192_SHA256,
                message,
                signature_bytes,
            )
            .is_ok(),
        "RS384" => components
            .verify(
                &signature::RSA_PKCS1_2048_8192_SHA384,
                message,
                signature_bytes,
            )
            .is_ok(),
        "RS512" => components
            .verify(
                &signature::RSA_PKCS1_2048_8192_SHA512,
                message,
                signature_bytes,
            )
            .is_ok(),
        _ => false,
    }
}

fn verify_ec_point(alg: &str, point: &[u8], message: &[u8], signature_bytes: &[u8]) -> bool {
    let (algorithm, expected_len): (&dyn signature::VerificationAlgorithm, usize) = match alg {
        "ES256" => (&signature::ECDSA_P256_SHA256_FIXED, 65),
        "ES384" => (&signature::ECDSA_P384_SHA384_FIXED, 97),
        _ => return false,
    };
    if point.len() != expected_len || point.first() != Some(&0x04) {
        return false;
    }
    signature::UnparsedPublicKey::new(algorithm, point)
        .verify(message, signature_bytes)
        .is_ok()
}

fn verify_ec(
    alg: &str,
    curve: &str,
    x: &[u8],
    y: &[u8],
    message: &[u8],
    signature_bytes: &[u8],
) -> bool {
    let (expected_alg, size) = match curve {
        "P-256" => ("ES256", 32),
        "P-384" => ("ES384", 48),
        _ => return false,
    };
    if alg != expected_alg || x.len() != size || y.len() != size {
        return false;
    }
    let mut point = Vec::with_capacity(1 + x.len() + y.len());
    point.push(0x04);
    point.extend_from_slice(x);
    point.extend_from_slice(y);
    verify_ec_point(alg, &point, message, signature_bytes)
}

/// Parse an uncompressed EC SubjectPublicKeyInfo DER key into `(curve_bits, point)`.
fn parse_ec_spki(der: &[u8]) -> Option<(usize, Vec<u8>)> {
    let mut outer = Der::new(der);
    let (tag, seq) = outer.read()?;
    if tag != 0x30 {
        return None;
    }
    let mut top = Der::new(seq);
    let (alg_tag, alg) = top.read()?;
    if alg_tag != 0x30 {
        return None;
    }
    let mut algorithm = Der::new(alg);
    let (oid_tag, oid) = algorithm.read()?;
    if oid_tag != 0x06 || oid != OID_EC_PUBLIC_KEY {
        return None;
    }
    let (curve_tag, curve) = algorithm.read()?;
    if curve_tag != 0x06 {
        return None;
    }
    let bits = if curve == OID_PRIME256V1 {
        256
    } else if curve == OID_SECP384R1 {
        384
    } else {
        return None;
    };
    let (bit_tag, bit) = top.read()?;
    if bit_tag != 0x03 || bit.is_empty() || bit[0] != 0 {
        return None;
    }
    let point = &bit[1..];
    if point.len() != 1 + 2 * (bits / 8) || point[0] != 0x04 {
        return None;
    }
    Some((bits, point.to_vec()))
}

fn verify_jwk(alg: &str, key: &Value, message: &[u8], signature_bytes: &[u8]) -> bool {
    match alg {
        "RS256" | "RS384" | "RS512" => jwk_rsa_components(key)
            .is_some_and(|(n, e)| verify_rsa(alg, &n, &e, message, signature_bytes)),
        "ES256" => jwk_ec_components(key, "P-256")
            .is_some_and(|(x, y)| verify_ec(alg, "P-256", &x, &y, message, signature_bytes)),
        "ES384" => jwk_ec_components(key, "P-384")
            .is_some_and(|(x, y)| verify_ec(alg, "P-384", &x, &y, message, signature_bytes)),
        _ => false,
    }
}

fn verify_jwk_set(
    alg: &str,
    keys: &[Value],
    kid: Option<&str>,
    message: &[u8],
    signature_bytes: &[u8],
) -> (bool, bool) {
    let mut verified = false;
    let mut matched_kid = false;
    for key in keys {
        if let Some(kid) = kid
            && key.get("kid").and_then(Value::as_str) != Some(kid)
        {
            continue;
        }
        matched_kid = true;
        if verify_jwk(alg, key, message, signature_bytes) {
            verified = true;
            break;
        }
    }
    (verified, matched_kid)
}

async fn verify_fire_token(
    token: &str,
    expected_audience: &str,
    jwks_or_key: Option<&str>,
    issuer: Option<&str>,
) -> Option<Value> {
    if token.is_empty() || expected_audience.is_empty() {
        return None;
    }
    let key_material = jwks_or_key.filter(|value| !value.trim().is_empty())?;
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let header_bytes = b64url_decode(parts[0])?;
    let payload_bytes = b64url_decode(parts[1])?;
    let signature_bytes = b64url_decode(parts[2])?;
    let header: Value = serde_json::from_slice(&header_bytes).ok()?;
    let alg = header.get("alg").and_then(Value::as_str)?;
    if !matches!(alg, "RS256" | "RS384" | "RS512" | "ES256" | "ES384") {
        return None;
    }
    let signed = format!("{}.{}", parts[0], parts[1]);
    let message = signed.as_bytes();
    let verified = if key_material.starts_with("http://") || key_material.starts_with("https://") {
        let kid = header.get("kid").and_then(Value::as_str);
        let (jwks, from_cache) = fetch_jwks_cached(key_material, false).await?;
        let keys = jwks.get("keys")?.as_array()?;
        let (mut verified, mut matched_kid) =
            verify_jwk_set(alg, keys, kid, message, &signature_bytes);
        // A rotation can publish a new kid while the cached set is fresh: refresh once.
        if !verified && !matched_kid && from_cache {
            let (fresh, _) = fetch_jwks_cached(key_material, true).await?;
            let fresh_keys = fresh.get("keys")?.as_array()?;
            (verified, matched_kid) =
                verify_jwk_set(alg, fresh_keys, kid, message, &signature_bytes);
        }
        if kid.is_some() && !matched_kid {
            false
        } else {
            verified
        }
    } else {
        let der = pem_to_der(key_material)?;
        match alg {
            "RS256" | "RS384" | "RS512" => {
                let (n, e) = parse_rsa_der_n_e(&der)?;
                verify_rsa(alg, &n, &e, message, &signature_bytes)
            }
            "ES256" | "ES384" => {
                let (bits, point) = parse_ec_spki(&der)?;
                let expected = if alg == "ES256" { 256 } else { 384 };
                bits == expected && verify_ec_point(alg, &point, message, &signature_bytes)
            }
            _ => false,
        }
    };
    if !verified {
        return None;
    }
    let payload: Value = serde_json::from_slice(&payload_bytes).ok()?;
    if !payload.is_object() {
        return None;
    }
    let now = now_f64();
    let exp = payload.get("exp")?.as_f64()?;
    if !exp.is_finite() || now > exp + JWT_LEEWAY {
        return None;
    }
    if let Some(nbf) = payload.get("nbf") {
        let nbf = nbf.as_f64()?;
        if !nbf.is_finite() || now + JWT_LEEWAY < nbf {
            return None;
        }
    }
    let audience_ok = match payload.get("aud")? {
        Value::String(text) => text == expected_audience,
        Value::Array(items) => items
            .iter()
            .any(|item| item.as_str() == Some(expected_audience)),
        _ => false,
    };
    if !audience_ok {
        return None;
    }
    if let Some(issuer) = issuer
        && payload.get("iss").and_then(Value::as_str) != Some(issuer)
    {
        return None;
    }
    if payload.get("purpose").and_then(Value::as_str) != Some(FIRE_PURPOSE) {
        return None;
    }
    Some(payload)
}

/// `POST /api/cron/fire` — Chronos fire webhook. Authenticated by the NAS JWT, never API_SERVER_KEY.
pub(super) async fn fire(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let received_at = Instant::now();
    let auth = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let token = auth.strip_prefix("Bearer ").map(str::trim).unwrap_or("");
    let (expected_audience, jwks_or_key, issuer) = chronos_settings(&state.profile_root);
    let claims = verify_fire_token(
        token,
        &expected_audience,
        jwks_or_key.as_deref(),
        issuer.as_deref(),
    )
    .await;
    if claims.is_none() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid fire token"})),
        )
            .into_response();
    }
    if let Some(response) = super::drain_refusal(&state.profile_root) {
        return response;
    }
    let body_value = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
    let job_id = body_value
        .get("job_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|job_id| !job_id.is_empty())
        .map(str::to_owned);
    let Some(job_id) = job_id else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "missing job_id"})),
        )
            .into_response();
    };
    if hermes_config::estop::is_engaged(&state.profile_root) {
        let mut response = (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "hermes is paused (ESTOP)", "job_id": job_id})),
        )
            .into_response();
        response.headers_mut().insert(
            "Retry-After",
            HeaderValue::from_str(&FIRE_RETRY_AFTER_SECONDS.to_string())
                .expect("retry-after is a valid header"),
        );
        return response;
    }
    let _ = received_at;
    let fire_at = body_value
        .get("fire_at")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let claims_store = match SqliteCronClaims::open(state.profile_root.clone()).await {
        Ok(store) => store,
        Err(error) => {
            eprintln!("[api_server] cron fire claims store unavailable: {error}");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "cron fire admission failed", "job_id": job_id})),
            )
                .into_response();
        }
    };
    let occurrence = fire_at
        .clone()
        .unwrap_or_else(|| format!("fire:{:.6}", now_f64()));
    if let Some(fire_at) = fire_at.as_deref()
        && matches!(claims_store.outcome(&job_id, fire_at).await, Ok(Some(_)))
    {
        return (
            StatusCode::OK,
            Json(json!({"status": "duplicate", "job_id": job_id})),
        )
            .into_response();
    }
    let claim = match claims_store
        .try_claim_at(&job_id, &occurrence, now_f64() as i64)
        .await
    {
        Ok(Some(claim)) => claim,
        Ok(None) => {
            return (
                StatusCode::OK,
                Json(json!({"status": "duplicate", "job_id": job_id})),
            )
                .into_response();
        }
        Err(error) => {
            eprintln!("[api_server] cron fire claim failed: {error}");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "cron fire admission failed", "job_id": job_id})),
            )
                .into_response();
        }
    };
    let root = state.profile_root.clone();
    let id = job_id.clone();
    let queued = off_loop(move || api_cron_trigger(&root, &id, None)).await;
    match queued {
        Ok(Some(_)) => {
            let _ = claims_store.finish(&claim, CronOutcome::Succeeded).await;
            (
                StatusCode::ACCEPTED,
                Json(json!({"status": "accepted", "job_id": job_id})),
            )
                .into_response()
        }
        Ok(None) => {
            let _ = claims_store.release(&claim).await;
            cron_error(StatusCode::NOT_FOUND, "Job not found")
        }
        Err(error) => {
            let _ = claims_store.finish(&claim, CronOutcome::Failed).await;
            eprintln!("[api_server] cron fire queue failed: {error}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "cron fire admission failed", "job_id": job_id})),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use ring::rand::SystemRandom;
    use ring::signature::{
        ECDSA_P256_SHA256_FIXED_SIGNING, ECDSA_P384_SHA384_FIXED_SIGNING, EcdsaKeyPair, KeyPair,
    };
    use serde_json::json;

    use super::*;

    fn b64url_encode(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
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

    fn generate(alg: &'static ring::signature::EcdsaSigningAlgorithm) -> EcdsaKeyPair {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
        EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).unwrap()
    }

    fn mint_jwt(key: &EcdsaKeyPair, alg: &str, kid: &str) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let header = json!({"alg": alg, "typ": "JWT", "kid": kid});
        let payload = json!({
            "aud": "agent:test",
            "iss": "https://portal.example.test",
            "purpose": "cron_fire",
            "iat": now,
            "nbf": now - 5,
            "exp": now + 3000,
        });
        let signing_input = format!(
            "{}.{}",
            b64url_encode(header.to_string().as_bytes()),
            b64url_encode(payload.to_string().as_bytes())
        );
        let rng = SystemRandom::new();
        let signature = key.sign(&rng, signing_input.as_bytes()).unwrap();
        format!("{signing_input}.{}", b64url_encode(signature.as_ref()))
    }

    fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        if content.len() < 0x80 {
            out.push(content.len() as u8);
        } else {
            out.push(0x81);
            out.push(content.len() as u8);
        }
        out.extend_from_slice(content);
        out
    }

    fn ec_pem(key: &EcdsaKeyPair, curve_oid: &[u8]) -> String {
        let point = key.public_key().as_ref().to_vec();
        let mut alg = Vec::new();
        alg.extend(der_tlv(0x06, OID_EC_PUBLIC_KEY));
        alg.extend(der_tlv(0x06, curve_oid));
        let mut bit = vec![0u8];
        bit.extend_from_slice(&point);
        let mut spki_body = der_tlv(0x30, &alg);
        spki_body.extend(der_tlv(0x03, &bit));
        let der = der_tlv(0x30, &spki_body);
        let body = b64url_encode(&der);
        format!("-----BEGIN PUBLIC KEY-----\n{body}\n-----END PUBLIC KEY-----")
    }

    #[test]
    fn ec_signatures_accept_p256_p384_and_reject_curve_or_alg_mismatch() {
        let p256 = generate(&ECDSA_P256_SHA256_FIXED_SIGNING);
        let p384 = generate(&ECDSA_P384_SHA384_FIXED_SIGNING);
        let rng = SystemRandom::new();
        let message = b"header.payload";

        let sig256 = p256.sign(&rng, message).unwrap();
        let public = p256.public_key().as_ref();
        let (x, y) = (&public[1..33], &public[33..]);
        assert!(verify_ec("ES256", "P-256", x, y, message, sig256.as_ref()));
        assert!(!verify_ec("ES384", "P-384", x, y, message, sig256.as_ref()));
        assert!(!verify_ec(
            "ES256",
            "P-256",
            x,
            y,
            b"other.payload",
            sig256.as_ref()
        ));

        let sig384 = p384.sign(&rng, message).unwrap();
        let public = p384.public_key().as_ref();
        let (x, y) = (&public[1..49], &public[49..]);
        assert!(verify_ec("ES384", "P-384", x, y, message, sig384.as_ref()));
        assert!(!verify_ec("ES256", "P-256", x, y, message, sig384.as_ref()));
    }

    #[test]
    fn parse_ec_spki_reads_uncompressed_public_points() {
        let p256 = generate(&ECDSA_P256_SHA256_FIXED_SIGNING);
        let pem = ec_pem(&p256, OID_PRIME256V1);
        let der = pem_to_der(&pem).unwrap();
        let (bits, point) = parse_ec_spki(&der).unwrap();
        assert_eq!(bits, 256);
        assert_eq!(point, p256.public_key().as_ref());

        let p384 = generate(&ECDSA_P384_SHA384_FIXED_SIGNING);
        let pem = ec_pem(&p384, OID_SECP384R1);
        let der = pem_to_der(&pem).unwrap();
        let (bits, point) = parse_ec_spki(&der).unwrap();
        assert_eq!(bits, 384);
        assert_eq!(point, p384.public_key().as_ref());
    }

    #[tokio::test]
    async fn inline_ec_pem_verifies_es256_and_es384_fire_tokens() {
        let p256 = generate(&ECDSA_P256_SHA256_FIXED_SIGNING);
        let pem256 = ec_pem(&p256, OID_PRIME256V1);
        let token = mint_jwt(&p256, "ES256", "k256");
        let claims = verify_fire_token(
            &token,
            "agent:test",
            Some(&pem256),
            Some("https://portal.example.test"),
        )
        .await
        .expect("ES256 token accepted");
        assert_eq!(claims["purpose"], "cron_fire");
        assert_eq!(claims["aud"], "agent:test");

        let p384 = generate(&ECDSA_P384_SHA384_FIXED_SIGNING);
        let pem384 = ec_pem(&p384, OID_SECP384R1);
        let token = mint_jwt(&p384, "ES384", "k384");
        assert!(
            verify_fire_token(
                &token,
                "agent:test",
                Some(&pem384),
                Some("https://portal.example.test"),
            )
            .await
            .is_some(),
            "ES384 token accepted"
        );
        // Curve/alg mismatch and unsupported symmetric/none algs fail closed.
        let token = mint_jwt(&p256, "ES256", "k256");
        assert!(
            verify_fire_token(
                &token,
                "agent:test",
                Some(&pem384),
                Some("https://portal.example.test"),
            )
            .await
            .is_none()
        );
        let header = b64url_encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = b64url_encode(br#"{"purpose":"cron_fire"}"#);
        assert!(
            verify_fire_token(
                &format!("{header}.{payload}.AAAA"),
                "agent:test",
                Some(&pem256),
                None,
            )
            .await
            .is_none()
        );
    }
}
