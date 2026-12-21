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
    {
        if let Some(raw) = map.get("prompt").filter(|value| !value.is_null()) {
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
    if !matches!(alg, "RS256" | "RS384" | "RS512") {
        // Asymmetric-only verifier; ES algorithms are not implemented in this bounded port.
        return None;
    }
    let signed = format!("{}.{}", parts[0], parts[1]);
    let message = signed.as_bytes();
    let verified = if key_material.starts_with("http://") || key_material.starts_with("https://") {
        let jwks = fetch_jwks(key_material).await?;
        let keys = jwks.get("keys")?.as_array()?;
        let kid = header.get("kid").and_then(Value::as_str);
        let mut verified = false;
        let mut matched_kid = false;
        for key in keys {
            if let Some(kid) = kid
                && key.get("kid").and_then(Value::as_str) != Some(kid)
            {
                continue;
            }
            matched_kid = true;
            if let Some((n, e)) = jwk_rsa_components(key)
                && verify_rsa(alg, &n, &e, message, &signature_bytes)
            {
                verified = true;
                break;
            }
        }
        if kid.is_some() && !matched_kid {
            false
        } else {
            verified
        }
    } else {
        let der = pem_to_der(key_material)?;
        let (n, e) = parse_rsa_der_n_e(&der)?;
        verify_rsa(alg, &n, &e, message, &signature_bytes)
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
    if let Some(issuer) = issuer {
        if payload.get("iss").and_then(Value::as_str) != Some(issuer) {
            return None;
        }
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
