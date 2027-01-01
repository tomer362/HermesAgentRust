//! Model-facing `x_search` tool: X (Twitter) discovery through xAI's built-in `x_search`
//! Responses API tool.
//!
//! Mirrors upstream `plugins/web/xai/x_search.py` at the pinned commit: the request shape
//! (`/responses` with `tools: [{"type": "x_search", ...}]`), client-side handle/date/reasoning
//! validation, API-key-over-OAuth credential preference, inline `url_citation` extraction,
//! structured HTTP/timeout errors, retry policy and the `degraded` flag when a narrowing filter
//! returned no citations.
//!
//! The API endpoint is injectable in three ways for loopback tests and proxies: a programmatic
//! [`XSearch::with_endpoint`] override, `x_search.base_url` in the profile config, or the
//! `HERMES_XAI_BASE_URL` / `XAI_BASE_URL` environment variables. Non-loopback endpoints must be
//! HTTPS on `x.ai` or a subdomain so an OAuth bearer is never sent off-origin.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{NaiveDate, Utc};
use hermes_config::document as doc;
use serde_json::{Map, Value, json};

use crate::{media, profile_config};

pub const TOOL: &str = "x_search";
pub const DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
pub const DEFAULT_MODEL: &str = "grok-4.5";
pub const DEFAULT_TIMEOUT_SECONDS: i64 = 180;
pub const DEFAULT_RETRIES: i64 = 2;
pub const TIMEOUT_FLOOR_SECONDS: i64 = 30;
pub const REASONING_EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];
pub const MAX_HANDLES: usize = 10;
const MAX_ERROR_BODY_CHARS: usize = 500;

/// Upstream `X_SEARCH_SCHEMA`.
pub fn definition() -> Value {
    json!({
        "name": TOOL,
        "description": "Search X (Twitter) posts, profiles and threads via xAI's built-in X Search. Read-only discovery only: use this for current discussion, reactions, or claims on public X rather than general web pages. Do not use it to post, reply, like, DM, upload media, delete, or inspect the user's authenticated X account — those require a separate authenticated X API surface outside this tool. Available when xAI credentials are configured (SuperGrok OAuth or XAI_API_KEY).",
        "parameters": {
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "What to look up on X."
                },
                "allowed_x_handles": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional list of X handles to include exclusively (max 10)."
                },
                "excluded_x_handles": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional list of X handles to exclude (max 10)."
                },
                "from_date": {
                    "type": "string",
                    "description": "Optional start date in YYYY-MM-DD format."
                },
                "to_date": {
                    "type": "string",
                    "description": "Optional end date in YYYY-MM-DD format."
                },
                "enable_image_understanding": {
                    "type": "boolean",
                    "description": "Whether xAI should analyze images attached to matching X posts.",
                    "default": false
                },
                "enable_video_understanding": {
                    "type": "boolean",
                    "description": "Whether xAI should analyze videos attached to matching X posts.",
                    "default": false
                }
            },
            "required": ["query"]
        }
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SearchSettings {
    model: String,
    reasoning_effort: Option<String>,
    timeout_seconds: i64,
    retries: i64,
    base_url: String,
}

fn int_or(value: Option<&Value>, default: i64, floor: i64) -> i64 {
    let parsed = match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value.trunc() as i64)),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        Some(Value::Bool(flag)) => Some(i64::from(*flag)),
        _ => None,
    };
    parsed.unwrap_or(default).max(floor)
}

fn python_repr(value: &Value) -> String {
    match value {
        Value::String(text) => format!("'{text}'"),
        other => other.to_string(),
    }
}

fn raw_section(profile: &Path) -> Map<String, Value> {
    let source = profile_config::read_config(profile).unwrap_or_default();
    doc::parse_document(&source)
        .ok()
        .and_then(|config| {
            doc::get_path(&config, "x_search")
                .ok()
                .flatten()
                .and_then(Value::as_object)
                .cloned()
        })
        .unwrap_or_default()
}

impl SearchSettings {
    fn load(profile: &Path) -> std::result::Result<Self, String> {
        let section = raw_section(profile);
        let model = section
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .unwrap_or(DEFAULT_MODEL)
            .to_owned();
        let reasoning_effort = match section.get("reasoning_effort") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let raw = match value {
                    Value::String(text) => text.trim().to_ascii_lowercase(),
                    other => other.to_string().trim().to_ascii_lowercase(),
                };
                if raw.is_empty() {
                    None
                } else if REASONING_EFFORTS.contains(&raw.as_str()) {
                    Some(raw)
                } else {
                    return Err(format!(
                        "x_search.reasoning_effort must be one of: {} (got {})",
                        REASONING_EFFORTS.join(", "),
                        python_repr(value)
                    ));
                }
            }
        };
        let timeout_seconds = int_or(
            section.get("timeout_seconds"),
            DEFAULT_TIMEOUT_SECONDS,
            TIMEOUT_FLOOR_SECONDS,
        );
        let retries = int_or(section.get("retries"), DEFAULT_RETRIES, 0);
        let configured_base = section
            .get("base_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let base_url = configured_base.unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
        Ok(Self {
            model,
            reasoning_effort,
            timeout_seconds,
            retries,
            base_url,
        })
    }
}

/// Pin a base URL to HTTPS on `x.ai` / `*.x.ai`, or allow a loopback HTTP(S) endpoint for local
/// tests and proxies. Anything else falls back to the default rather than leaking a bearer.
fn validate_base_url(candidate: &str) -> Option<String> {
    let candidate = candidate.trim().trim_end_matches('/');
    if candidate.is_empty() || candidate.contains('\\') || candidate.contains('@') {
        return None;
    }
    let parsed = reqwest::Url::parse(candidate).ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let loopback = matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "0.0.0.0")
        || host.starts_with("127.");
    let https_xai = parsed.scheme() == "https" && (host == "x.ai" || host.ends_with(".x.ai"));
    let loopback_ok = loopback && matches!(parsed.scheme(), "http" | "https");
    (https_xai || loopback_ok).then(|| candidate.to_owned())
}

/// Locate the profile's `auth.json` (also accepts the global root layout used by tests: caller
/// passes the directory that directly contains `auth.json`).
fn read_auth_store(profile: &Path) -> Option<Value> {
    let path = profile.join("auth.json");
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).ok()
}

fn nonempty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn oauth_bearer(profile: &Path) -> Option<String> {
    let store = read_auth_store(profile)?;
    if let Some(state) = store
        .get("providers")
        .and_then(|providers| providers.get("xai-oauth"))
        && let Some(token) = nonempty_str(
            state
                .get("tokens")
                .and_then(|tokens| tokens.get("access_token")),
        )
    {
        return Some(token);
    }
    let entries = store
        .get("credential_pool")
        .and_then(|pool| pool.get("xai-oauth"))
        .and_then(Value::as_array)?;
    for entry in entries {
        if entry.get("last_status").and_then(Value::as_str) == Some("dead") {
            continue;
        }
        if let Some(token) = nonempty_str(entry.get("access_token")) {
            return Some(token);
        }
    }
    None
}

/// Resolve `(api_key, base_url, source)` with the explicit `XAI_API_KEY` preferred over
/// subscription OAuth (upstream `prefer_api_key=True`).
fn resolve_bearer(
    profile: &Path,
    endpoint_override: Option<&str>,
    configured_base: &str,
) -> std::result::Result<(String, String, String), String> {
    let explicit = media::profile_env(profile, "XAI_API_KEY");
    let (api_key, source) = match explicit {
        Some(key) => (key, "xai"),
        None => match oauth_bearer(profile) {
            Some(token) => (token, "xai-oauth"),
            None => {
                return Err(
                    "No xAI credentials available. Run `hermes auth add xai-oauth` to sign in with your SuperGrok subscription, or set XAI_API_KEY."
                        .to_owned(),
                );
            }
        },
    };
    let env_base = media::profile_env(profile, "HERMES_XAI_BASE_URL")
        .or_else(|| media::profile_env(profile, "XAI_BASE_URL"));
    let base = [
        endpoint_override.map(str::to_owned),
        env_base,
        Some(configured_base.to_owned()),
    ]
    .into_iter()
    .flatten()
    .find_map(|candidate| validate_base_url(&candidate))
    .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
    Ok((api_key, base, source.to_owned()))
}

fn tool_error(message: &str) -> String {
    json!({"error": message}).to_string()
}

fn error_envelope(error: &str, error_type: &str) -> String {
    json!({
        "success": false,
        "provider": "xai",
        "tool": TOOL,
        "error": error,
        "error_type": error_type,
    })
    .to_string()
}

fn normalize_handles(
    value: Option<&Value>,
    field: &str,
) -> std::result::Result<Vec<String>, String> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(format!("{field} must be an array of handles"));
    };
    let mut cleaned = Vec::new();
    for item in items {
        let Some(text) = item.as_str() else {
            return Err(format!("{field} must be an array of handles"));
        };
        let handle = text.trim().trim_start_matches('@').trim();
        if !handle.is_empty() {
            cleaned.push(handle.to_owned());
        }
    }
    if cleaned.len() > MAX_HANDLES {
        return Err(format!("{field} supports at most {MAX_HANDLES} handles"));
    }
    Ok(cleaned)
}

fn parse_iso_date(value: &str, field: &str) -> std::result::Result<Option<NaiveDate>, String> {
    let raw = value.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let shape_ok = raw.len() == 10
        && raw.as_bytes().iter().enumerate().all(|(index, byte)| {
            if matches!(index, 4 | 7) {
                *byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        });
    if !shape_ok {
        return Err(format!("{field} must be YYYY-MM-DD (got {raw:?})"));
    }
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map(Some)
        .map_err(|_| format!("{field} must be YYYY-MM-DD (got {raw:?})"))
}

fn validate_date_range(from_date: &str, to_date: &str) -> std::result::Result<(), String> {
    let parsed_from = parse_iso_date(from_date, "from_date")?;
    let parsed_to = parse_iso_date(to_date, "to_date")?;
    if let (Some(from), Some(to)) = (parsed_from, parsed_to)
        && from > to
    {
        return Err(format!(
            "from_date ({}) must be on or before to_date ({})",
            from.format("%Y-%m-%d"),
            to.format("%Y-%m-%d")
        ));
    }
    let today = Utc::now().date_naive();
    if let Some(from) = parsed_from
        && from > today
    {
        return Err(format!(
            "from_date ({}) is in the future; X Search only indexes past posts (today UTC is {})",
            from.format("%Y-%m-%d"),
            today.format("%Y-%m-%d")
        ));
    }
    Ok(())
}

fn build_tool_def(arguments: &Value) -> std::result::Result<(Value, Vec<String>), String> {
    let allowed = normalize_handles(arguments.get("allowed_x_handles"), "allowed_x_handles")?;
    let excluded = normalize_handles(arguments.get("excluded_x_handles"), "excluded_x_handles")?;
    if !allowed.is_empty() && !excluded.is_empty() {
        return Err("allowed_x_handles and excluded_x_handles cannot be used together".to_owned());
    }
    let from_date = arguments
        .get("from_date")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let to_date = arguments
        .get("to_date")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    validate_date_range(&from_date, &to_date)?;

    let mut tool_def = Map::new();
    tool_def.insert("type".to_owned(), Value::String("x_search".to_owned()));
    let mut active = Vec::new();
    if !allowed.is_empty() {
        tool_def.insert(
            "allowed_x_handles".to_owned(),
            Value::Array(allowed.into_iter().map(Value::String).collect()),
        );
        active.push("allowed_x_handles".to_owned());
    }
    if !excluded.is_empty() {
        tool_def.insert(
            "excluded_x_handles".to_owned(),
            Value::Array(excluded.into_iter().map(Value::String).collect()),
        );
        active.push("excluded_x_handles".to_owned());
    }
    if !from_date.trim().is_empty() {
        tool_def.insert(
            "from_date".to_owned(),
            Value::String(from_date.trim().to_owned()),
        );
        active.push("from_date".to_owned());
    }
    if !to_date.trim().is_empty() {
        tool_def.insert(
            "to_date".to_owned(),
            Value::String(to_date.trim().to_owned()),
        );
        active.push("to_date".to_owned());
    }
    if arguments
        .get("enable_image_understanding")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        tool_def.insert("enable_image_understanding".to_owned(), Value::Bool(true));
    }
    if arguments
        .get("enable_video_understanding")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        tool_def.insert("enable_video_understanding".to_owned(), Value::Bool(true));
    }
    Ok((Value::Object(tool_def), active))
}

fn message_contents(payload: &Value) -> Vec<&Map<String, Value>> {
    let mut contents = Vec::new();
    let Some(items) = payload.get("output").and_then(Value::as_array) else {
        return contents;
    };
    for item in items.iter().filter_map(Value::as_object) {
        if item.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(parts) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in parts.iter().filter_map(Value::as_object) {
            contents.push(part);
        }
    }
    contents
}

fn extract_response_text(payload: &Value) -> String {
    if let Some(text) = payload
        .get("output_text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return text.to_owned();
    }
    let parts: Vec<String> = message_contents(payload)
        .into_iter()
        .filter(|content| {
            matches!(
                content.get("type").and_then(Value::as_str),
                Some("output_text" | "text")
            )
        })
        .filter_map(|content| content.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .collect();
    parts.join("\n\n").trim().to_owned()
}

fn extract_inline_citations(payload: &Value) -> Vec<Value> {
    let mut citations = Vec::new();
    for content in message_contents(payload) {
        let Some(annotations) = content.get("annotations").and_then(Value::as_array) else {
            continue;
        };
        for annotation in annotations.iter().filter_map(Value::as_object) {
            if annotation.get("type").and_then(Value::as_str) != Some("url_citation") {
                continue;
            }
            citations.push(json!({
                "url": annotation.get("url").and_then(Value::as_str).unwrap_or(""),
                "title": annotation.get("title").and_then(Value::as_str).unwrap_or(""),
                "start_index": annotation.get("start_index").cloned().unwrap_or(Value::Null),
                "end_index": annotation.get("end_index").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    citations
}

fn http_error_message(body_text: &str) -> String {
    if let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(body_text) {
        let code = payload
            .get("code")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let message = payload
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| Value::Object(payload.clone()).to_string());
        if !code.is_empty() && !message.contains(code) {
            return format!("{code}: {message}");
        }
        if !message.is_empty() {
            return message;
        }
    }
    let trimmed = body_text.trim();
    if trimmed.is_empty() {
        "upstream returned an error without a body".to_owned()
    } else {
        trimmed.chars().take(MAX_ERROR_BODY_CHARS).collect()
    }
}

/// The `x_search` tool; settings and credentials come from the profile on each call.
pub struct XSearch {
    profile: PathBuf,
    endpoint: Option<String>,
    retry_delay: Option<Duration>,
}

impl XSearch {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            endpoint: None,
            retry_delay: None,
        }
    }

    /// Inject an API base URL (e.g. a loopback fake server in tests).
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    /// Override the retry backoff (tests set a short delay).
    pub fn with_retry_delay(mut self, delay: Duration) -> Self {
        self.retry_delay = Some(delay);
        self
    }

    /// Cheap offline credential probe (`tools/toolsets.py::_xai_credentials_present`): an
    /// already-stored OAuth bearer or `XAI_API_KEY` resolves without network I/O.
    pub fn credentials_present(profile: &Path) -> bool {
        resolve_bearer(profile, None, DEFAULT_BASE_URL).is_ok()
    }

    /// Upstream `check_x_search_requirements`: a usable xAI credential resolves.
    pub fn available(profile: &Path) -> bool {
        let settings = SearchSettings::load(profile).unwrap_or_else(|_| SearchSettings {
            model: DEFAULT_MODEL.to_owned(),
            reasoning_effort: None,
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            retries: DEFAULT_RETRIES,
            base_url: DEFAULT_BASE_URL.to_owned(),
        });
        resolve_bearer(profile, None, &settings.base_url).is_ok()
    }

    pub fn definition(&self) -> Value {
        definition()
    }

    pub async fn invoke(&self, arguments: &Value) -> String {
        let query = arguments
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if query.is_empty() {
            return tool_error("query is required for x_search");
        }
        let settings = match SearchSettings::load(&self.profile) {
            Ok(settings) => settings,
            Err(error) => return tool_error(&error),
        };
        let (api_key, base_url, source) =
            match resolve_bearer(&self.profile, self.endpoint.as_deref(), &settings.base_url) {
                Ok(credentials) => credentials,
                Err(error) => return tool_error(&error),
            };
        let (tool_def, active_filters) = match build_tool_def(arguments) {
            Ok(built) => built,
            Err(error) => return tool_error(&error),
        };
        if let Some(effort) = settings.reasoning_effort.as_deref()
            && !REASONING_EFFORTS.contains(&effort)
        {
            return tool_error(&format!(
                "x_search.reasoning_effort must be one of: {} (got '{effort}')",
                REASONING_EFFORTS.join(", ")
            ));
        }

        let mut payload = Map::new();
        payload.insert("model".to_owned(), Value::String(settings.model.clone()));
        payload.insert(
            "input".to_owned(),
            json!([{"role": "user", "content": query}]),
        );
        payload.insert("tools".to_owned(), json!([tool_def]));
        payload.insert("store".to_owned(), Value::Bool(false));
        if let Some(effort) = settings.reasoning_effort.as_deref() {
            payload.insert("reasoning".to_owned(), json!({"effort": effort}));
        }

        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(settings.timeout_seconds.max(1) as u64))
            .build()
        {
            Ok(client) => client,
            Err(error) => return error_envelope(&error.to_string(), "Error"),
        };
        let url = format!("{}/responses", base_url.trim_end_matches('/'));
        let user_agent = format!("Hermes-Agent/{}", env!("CARGO_PKG_VERSION"));
        let max_retries = settings.retries.max(0);
        let mut last_failure: Option<String> = None;

        for attempt in 0..=max_retries {
            let response = client
                .post(&url)
                .header("Authorization", format!("Bearer {api_key}"))
                .header("Content-Type", "application/json")
                .header("User-Agent", &user_agent)
                .json(&Value::Object(payload.clone()))
                .send()
                .await;
            match response {
                Ok(response) => {
                    let status = response.status();
                    let body = response.text().await.unwrap_or_default();
                    if status.is_success() {
                        let data: Value = match serde_json::from_str(&body) {
                            Ok(data) => data,
                            Err(error) => {
                                return error_envelope(
                                    &format!("xAI returned an invalid JSON response: {error}"),
                                    "ValueError",
                                );
                            }
                        };
                        return success_envelope(
                            &data,
                            source,
                            &settings.model,
                            query,
                            &active_filters,
                        );
                    }
                    let message = http_error_message(&body);
                    if status.is_server_error() && attempt < max_retries {
                        last_failure = Some(message);
                        sleep_retry(self.retry_delay, attempt).await;
                        continue;
                    }
                    return error_envelope(&message, "HTTPError");
                }
                Err(error) => {
                    if error.is_timeout() {
                        if attempt < max_retries {
                            last_failure = Some("timeout".to_owned());
                            sleep_retry(self.retry_delay, attempt).await;
                            continue;
                        }
                        return error_envelope(
                            &format!(
                                "xAI x_search timed out after {} seconds",
                                settings.timeout_seconds
                            ),
                            "ReadTimeout",
                        );
                    }
                    if (error.is_connect() || error.is_request()) && attempt < max_retries {
                        last_failure = Some(error.to_string());
                        sleep_retry(self.retry_delay, attempt).await;
                        continue;
                    }
                    if error.is_connect() || error.is_request() {
                        return error_envelope(&error.to_string(), "ConnectionError");
                    }
                    return error_envelope(&error.to_string(), "Error");
                }
            }
        }
        error_envelope(
            last_failure
                .as_deref()
                .unwrap_or("x_search request did not return a response"),
            "HTTPError",
        )
    }
}

async fn sleep_retry(delay: Option<Duration>, attempt: i64) {
    let duration = delay.unwrap_or_else(|| {
        let millis = ((attempt + 1) as u64 * 1500).min(5000);
        Duration::from_millis(millis)
    });
    if !duration.is_zero() {
        tokio::time::sleep(duration).await;
    }
}

fn success_envelope(
    data: &Value,
    source: String,
    model: &str,
    query: &str,
    active_filters: &[String],
) -> String {
    let citations: Vec<Value> = data
        .get("citations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let inline_citations = extract_inline_citations(data);
    let degraded =
        !active_filters.is_empty() && citations.is_empty() && inline_citations.is_empty();
    let degraded_reason = degraded.then(|| {
        format!(
            "no citations returned despite filters: {}",
            active_filters.join(", ")
        )
    });
    json!({
        "success": true,
        "provider": "xai",
        "credential_source": source,
        "tool": TOOL,
        "model": model,
        "query": query,
        "answer": extract_response_text(data),
        "citations": citations,
        "inline_citations": inline_citations,
        "degraded": degraded,
        "degraded_reason": degraded_reason,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_validation_matches_upstream_shape_and_range() {
        assert!(validate_date_range("", "").is_ok());
        assert!(validate_date_range("2024-02-29", "2024-03-01").is_ok());
        assert!(validate_date_range("2024-03-01", "2024-03-01").is_ok());
        let error = validate_date_range("2024-3-1", "").unwrap_err();
        assert!(error.contains("from_date must be YYYY-MM-DD"), "{error}");
        let error = validate_date_range("2024-03-02", "2024-03-01").unwrap_err();
        assert!(error.contains("must be on or before"), "{error}");
        let future = (Utc::now().date_naive() + chrono::Days::new(2))
            .format("%Y-%m-%d")
            .to_string();
        let error = validate_date_range(&future, "").unwrap_err();
        assert!(error.contains("is in the future"), "{error}");
    }

    #[test]
    fn handles_are_normalized_capped_and_mutually_exclusive() {
        let built = build_tool_def(&json!({
            "query": "x",
            "allowed_x_handles": [" @xai ", "grok", "", "@"],
            "from_date": "2024-01-01",
            "to_date": "2024-01-02",
            "enable_image_understanding": true
        }))
        .unwrap();
        assert_eq!(built.0["allowed_x_handles"], json!(["xai", "grok"]));
        assert_eq!(built.0["from_date"], "2024-01-01");
        assert_eq!(built.0["enable_image_understanding"], true);
        assert!(built.0.get("excluded_x_handles").is_none());
        assert_eq!(built.1, ["allowed_x_handles", "from_date", "to_date"]);
        let error = build_tool_def(&json!({
            "allowed_x_handles": ["a"],
            "excluded_x_handles": ["b"]
        }))
        .unwrap_err();
        assert!(error.contains("cannot be used together"), "{error}");
        let many: Vec<String> = (0..11).map(|n| format!("h{n}")).collect();
        let error = build_tool_def(&json!({"allowed_x_handles": many})).unwrap_err();
        assert!(error.contains("at most 10 handles"), "{error}");
    }

    #[test]
    fn endpoint_validation_keeps_bearers_on_origin_or_loopback() {
        assert_eq!(
            validate_base_url("https://api.x.ai/v1/"),
            Some("https://api.x.ai/v1".to_owned())
        );
        assert_eq!(
            validate_base_url("http://127.0.0.1:8080"),
            Some("http://127.0.0.1:8080".to_owned())
        );
        assert_eq!(validate_base_url("http://evil.example/v1"), None);
        assert_eq!(validate_base_url("https://x.ai.evil.example"), None);
        assert_eq!(validate_base_url("https://user@api.x.ai/v1"), None);
    }

    #[test]
    fn extracts_text_and_inline_citations() {
        let payload = json!({
            "output": [{"type": "message", "content": [{
                "type": "output_text",
                "text": "xAI posted an update on X.",
                "annotations": [{
                    "type": "url_citation",
                    "url": "https://x.com/xai/status/123",
                    "title": "xAI update",
                    "start_index": 0,
                    "end_index": 3
                }]
            }]}]
        });
        assert_eq!(
            extract_response_text(&payload),
            "xAI posted an update on X."
        );
        let citations = extract_inline_citations(&payload);
        assert_eq!(citations.len(), 1);
        assert_eq!(citations[0]["url"], "https://x.com/xai/status/123");
        assert_eq!(citations[0]["start_index"], 0);
    }

    #[test]
    fn settings_validate_reasoning_effort_and_floors() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        std::fs::write(
            profile.join("config.yaml"),
            "x_search:\n  model: custom-model\n  reasoning_effort: high\n  timeout_seconds: 5\n  retries: -2\n",
        )
        .unwrap();
        let settings = SearchSettings::load(profile).unwrap();
        assert_eq!(settings.model, "custom-model");
        assert_eq!(settings.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(settings.timeout_seconds, 30);
        assert_eq!(settings.retries, 0);

        std::fs::write(
            profile.join("config.yaml"),
            "x_search:\n  reasoning_effort: extreme\n",
        )
        .unwrap();
        let error = SearchSettings::load(profile).unwrap_err();
        assert!(
            error.contains("must be one of: low, medium, high, xhigh"),
            "{error}"
        );
    }
}
