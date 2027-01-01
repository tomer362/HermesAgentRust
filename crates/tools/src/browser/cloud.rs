//! Cloud browser provider seams: Browserbase, Browser Use and Firecrawl.
//!
//! Mirrors upstream `plugins/browser/{browserbase,browser_use,firecrawl}/provider.py` and
//! `browser/session_cloud.py`'s explicit/auto-detect selection. The REST transport is an
//! injectable [`CloudApi`] trait so hosts and tests can drive session creation/release without
//! network access (`FakeCloudApi` is a deterministic recording double); the production
//! implementation uses the crate's blocking reqwest client.
//!
//! Selection precedence: explicit `browser.cloud_provider` (`browser-use`/`nous`,
//! `browserbase`, `firecrawl`, or `local`/`camofox`/`none` to disable) wins; an absent/empty
//! value auto-detects Browser Use then Browserbase from profile credentials. An unknown explicit
//! provider fails closed with a typed error rather than silently rerouting.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};

use hermes_config::browser::BrowserSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::browser::overrides::DEFAULT_BROWSER_CDP_URL;
use crate::media::profile_env;

const BROWSER_USE_BASE_URL: &str = "https://api.browser-use.com/api/v3";
const BROWSERBASE_BASE_URL: &str = "https://api.browserbase.com";
const FIRECRAWL_BASE_URL: &str = "https://api.firecrawl.dev";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Value>,
    pub timeout_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

impl ApiResponse {
    pub fn ok_json(value: Value) -> Self {
        Self {
            status: 200,
            headers: BTreeMap::new(),
            body: value.to_string(),
        }
    }

    fn json(&self) -> Result<Value, String> {
        serde_json::from_str(&self.body).map_err(|error| {
            format!(
                "cloud browser provider returned invalid JSON (HTTP {}): {error}",
                self.status
            )
        })
    }
}

/// Injectable REST seam for cloud browser providers.
pub trait CloudApi: Send + Sync {
    fn request(&self, request: &ApiRequest) -> Result<ApiResponse, String>;
}

/// Production [`CloudApi`] over blocking reqwest with rustls.
#[derive(Clone, Debug, Default)]
pub struct ReqwestCloudApi;

impl CloudApi for ReqwestCloudApi {
    fn request(&self, request: &ApiRequest) -> Result<ApiResponse, String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(request.timeout_secs.max(1)))
            .build()
            .map_err(|error| format!("could not build cloud browser HTTP client: {error}"))?;
        let method = reqwest::Method::from_bytes(request.method.as_bytes())
            .map_err(|error| format!("invalid cloud browser HTTP method: {error}"))?;
        let mut builder = client.request(method, &request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        if let Some(body) = &request.body {
            builder = builder.json(body);
        }
        let response = builder.send().map_err(|error| {
            format!(
                "cloud browser API connection failed: {}",
                crate::redact::redact_sensitive_text(&error.to_string(), true)
            )
        })?;
        let status = response.status().as_u16();
        let mut headers = BTreeMap::new();
        for (name, value) in response.headers() {
            if let Ok(text) = value.to_str() {
                headers.insert(name.as_str().to_ascii_lowercase(), text.to_owned());
            }
        }
        let body = response.text().unwrap_or_default();
        Ok(ApiResponse {
            status,
            headers,
            body,
        })
    }
}

/// Deterministic in-memory API double. Responses are popped in order (the last one repeats) and
/// every request is recorded for assertions.
pub struct FakeCloudApi {
    responses: Mutex<VecDeque<ApiResponse>>,
    requests: Mutex<Vec<ApiRequest>>,
}

impl FakeCloudApi {
    pub fn new(responses: Vec<ApiResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn requests(&self) -> Vec<ApiRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn next_response(&self) -> Result<ApiResponse, String> {
        let mut queue = self
            .responses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if queue.len() > 1 {
            queue
                .pop_front()
                .ok_or_else(|| "fake cloud API is empty".to_owned())
        } else {
            queue
                .front()
                .cloned()
                .ok_or_else(|| "fake cloud API has no queued response".to_owned())
        }
    }
}

impl CloudApi for FakeCloudApi {
    fn request(&self, request: &ApiRequest) -> Result<ApiResponse, String> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request.clone());
        self.next_response()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudSession {
    pub provider: String,
    pub display_name: String,
    pub session_name: String,
    pub session_id: String,
    pub cdp_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub features: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_call_id: Option<String>,
}

/// Normalize a configured provider key (`nous` routes through Browser Use).
pub fn normalize_cloud_provider(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => String::new(),
        "nous" | "browser_use" | "browseruse" => "browser-use".to_owned(),
        "browserbase" | "bb" => "browserbase".to_owned(),
        "firecrawl" => "firecrawl".to_owned(),
        "local" | "camofox" | "none" => "local".to_owned(),
        other => other.to_owned(),
    }
}

pub fn configured_provider(profile: &Path) -> String {
    let source = crate::profile_config::read_config(profile).unwrap_or_default();
    BrowserSettings::parse(&source)
        .map(|settings| normalize_cloud_provider(&settings.cloud_provider))
        .unwrap_or_default()
}

fn browser_use_key(profile: &Path) -> Option<String> {
    profile_env(profile, "BROWSER_USE_API_KEY")
}

fn browserbase_credentials(profile: &Path) -> Option<(String, String)> {
    let api_key = profile_env(profile, "BROWSERBASE_API_KEY")?;
    let project_id = profile_env(profile, "BROWSERBASE_PROJECT_ID")?;
    Some((api_key, project_id))
}

fn firecrawl_key(profile: &Path) -> Option<String> {
    profile_env(profile, "FIRECRAWL_API_KEY")
}

pub fn provider_available(profile: &Path, provider: &str) -> bool {
    match normalize_cloud_provider(provider).as_str() {
        "browser-use" => browser_use_key(profile).is_some(),
        "browserbase" => browserbase_credentials(profile).is_some(),
        "firecrawl" => firecrawl_key(profile).is_some(),
        _ => false,
    }
}

/// True when session creation would select a cloud provider for `profile` (explicit non-local
/// provider or auto-detected credentials), without making any provider API call.
pub fn provider_configured(profile: &Path) -> bool {
    match configured_provider(profile).as_str() {
        "local" => false,
        "" => {
            provider_available(profile, "browser-use") || provider_available(profile, "browserbase")
        }
        // An unknown explicit provider is still "cloud configured": session creation surfaces its
        // typed error instead of silently routing private URLs to a local sidecar.
        _ => true,
    }
}

/// Rows for `/browser status` / dashboard status payloads.
pub fn provider_status(profile: &Path) -> Vec<Value> {
    ["browser-use", "browserbase", "firecrawl"]
        .into_iter()
        .map(|provider| {
            let display_name = match provider {
                "browser-use" => "Browser Use",
                "browserbase" => "Browserbase",
                _ => "Firecrawl",
            };
            json!({
                "id": provider,
                "display_name": display_name,
                "available": provider_available(profile, provider),
            })
        })
        .collect()
}

fn session_name(task_id: &str) -> String {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let safe_task: String = task_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    format!("hermes_{safe_task}_{}", &suffix[..8])
}

fn headers(api_key: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    map.insert("Content-Type".to_owned(), "application/json".to_owned());
    map.insert("X-Browser-Use-API-Key".to_owned(), api_key.to_owned());
    map
}

fn browser_use_base(profile: &Path) -> String {
    profile_env(profile, "BROWSER_USE_BASE_URL")
        .unwrap_or_else(|| BROWSER_USE_BASE_URL.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

fn browserbase_base(profile: &Path) -> String {
    profile_env(profile, "BROWSERBASE_BASE_URL")
        .unwrap_or_else(|| BROWSERBASE_BASE_URL.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

fn firecrawl_base(profile: &Path) -> String {
    profile_env(profile, "FIRECRAWL_API_URL")
        .unwrap_or_else(|| FIRECRAWL_BASE_URL.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

fn env_flag(profile: &Path, name: &str, default: bool) -> bool {
    match profile_env(profile, name) {
        Some(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        None => default,
    }
}

fn create_browser_use(
    profile: &Path,
    task_id: &str,
    api: &dyn CloudApi,
) -> Result<CloudSession, String> {
    let api_key = browser_use_key(profile).ok_or_else(|| {
        "Browser Use requires a direct BROWSER_USE_API_KEY credential.".to_owned()
    })?;
    let request = ApiRequest {
        method: "POST".to_owned(),
        url: format!("{}/browsers", browser_use_base(profile)),
        headers: headers(&api_key),
        body: Some(json!({})),
        timeout_secs: 30,
    };
    let response = api.request(&request)?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "Failed to create Browser Use session: HTTP {} {}",
            response.status,
            crate::redact::redact_sensitive_text(&response.body, true)
        ));
    }
    let data = response.json()?;
    let id = data
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "Browser Use create response missing id".to_owned())?;
    let cdp_url = data
        .get("cdpUrl")
        .or_else(|| data.get("connectUrl"))
        .and_then(Value::as_str)
        .ok_or_else(|| "Browser Use create response missing cdpUrl".to_owned())?;
    let external_call_id = response
        .headers
        .get("x-external-call-id")
        .cloned()
        .or_else(|| response.headers.get("X-External-Call-Id").cloned());
    Ok(CloudSession {
        provider: "browser-use".to_owned(),
        display_name: "Browser Use".to_owned(),
        session_name: session_name(task_id),
        session_id: id.to_owned(),
        cdp_url: cdp_url.to_owned(),
        expires_at: data
            .get("timeoutAt")
            .and_then(Value::as_str)
            .map(str::to_owned),
        features: json!({"browser_use": true}),
        external_call_id,
    })
}

fn release_browser_use(
    profile: &Path,
    session_id: &str,
    api: &dyn CloudApi,
) -> Result<bool, String> {
    let api_key = browser_use_key(profile).ok_or_else(|| {
        "Browser Use requires a direct BROWSER_USE_API_KEY credential.".to_owned()
    })?;
    let request = ApiRequest {
        method: "PATCH".to_owned(),
        url: format!("{}/browsers/{}", browser_use_base(profile), session_id),
        headers: headers(&api_key),
        body: Some(json!({"action": "stop"})),
        timeout_secs: 10,
    };
    let response = api.request(&request)?;
    Ok(matches!(response.status, 200 | 201 | 204))
}

fn create_browserbase(
    profile: &Path,
    task_id: &str,
    api: &dyn CloudApi,
) -> Result<CloudSession, String> {
    let (api_key, project_id) = browserbase_credentials(profile).ok_or_else(|| {
        "Browserbase requires BROWSERBASE_API_KEY and BROWSERBASE_PROJECT_ID environment variables."
            .to_owned()
    })?;
    let enable_proxies = env_flag(profile, "BROWSERBASE_PROXIES", true);
    let enable_stealth = profile_env(profile, "BROWSERBASE_ADVANCED_STEALTH")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"));
    let enable_keep_alive = env_flag(profile, "BROWSERBASE_KEEP_ALIVE", true);
    let mut session_config = serde_json::Map::new();
    session_config.insert("projectId".to_owned(), json!(project_id));
    if enable_keep_alive {
        session_config.insert("keepAlive".to_owned(), json!(true));
    }
    if let Some(raw_timeout) = profile_env(profile, "BROWSERBASE_SESSION_TIMEOUT")
        && let Ok(parsed) = raw_timeout.trim().parse::<i64>()
        && parsed > 0
    {
        session_config.insert("timeout".to_owned(), json!(parsed));
    }
    if enable_proxies {
        session_config.insert("proxies".to_owned(), json!(true));
    }
    if enable_stealth {
        session_config.insert(
            "browserSettings".to_owned(),
            json!({"advancedStealth": true}),
        );
    }
    let mut req_headers = BTreeMap::new();
    req_headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    req_headers.insert("X-BB-API-Key".to_owned(), api_key.clone());
    let url = format!("{}/v1/sessions", browserbase_base(profile));
    let mut response = api.request(&ApiRequest {
        method: "POST".to_owned(),
        url: url.clone(),
        headers: req_headers.clone(),
        body: Some(Value::Object(session_config.clone())),
        timeout_secs: 30,
    })?;
    let mut dropped: Vec<String> = Vec::new();
    for key in ["keepAlive", "proxies"] {
        if response.status == 402 && session_config.contains_key(key) {
            session_config.remove(key);
            dropped.push(key.to_owned());
            response = api.request(&ApiRequest {
                method: "POST".to_owned(),
                url: url.clone(),
                headers: req_headers.clone(),
                body: Some(Value::Object(session_config.clone())),
                timeout_secs: 30,
            })?;
        }
    }
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "Failed to create Browserbase session: HTTP {} {}",
            response.status,
            crate::redact::redact_sensitive_text(&response.body, true)
        ));
    }
    let data = response.json()?;
    let id = data
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "Browserbase create response missing id".to_owned())?;
    let cdp_url = data
        .get("connectUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| "Browserbase create response missing connectUrl".to_owned())?;
    Ok(CloudSession {
        provider: "browserbase".to_owned(),
        display_name: "Browserbase".to_owned(),
        session_name: session_name(task_id),
        session_id: id.to_owned(),
        cdp_url: cdp_url.to_owned(),
        expires_at: None,
        features: json!({
            "basic_stealth": true,
            "proxies": enable_proxies && !dropped.iter().any(|key| key == "proxies"),
            "advanced_stealth": enable_stealth,
            "keep_alive": enable_keep_alive && !dropped.iter().any(|key| key == "keepAlive"),
            "custom_timeout": session_config.contains_key("timeout"),
        }),
        external_call_id: None,
    })
}

fn release_browserbase(
    profile: &Path,
    session_id: &str,
    api: &dyn CloudApi,
) -> Result<bool, String> {
    let (api_key, project_id) = browserbase_credentials(profile).ok_or_else(|| {
        "Browserbase requires BROWSERBASE_API_KEY and BROWSERBASE_PROJECT_ID environment variables."
            .to_owned()
    })?;
    let mut req_headers = BTreeMap::new();
    req_headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    req_headers.insert("X-BB-API-Key".to_owned(), api_key);
    let response = api.request(&ApiRequest {
        method: "POST".to_owned(),
        url: format!("{}/v1/sessions/{}", browserbase_base(profile), session_id),
        headers: req_headers,
        body: Some(json!({"projectId": project_id, "status": "REQUEST_RELEASE"})),
        timeout_secs: 10,
    })?;
    Ok(matches!(response.status, 200 | 201 | 204))
}

fn create_firecrawl(
    profile: &Path,
    task_id: &str,
    api: &dyn CloudApi,
) -> Result<CloudSession, String> {
    let api_key = firecrawl_key(profile).ok_or_else(|| {
        "FIRECRAWL_API_KEY environment variable is required. Get your key at https://firecrawl.dev"
            .to_owned()
    })?;
    let ttl = profile_env(profile, "FIRECRAWL_BROWSER_TTL")
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(300);
    let mut req_headers = BTreeMap::new();
    req_headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    req_headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
    let response = api.request(&ApiRequest {
        method: "POST".to_owned(),
        url: format!("{}/v2/browser", firecrawl_base(profile)),
        headers: req_headers,
        body: Some(json!({"ttl": ttl})),
        timeout_secs: 30,
    })?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "Failed to create Firecrawl browser session: HTTP {} {}",
            response.status,
            crate::redact::redact_sensitive_text(&response.body, true)
        ));
    }
    let data = response.json()?;
    let id = data
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "Firecrawl create response missing id".to_owned())?;
    let cdp_url = data
        .get("cdpUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| "Firecrawl create response missing cdpUrl".to_owned())?;
    Ok(CloudSession {
        provider: "firecrawl".to_owned(),
        display_name: "Firecrawl".to_owned(),
        session_name: session_name(task_id),
        session_id: id.to_owned(),
        cdp_url: cdp_url.to_owned(),
        expires_at: None,
        features: json!({"firecrawl": true}),
        external_call_id: None,
    })
}

fn release_firecrawl(profile: &Path, session_id: &str, api: &dyn CloudApi) -> Result<bool, String> {
    let api_key = firecrawl_key(profile).ok_or_else(|| {
        "FIRECRAWL_API_KEY environment variable is required. Get your key at https://firecrawl.dev"
            .to_owned()
    })?;
    let mut req_headers = BTreeMap::new();
    req_headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    req_headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
    let response = api.request(&ApiRequest {
        method: "DELETE".to_owned(),
        url: format!("{}/v2/browser/{}", firecrawl_base(profile), session_id),
        headers: req_headers,
        body: None,
        timeout_secs: 10,
    })?;
    Ok(matches!(response.status, 200 | 201 | 204))
}

/// Resolve the provider for `profile` and create a session; `Ok(None)` means local browsing.
pub fn create_session(
    profile: &Path,
    task_id: &str,
    api: &dyn CloudApi,
) -> Result<Option<CloudSession>, String> {
    let configured = configured_provider(profile);
    let provider = match configured.as_str() {
        "local" => return Ok(None),
        "" => {
            if provider_available(profile, "browser-use") {
                "browser-use".to_owned()
            } else if provider_available(profile, "browserbase") {
                "browserbase".to_owned()
            } else {
                return Ok(None);
            }
        }
        other => other.to_owned(),
    };
    match provider.as_str() {
        "browser-use" => create_browser_use(profile, task_id, api).map(Some),
        "browserbase" => create_browserbase(profile, task_id, api).map(Some),
        "firecrawl" => create_firecrawl(profile, task_id, api).map(Some),
        other => Err(format!(
            "browser.cloud_provider: {other:?} is not a registered cloud browser provider (supported: browser-use, browserbase, firecrawl, local)."
        )),
    }
}

/// Release a cloud session for the provider named on the session.
pub fn close_session(
    profile: &Path,
    session: &CloudSession,
    api: &dyn CloudApi,
) -> Result<bool, String> {
    match session.provider.as_str() {
        "browser-use" => release_browser_use(profile, &session.session_id, api),
        "browserbase" => release_browserbase(profile, &session.session_id, api),
        "firecrawl" => release_firecrawl(profile, &session.session_id, api),
        other => Err(format!("unknown cloud browser provider {other:?}")),
    }
}

/// Provider-authoritative expiry as epoch seconds; `None` when absent or malformed.
pub fn session_expiry_timestamp(raw: Option<&str>) -> Option<f64> {
    let normalized = raw?.trim();
    if normalized.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(normalized) {
        return Some(parsed.timestamp() as f64 + f64::from(parsed.timestamp_subsec_nanos()) / 1e9);
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(normalized, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(Utc.from_utc_datetime(&naive).timestamp() as f64);
    }
    None
}

/// Whether a cached session crossed its provider deadline (`session_has_expired`).
pub fn session_has_expired(session: &CloudSession, now: f64) -> bool {
    session_expiry_timestamp(session.expires_at.as_deref()).is_some_and(|expires| now >= expires)
}

/// Per-task cloud browser lifecycle seam (`browser/session_lifecycle.py`): reuses a cached cloud
/// session while live, releases/replaces it once its provider deadline passes, and tears it
/// down on session cleanup. All provider I/O goes through the injectable [`CloudApi`].
#[derive(Default)]
pub struct CloudSessionLifecycle {
    session: Mutex<Option<CloudSession>>,
}

impl CloudSessionLifecycle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current cached session, or `None` when absent/expired (expiry does not release here).
    pub fn current(&self, now: f64) -> Option<CloudSession> {
        let guard = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .filter(|session| !session_has_expired(session, now))
            .cloned()
    }

    /// Ensure a live cloud session for `task_id`. Returns `Ok(None)` for local browsing.
    /// An expired cached session is released best-effort before a fresh one is created; a
    /// cached live session is reused without any API call.
    pub fn ensure(
        &self,
        profile: &Path,
        task_id: &str,
        api: &dyn CloudApi,
        now: f64,
    ) -> Result<Option<CloudSession>, String> {
        let mut guard = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.as_ref() {
            if !session_has_expired(existing, now) {
                return Ok(Some(existing.clone()));
            }
            let expired = guard.take();
            if let Some(expired) = expired {
                let _ = close_session(profile, &expired, api);
            }
        }
        let created = create_session(profile, task_id, api)?;
        *guard = created.clone();
        Ok(created)
    }

    /// Release any cached session for `profile` and clear it. Returns `true` when a session was
    /// released successfully (`close_session` verdict); `Ok(false)` when none was cached.
    pub fn release(&self, profile: &Path, api: &dyn CloudApi) -> Result<bool, String> {
        let session = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        match session {
            Some(session) => close_session(profile, &session, api),
            None => Ok(false),
        }
    }

    /// Retire a cached session (best-effort release) and create a fresh one for `task_id`.
    /// Used when a cached cloud endpoint stops accepting connections (provider-closed session or
    /// rotated signed URL): the stale handle is released before a new session is provisioned.
    /// Returns `Ok(None)` for local browsing.
    pub fn refresh(
        &self,
        profile: &Path,
        task_id: &str,
        api: &dyn CloudApi,
    ) -> Result<Option<CloudSession>, String> {
        let mut guard = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.take() {
            let _ = close_session(profile, &existing, api);
        }
        let created = create_session(profile, task_id, api)?;
        *guard = created.clone();
        Ok(created)
    }

    /// Release only when the cached session has crossed `now`. Returns `Ok(None)` when no
    /// session was cached, `Ok(Some(verdict))` when an expired session was released.
    pub fn expire(
        &self,
        profile: &Path,
        api: &dyn CloudApi,
        now: f64,
    ) -> Result<Option<bool>, String> {
        let expired = {
            let mut guard = self
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.as_ref() {
                Some(session) if session_has_expired(session, now) => guard.take(),
                _ => None,
            }
        };
        match expired {
            Some(session) => close_session(profile, &session, api).map(Some),
            None => Ok(None),
        }
    }

    /// Whether a cached handle exists (even if its provider deadline passed).
    pub fn has_session(&self) -> bool {
        self.session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    /// Drop the cached handle without calling the provider (best-effort recovery path).
    pub fn forget(&self) {
        *self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

/// Default local endpoint for status reporting.
pub fn local_default_endpoint() -> &'static str {
    DEFAULT_BROWSER_CDP_URL
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::overrides::set_live_cdp_override;
    use tempfile::tempdir;

    fn profile(config: &str, env: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let temp = tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("config.yaml"), config).unwrap();
        std::fs::write(profile.join(".env"), env).unwrap();
        (temp, profile)
    }

    #[test]
    fn browserbase_creates_with_paid_feature_fallback_and_releases() {
        let (_temp, profile) = profile(
            "browser:\n  cloud_provider: browserbase\n",
            "BROWSERBASE_API_KEY=bb-key\nBROWSERBASE_PROJECT_ID=proj-1\n",
        );
        let api = FakeCloudApi::new(vec![
            ApiResponse {
                status: 402,
                headers: BTreeMap::new(),
                body: "payment required".to_owned(),
            },
            ApiResponse {
                status: 402,
                headers: BTreeMap::new(),
                body: "payment required".to_owned(),
            },
            ApiResponse::ok_json(
                json!({"id": "sess-1", "connectUrl": "wss://cloud.example/devtools/browser/one"}),
            ),
        ]);
        let session = create_session(&profile, "task-1", &api).unwrap().unwrap();
        assert_eq!(session.provider, "browserbase");
        assert_eq!(session.session_id, "sess-1");
        assert_eq!(session.cdp_url, "wss://cloud.example/devtools/browser/one");
        assert_eq!(session.features["keep_alive"], false);
        assert_eq!(session.features["proxies"], false);
        assert!(session.session_name.starts_with("hermes_task-1_"));
        let requests = api.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].url, "https://api.browserbase.com/v1/sessions");
        assert_eq!(requests[0].headers["X-BB-API-Key"], "bb-key");
        assert_eq!(requests[0].body.as_ref().unwrap()["keepAlive"], true);
        assert_eq!(requests[0].body.as_ref().unwrap()["proxies"], true);
        assert!(
            requests[1]
                .body
                .as_ref()
                .unwrap()
                .get("keepAlive")
                .is_none()
        );
        assert!(requests[2].body.as_ref().unwrap().get("proxies").is_none());

        let release_api = FakeCloudApi::new(vec![ApiResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: "{}".to_owned(),
        }]);
        assert!(close_session(&profile, &session, &release_api).unwrap());
        let requests = release_api.requests();
        assert_eq!(
            requests[0].url,
            "https://api.browserbase.com/v1/sessions/sess-1"
        );
        assert_eq!(
            requests[0].body.as_ref().unwrap()["status"],
            "REQUEST_RELEASE"
        );
    }

    #[test]
    fn browser_use_and_firecrawl_build_expected_requests() {
        let (_temp, bu_profile) = profile(
            "browser:\n  cloud_provider: nous\n",
            "BROWSER_USE_API_KEY=bu-key\n",
        );
        let api = FakeCloudApi::new(vec![ApiResponse::ok_json(
            json!({"id": "bu-1", "cdpUrl": "wss://bu.example/cdp", "timeoutAt": "2026-01-01T00:00:00Z"}),
        )]);
        let session = create_session(&bu_profile, "t", &api).unwrap().unwrap();
        assert_eq!(session.provider, "browser-use");
        assert_eq!(session.expires_at.as_deref(), Some("2026-01-01T00:00:00Z"));
        let request = &api.requests()[0];
        assert_eq!(request.url, "https://api.browser-use.com/api/v3/browsers");
        assert_eq!(request.headers["X-Browser-Use-API-Key"], "bu-key");

        let (_temp, fc_profile) = profile(
            "browser:\n  cloud_provider: firecrawl\n",
            "FIRECRAWL_API_KEY=fc-key\nFIRECRAWL_BROWSER_TTL=120\n",
        );
        let api = FakeCloudApi::new(vec![ApiResponse::ok_json(
            json!({"id": "fc-1", "cdpUrl": "wss://fc.example/cdp"}),
        )]);
        let session = create_session(&fc_profile, "t", &api).unwrap().unwrap();
        assert_eq!(session.provider, "firecrawl");
        let request = &api.requests()[0];
        assert_eq!(request.url, "https://api.firecrawl.dev/v2/browser");
        assert_eq!(request.headers["Authorization"], "Bearer fc-key");
        assert_eq!(request.body.as_ref().unwrap()["ttl"], 120);
    }

    #[test]
    fn selection_auto_detects_and_fails_closed_on_unknown_provider() {
        let (_temp, auto_profile) =
            profile("", "BROWSERBASE_API_KEY=k\nBROWSERBASE_PROJECT_ID=p\n");
        let api = FakeCloudApi::new(vec![ApiResponse::ok_json(
            json!({"id": "s", "connectUrl": "wss://x/y"}),
        )]);
        assert_eq!(
            create_session(&auto_profile, "t", &api)
                .unwrap()
                .unwrap()
                .provider,
            "browserbase"
        );

        let (_temp, local_profile) = profile(
            "browser:\n  cloud_provider: local\n",
            "BROWSER_USE_API_KEY=bu\n",
        );
        assert!(create_session(&local_profile, "t", &api).unwrap().is_none());

        let (_temp, unknown_profile) = profile("browser:\n  cloud_provider: nope\n", "");
        let error = create_session(&unknown_profile, "t", &api).unwrap_err();
        assert!(
            error.contains("not a registered cloud browser provider"),
            "{error}"
        );

        let (_temp, missing) = profile("browser:\n  cloud_provider: browser-use\n", "");
        assert!(
            create_session(&missing, "t", &api)
                .unwrap_err()
                .contains("BROWSER_USE_API_KEY")
        );
    }

    #[test]
    fn live_override_takes_precedence_over_config_and_cloud_is_profile_scoped() {
        let (_temp, profile) = profile(
            "browser:\n  cdp_url: ws://127.0.0.1:9222/devtools/browser/cfg\n",
            "",
        );
        assert_eq!(
            crate::browser::configured_cdp_url(&profile).as_deref(),
            Some("ws://127.0.0.1:9222/devtools/browser/cfg")
        );
        set_live_cdp_override(&profile, Some("ws://127.0.0.1:9333/devtools/browser/live"));
        assert_eq!(
            crate::browser::configured_cdp_url(&profile).as_deref(),
            Some("ws://127.0.0.1:9333/devtools/browser/live")
        );
        set_live_cdp_override(&profile, None);
        assert_eq!(
            crate::browser::configured_cdp_url(&profile).as_deref(),
            Some("ws://127.0.0.1:9222/devtools/browser/cfg")
        );
    }

    #[test]
    fn expiry_timestamps_parse_iso8601_and_reject_malformed() {
        assert_eq!(
            session_expiry_timestamp(Some("2026-01-01T00:00:00Z")),
            Some(1_767_225_600.0)
        );
        assert_eq!(
            session_expiry_timestamp(Some("2026-01-01T00:00:00+00:00")),
            Some(1_767_225_600.0)
        );
        assert_eq!(
            session_expiry_timestamp(Some("2026-01-01T00:00:00")),
            Some(1_767_225_600.0)
        );
        assert_eq!(session_expiry_timestamp(Some("not-a-date")), None);
        assert_eq!(session_expiry_timestamp(None), None);
        let session = CloudSession {
            provider: "browser-use".to_owned(),
            display_name: "Browser Use".to_owned(),
            session_name: "n".to_owned(),
            session_id: "id".to_owned(),
            cdp_url: "wss://x".to_owned(),
            expires_at: Some("2026-01-01T00:00:00Z".to_owned()),
            features: Value::Null,
            external_call_id: None,
        };
        assert!(!session_has_expired(&session, 1_767_225_599.0));
        assert!(session_has_expired(&session, 1_767_225_600.0));
        let malformed = CloudSession {
            expires_at: Some("garbage".to_owned()),
            ..session
        };
        assert!(!session_has_expired(&malformed, 1_767_225_600.0));
    }

    #[test]
    fn cloud_lifecycle_reuses_releases_and_rotates_expired_sessions() {
        let (_temp, profile) = profile(
            "browser:\n  cloud_provider: browser-use\n",
            "BROWSER_USE_API_KEY=bu-key\n",
        );
        let api = FakeCloudApi::new(vec![
            ApiResponse::ok_json(json!({
                "id": "bu-1",
                "cdpUrl": "wss://cloud.example/one",
                "timeoutAt": "2026-01-01T00:00:00Z"
            })),
            ApiResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: "{}".to_owned(),
            },
        ]);
        let lifecycle = CloudSessionLifecycle::new();
        let first = lifecycle
            .ensure(&profile, "task", &api, 1_767_200_000.0)
            .unwrap()
            .unwrap();
        assert_eq!(first.session_id, "bu-1");
        assert_eq!(api.requests().len(), 1);
        // Reuse while live: no additional provider request.
        let again = lifecycle
            .ensure(&profile, "task", &api, 1_767_225_500.0)
            .unwrap()
            .unwrap();
        assert_eq!(again.cdp_url, first.cdp_url);
        assert_eq!(api.requests().len(), 1);
        assert_eq!(
            lifecycle.current(1_767_225_599.0).unwrap().session_id,
            "bu-1"
        );
        assert!(lifecycle.current(1_767_225_600.0).is_none());
        // Not yet expired: expire is a no-op.
        assert_eq!(
            lifecycle.expire(&profile, &api, 1_767_225_599.0).unwrap(),
            None
        );
        assert_eq!(
            lifecycle.expire(&profile, &api, 1_767_225_600.0).unwrap(),
            Some(true)
        );
        let requests = api.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method, "PATCH");
        assert_eq!(
            requests[1].url,
            "https://api.browser-use.com/api/v3/browsers/bu-1"
        );
        assert!(lifecycle.current(1_767_200_000.0).is_none());

        // A fresh ensure after expiry creates a new session (the queued 200 body is now reused
        // for the create response and makes the fake provider fail cleanly; a dedicated queue is
        // used here to assert the rotation path).
        let api = FakeCloudApi::new(vec![
            ApiResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: "{}".to_owned(),
            },
            ApiResponse::ok_json(json!({"id": "bu-2", "cdpUrl": "wss://cloud.example/two"})),
        ]);
        let lifecycle = CloudSessionLifecycle::new();
        let session = CloudSession {
            provider: "browser-use".to_owned(),
            display_name: "Browser Use".to_owned(),
            session_name: "n".to_owned(),
            session_id: "old".to_owned(),
            cdp_url: "wss://cloud.example/old".to_owned(),
            expires_at: Some("2026-01-01T00:00:00Z".to_owned()),
            features: json!({}),
            external_call_id: None,
        };
        *lifecycle.session.lock().unwrap() = Some(session);
        let rotated = lifecycle
            .ensure(&profile, "task", &api, 1_767_225_600.0)
            .unwrap()
            .unwrap();
        assert_eq!(rotated.session_id, "bu-2");
        assert_eq!(api.requests().len(), 2);
        assert_eq!(api.requests()[0].method, "PATCH");
        assert_eq!(api.requests()[1].method, "POST");

        // Manual release calls close_session; a second release reports none cached.
        let release_api = FakeCloudApi::new(vec![ApiResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: "{}".to_owned(),
        }]);
        assert!(lifecycle.release(&profile, &release_api).unwrap());
        assert!(!lifecycle.release(&profile, &release_api).unwrap());
        drop(_temp);
    }

    #[test]
    fn cloud_lifecycle_local_provider_returns_none_and_forget_drops_handle() {
        let (_temp, local_profile) = profile(
            "browser:\n  cloud_provider: local\n",
            "BROWSER_USE_API_KEY=bu\n",
        );
        let api = FakeCloudApi::new(vec![ApiResponse::ok_json(json!({}))]);
        let lifecycle = CloudSessionLifecycle::new();
        assert!(
            lifecycle
                .ensure(&local_profile, "t", &api, 100.0)
                .unwrap()
                .is_none()
        );
        assert!(api.requests().is_empty());
        assert!(!lifecycle.release(&local_profile, &api).unwrap());
        let session = CloudSession {
            provider: "browser-use".to_owned(),
            display_name: "Browser Use".to_owned(),
            session_name: "n".to_owned(),
            session_id: "id".to_owned(),
            cdp_url: "wss://x".to_owned(),
            expires_at: None,
            features: json!({}),
            external_call_id: None,
        };
        *lifecycle.session.lock().unwrap() = Some(session);
        lifecycle.forget();
        assert!(lifecycle.current(100.0).is_none());
    }

    #[test]
    fn cloud_lifecycle_refresh_releases_stale_session_and_creates_replacement() {
        let (_temp, profile) = profile(
            "browser:\n  cloud_provider: browserbase\n",
            "BROWSERBASE_API_KEY=bb-key\nBROWSERBASE_PROJECT_ID=proj-1\n",
        );
        let api = FakeCloudApi::new(vec![
            ApiResponse::ok_json(json!({
                "id": "bb-1",
                "connectUrl": "wss://cloud.example/one"
            })),
            ApiResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: "{}".to_owned(),
            },
            ApiResponse::ok_json(json!({
                "id": "bb-2",
                "connectUrl": "wss://cloud.example/two"
            })),
        ]);
        let lifecycle = CloudSessionLifecycle::new();
        let first = lifecycle
            .ensure(&profile, "task", &api, 100.0)
            .unwrap()
            .unwrap();
        assert_eq!(first.session_id, "bb-1");
        assert!(provider_configured(&profile));
        let refreshed = lifecycle.refresh(&profile, "task", &api).unwrap().unwrap();
        assert_eq!(refreshed.session_id, "bb-2");
        assert_eq!(refreshed.cdp_url, "wss://cloud.example/two");
        let requests = api.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[1].method, "POST");
        assert!(requests[1].url.ends_with("/v1/sessions/bb-1"));
        assert_eq!(requests[2].method, "POST");
        assert!(requests[2].url.ends_with("/v1/sessions"));
        assert_eq!(lifecycle.current(100.0).unwrap().session_id, "bb-2");
        // Refresh without a cached session still creates a fresh one.
        lifecycle.forget();
        let fresh = lifecycle.refresh(&profile, "task", &api).unwrap().unwrap();
        assert_eq!(fresh.session_id, "bb-2");
    }
}
