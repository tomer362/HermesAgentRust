//! Bounded browser tool surface: `browser_cdp`, `browser_exec`, `browser_dialog` and
//! `browser_vault` over a real loopback CDP WebSocket client (`cdp`).
//!
//! This slice drives an operator-configured CDP endpoint (ws:// or wss://, with HTTP CONNECT
//! proxy support), with fail-closed URL/SSRF, origin, credential and dialog policy guards plus
//! timeouts and cancellation. Bounded seams cover local Chromium/Lightpanda launch + lifecycle
//! (`launch`), injectable cloud provider APIs (`cloud`), live `/browser connect` overrides
//! (`overrides`), and the `browser_exec` helper parser/expression/session/screenshot harness
//! (`harness`), the real-profile launch/close/export-signins lifecycle
//! (`real_profile_lifecycle`), session-layer real-profile launch with fresh-browser fallback
//! (`session_launch`), real-profile saved-login metadata + autofill resolution
//! (`real_profile` / `real_profile_logins`) and online-backup snapshots. Lightpanda help probing
//! and orphan reaping live in `lightpanda`; cloud session connect retries, hybrid local sidecar
//! routing and doctor DevToolsActivePort harvesting are wired through the session layer. Upstream's
//! packaged browser auto-install, general consent-off fresh Chromium auto-launch, `/browser connect`
//! local debug launch, Browser Use Python daemon and OAuth/keychain vaults remain unported.

pub mod cdp;
pub mod cloud;
pub mod frames;
pub mod harness;
pub mod holders;
pub mod launch;
pub mod lightpanda;
pub mod overrides;
pub mod policy;
pub mod real_profile;
pub mod real_profile_lifecycle;
pub mod real_profile_logins;
pub mod session_launch;
pub mod vault;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_config::browser::BrowserSettings;
use hermes_config::vault::backends::VaultRuntime;
use hermes_config::web::PrivateUrlPolicy;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::browser::cdp::{CdpClient, redact_cdp_result, redact_cdp_url};
use crate::browser::harness::{
    Arg, number_arg, parse_args_with_vars, parse_call, prepare_screenshot, string_arg,
};
use crate::browser::policy::PolicyContext;
use crate::browser::vault::{
    UnavailableVaultPrompts, VaultPromptSurface, handle_vault_with_runtime_and_prompts,
    human_lease_discarded_value, human_lease_refusal_value,
};
use crate::redact::redact_sensitive_text;

pub const BROWSER_CDP_TOOL: &str = "browser_cdp";
pub const BROWSER_EXEC_TOOL: &str = "browser_exec";
pub const BROWSER_DIALOG_TOOL: &str = "browser_dialog";
pub const BROWSER_VAULT_TOOL: &str = "browser_vault";
pub const CDP_DOCS_URL: &str = "https://chromedevtools.github.io/devtools-protocol/";

const MAX_TIMEOUT_SECS: f64 = 300.0;
const MAX_EXEC_OUTPUT: usize = 100_000;

pub fn cdp_definition() -> Value {
    json!({
        "name": BROWSER_CDP_TOOL,
        "description": concat!(
            "Send a raw Chrome DevTools Protocol (CDP) command to a configured CDP endpoint ",
            "(BROWSER_CDP_URL or browser.cdp_url). Escape hatch for tab, page, network and runtime ",
            "operations the dedicated browser tools do not cover. Private/internal and cloud-metadata ",
            "targets are blocked unless browser.allow_private_urls is enabled (metadata is always refused). ",
            "Common patterns: Target.getTargets, Page.navigate with target_id, Runtime.evaluate, ",
            "Page.captureScreenshot, Network.setBlockedURLs. Each stateless call attaches a fresh session."
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "method": {"type": "string", "description": "CDP method name, e.g. 'Target.getTargets', 'Runtime.evaluate', 'Page.navigate'."},
                "params": {"type": "object", "properties": {}, "additionalProperties": true, "description": "Method-specific parameters as a JSON object."},
                "target_id": {"type": "string", "description": "Optional page/tab target id from Target.getTargets for page-level methods."},
                "frame_id": {"type": "string", "description": "Optional OOPIF frame target id; routed as a target attachment in this bounded slice."},
                "timeout": {"type": "number", "default": 30, "description": "Timeout in seconds (max 300).", "maximum": 300}
            },
            "required": ["method"]
        }
    })
}

pub fn exec_definition() -> Value {
    json!({
        "name": BROWSER_EXEC_TOOL,
        "description": concat!(
            "Drive the configured CDP browser with a bounded helper script (one helper call per line). ",
            "Available helpers: new_tab(url), goto_url(url), wait_for_load(), page_info(), js(expr), ",
            "fill_input(selector, text), click_at_xy(x, y), capture_screenshot(), cdp('Domain.method', key=value), ",
            "and print(...) to return values. Example: new_tab(\"https://example.com\")\\nprint(page_info()). ",
            "The browser session persists across calls; Python variables do not. URLs are screened by the ",
            "browser SSRF/credential/website policy before any navigation."
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "code": {"type": "string", "description": "Bounded helper script using the pre-imported helpers."},
                "session": {"type": "string", "description": "Optional isolated browser session name (1-64 letters, digits, dashes, underscores)."},
                "timeout_s": {"type": "integer", "default": 300, "description": "Max seconds to wait for the script to finish.", "maximum": 1800}
            },
            "required": ["code"]
        }
    })
}

pub fn dialog_definition() -> Value {
    json!({
        "name": BROWSER_DIALOG_TOOL,
        "description": concat!(
            "Accept or dismiss a native JS dialog (alert/confirm/prompt) captured by the CDP supervisor. ",
            "Pass action='accept' or 'dismiss'; prompt_text supplies the response for prompt() dialogs. ",
            "When several dialogs are queued, pass dialog_id from the candidate ids reported by the error."
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["accept", "dismiss"], "description": "Accept/OK or dismiss/Cancel the dialog."},
                "prompt_text": {"type": "string", "description": "Response string for a prompt() dialog. Ignored for other types.", "default": ""},
                "dialog_id": {"type": "string", "description": "Specific queued dialog id when multiple dialogs are pending."}
            },
            "required": ["action"]
        }
    })
}

pub fn vault_definition() -> Value {
    json!({
        "name": BROWSER_VAULT_TOOL,
        "description": concat!(
            "Fill saved logins, 2FA codes, cards and addresses on the CURRENT browser page without ",
            "exposing secrets to the conversation. Actions: list (handles and metadata; never ",
            "passwords; locked password managers appear under `locked`), fill (handle; refused unless ",
            "the page origin exactly matches the item's bound origin; card fills require explicit user ",
            "confirmation; an enabled external manager prompts for unlock when a prompt surface is ",
            "available), save_login / enter_code / unlock. Never type, ask for or repeat a password yourself."
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "fill", "save_login", "enter_code", "unlock"]},
                "handle": {"type": "string", "description": "fill / enter_code: opaque handle from list."},
                "backend": {"type": "string", "enum": ["onepassword", "bitwarden"], "description": "unlock only."},
                "label": {"type": "string", "description": "save_login only: short site label."},
                "target": {"type": "string", "enum": ["browser", "preview"], "description": "Page target (only browser is ported)."}
            },
            "required": ["action"]
        }
    })
}

/// Whether a configured CDP override exists without doing network I/O.
pub fn configured_cdp_url(profile: &Path) -> Option<String> {
    if let Some(value) = overrides::live_cdp_override(profile) {
        return Some(value);
    }
    if let Some(value) = crate::media::profile_env(profile, "BROWSER_CDP_URL") {
        return Some(value);
    }
    let source = crate::profile_config::read_config(profile).unwrap_or_default();
    let settings = BrowserSettings::parse(&source).unwrap_or_default();
    let value = settings.cdp_url.trim().to_owned();
    (!value.is_empty()).then_some(value)
}

/// Normalize + probe a CDP endpoint and publish it as the profile's live override.
/// Precedence: a full `/devtools/browser/` endpoint is kept; origins resolve via `/json/version`.
pub async fn connect_live_endpoint(profile: &Path, raw_url: &str) -> Result<String, String> {
    let (normalized, _port) = overrides::normalize_cdp_url(raw_url)?;
    let probe = overrides::connectable_cdp_url(&normalized)?;
    let resolved = resolve_endpoint(&probe).await?;
    let effective = if normalized.contains("/devtools/browser/") {
        normalized
    } else {
        resolved
    };
    overrides::set_live_cdp_override(profile, Some(&effective));
    Ok(effective)
}

/// Clear the profile's live `/browser connect` override.
pub fn disconnect_live_endpoint(profile: &Path) {
    let _ = overrides::set_live_cdp_override(profile, None);
}

/// Status snapshot shared by `hermes browser status`, `/browser status` and the dashboard route.
pub fn status_snapshot(profile: &Path) -> Value {
    let source = crate::profile_config::read_config(profile).unwrap_or_default();
    let settings = BrowserSettings::parse(&source).unwrap_or_default();
    let live = overrides::live_cdp_override(profile);
    let env_url = crate::media::profile_env(profile, "BROWSER_CDP_URL");
    let configured = configured_cdp_url(profile);
    let source_name = if live.is_some() {
        "live_connect"
    } else if env_url.is_some() {
        "env"
    } else if !settings.cdp_url.trim().is_empty() {
        "config"
    } else {
        "none"
    };
    json!({
        "connected": live.is_some(),
        "live": live,
        "generation": overrides::live_cdp_generation(profile),
        "configured_url": configured,
        "source": source_name,
        "env_url": env_url,
        "config_url": settings.cdp_url,
        "engine": settings.engine,
        "headed": settings.headed,
        "cloud_provider": cloud::configured_provider(profile),
        "cloud_providers": cloud::provider_status(profile),
        "launch_records": launch::list_launch_records(profile),
        "default_url": overrides::DEFAULT_BROWSER_CDP_URL,
        "real_profile": {
            "consent": settings.use_real_profile,
            "autoclose": settings.real_profile_autoclose,
            "pin": settings.real_profile_pin,
            "store": real_profile::real_profile_status(profile, None),
        },
    })
}

pub fn cdp_available(profile: &Path) -> bool {
    configured_cdp_url(profile).is_some()
}

pub fn vault_available(profile: &Path) -> bool {
    configured_cdp_url(profile).is_some() || vault::VaultStore::new(profile).store_path().exists()
}

#[derive(Clone)]
struct Runtime {
    profile: PathBuf,
    settings: BrowserSettings,
    policy: PolicyContext,
    cloud_api: Arc<dyn cloud::CloudApi>,
    cloud_lifecycle: Arc<cloud::CloudSessionLifecycle>,
}

impl Runtime {
    fn load(
        profile: &Path,
        cloud_api: Arc<dyn cloud::CloudApi>,
        cloud_lifecycle: Arc<cloud::CloudSessionLifecycle>,
    ) -> Self {
        let source = crate::profile_config::read_config(profile).unwrap_or_default();
        let settings = BrowserSettings::parse(&source).unwrap_or_default();
        let mut allow_private = settings.allow_private_urls;
        let private = PrivateUrlPolicy::parse(&source);
        allow_private |= private.allow_private;
        if let Some(env) = crate::media::profile_env(profile, "HERMES_ALLOW_PRIVATE_URLS") {
            let lower = env.to_ascii_lowercase();
            if matches!(lower.as_str(), "1" | "true" | "yes" | "on") {
                allow_private = true;
            } else if matches!(lower.as_str(), "0" | "false" | "no" | "off") {
                allow_private = false;
            }
        }
        let website = crate::web::policy::Policy::load(profile);
        Self {
            profile: profile.to_owned(),
            settings,
            policy: PolicyContext {
                allow_private,
                website,
            },
            cloud_api,
            cloud_lifecycle,
        }
    }

    fn timeout(&self) -> Duration {
        // Keep per-call defaults bounded; explicit tool timeouts clamp to 300s.
        Duration::from_secs(self.settings.command_timeout.clamp(5, 300) as u64)
    }

    async fn cloud_endpoint(&self, task_id: Option<&str>) -> Result<Option<String>, String> {
        let profile = self.profile.clone();
        let task = task_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("browser")
            .to_owned();
        let api = Arc::clone(&self.cloud_api);
        let lifecycle = Arc::clone(&self.cloud_lifecycle);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0);
        let ensured = tokio::task::spawn_blocking(move || {
            lifecycle.ensure(&profile, &task, api.as_ref(), now)
        })
        .await
        .map_err(|error| format!("cloud browser session task failed: {error}"))?;
        Ok(ensured?.map(|session| session.cdp_url))
    }

    async fn endpoint(&self, task_id: Option<&str>) -> Result<String, String> {
        let raw = configured_cdp_url(&self.profile).unwrap_or_default();
        if !raw.trim().is_empty() {
            return resolve_endpoint(&raw).await;
        }
        self.cloud_endpoint(task_id)
            .await?
            .ok_or_else(no_endpoint_error)
    }
}

struct ResolvedSessionEndpoint {
    url: String,
    cloud: bool,
}

fn no_endpoint_error() -> String {
    "No CDP endpoint is available. Run `/browser connect` to attach a running Chromium-family browser, or set `browser.cdp_url` / `BROWSER_CDP_URL`."
        .to_owned()
}

/// Normalize a configured CDP endpoint: full ws URLs pass through; HTTP discovery roots and bare
/// `ws://host:port` roots resolve through `/json/version`.
pub async fn resolve_endpoint(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("No CDP endpoint is configured".to_owned());
    }
    let lower = raw.to_ascii_lowercase();
    if lower.contains("/devtools/browser/") {
        if !cdp::is_supported_ws_url(raw) {
            return Err(format!(
                "CDP endpoint is not a supported ws:// or wss:// URL: {}",
                redact_cdp_url(raw)
            ));
        }
        return Ok(raw.to_owned());
    }
    let (discovery_base, was_ws) = if lower.starts_with("ws://") || lower.starts_with("wss://") {
        let secure = lower.starts_with("wss://");
        let prefix_len = if secure {
            "wss://".len()
        } else {
            "ws://".len()
        };
        let after = &raw[prefix_len..];
        let scheme = if secure { "https" } else { "http" };
        if let Some((authority, path)) = after.split_once('/') {
            if !path.is_empty() && !path.starts_with("/json/version") {
                return Ok(raw.to_owned());
            }
            (format!("{scheme}://{authority}"), true)
        } else {
            (format!("{scheme}://{after}"), true)
        }
    } else if lower.starts_with("http://") || lower.starts_with("https://") {
        (raw.trim_end_matches('/').to_owned(), false)
    } else {
        return Err(format!(
            "CDP endpoint is not a WebSocket/HTTP URL: {}",
            redact_cdp_url(raw)
        ));
    };
    let version_url = if discovery_base.ends_with("/json/version") {
        discovery_base
    } else {
        format!("{discovery_base}/json/version")
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| format!("Could not build CDP discovery client: {error}"))?;
    let response = client.get(&version_url).send().await.map_err(|error| {
        redact_cdp_url(&format!(
            "Failed to resolve CDP endpoint {} via {}: {error}",
            redact_cdp_url(raw),
            redact_cdp_url(&version_url)
        ))
    })?;
    if !response.status().is_success() {
        return Err(format!(
            "CDP discovery at {} returned HTTP {}",
            redact_cdp_url(&version_url),
            response.status()
        ));
    }
    let payload: Value = response
        .json()
        .await
        .map_err(|error| format!("CDP discovery returned invalid JSON: {error}"))?;
    if let Some(ws_url) = payload.get("webSocketDebuggerUrl").and_then(Value::as_str) {
        if !cdp::is_supported_ws_url(ws_url) {
            return Err(format!(
                "CDP discovery returned an unsupported endpoint: {}",
                redact_cdp_url(ws_url)
            ));
        }
        return Ok(ws_url.to_owned());
    }
    if was_ws {
        Ok(raw.to_owned())
    } else {
        Err(format!(
            "CDP discovery at {} did not return webSocketDebuggerUrl",
            redact_cdp_url(&version_url)
        ))
    }
}

fn clamp_timeout(value: Option<&Value>, default: f64) -> Duration {
    let parsed = value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .unwrap_or(default);
    Duration::from_secs_f64(parsed.clamp(1.0, MAX_TIMEOUT_SECS))
}

fn bounded_redact(text: &str) -> String {
    let redacted = redact_sensitive_text(text, true);
    if redacted.chars().count() <= 4096 {
        redacted
    } else {
        let head: String = redacted.chars().take(4096).collect();
        format!("{head}… [truncated]")
    }
}

fn error_json(message: &str, extra: Value) -> String {
    let mut value = json!({"success": false, "error": bounded_redact(message)});
    if let Value::Object(extra) = extra {
        for (key, item) in extra {
            value[key] = item;
        }
    }
    value.to_string()
}

#[derive(Clone, Debug)]
struct PendingDialog {
    id: String,
    kind: String,
    message: String,
    default_prompt: String,
    session_id: Option<String>,
    frame_id: Option<String>,
    opened_at: Instant,
    opened_wall: f64,
}

/// A closed dialog kept in the supervisor's `recent_dialogs` ring buffer (upstream
/// `DialogRecord`): lets agents observe dialogs answered by auto policy, a timeout watchdog
/// or a remote auto-dismiss backend.
#[derive(Clone, Debug, PartialEq)]
struct DialogRecord {
    id: String,
    kind: String,
    message: String,
    opened_at: f64,
    closed_at: f64,
    closed_by: String,
    session_id: Option<String>,
    frame_id: Option<String>,
}

impl DialogRecord {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "type": self.kind,
            "message": self.message,
            "opened_at": self.opened_at,
            "closed_at": self.closed_at,
            "closed_by": self.closed_by,
            "frame_id": self.frame_id,
        })
    }
}

const RECENT_DIALOGS_MAX: usize = 20;

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn trim_recent_dialogs(events: &mut Vec<DialogRecord>) {
    if events.len() > RECENT_DIALOGS_MAX * 2 {
        let drop_count = events.len() - RECENT_DIALOGS_MAX;
        events.drain(..drop_count);
    }
}

fn archive_dialog(recent: &Arc<Mutex<Vec<DialogRecord>>>, dialog: &PendingDialog, closed_by: &str) {
    let mut events = recent.lock().unwrap_or_else(|p| p.into_inner());
    events.push(DialogRecord {
        id: dialog.id.clone(),
        kind: dialog.kind.clone(),
        message: dialog.message.clone(),
        opened_at: dialog.opened_wall,
        closed_at: unix_now(),
        closed_by: closed_by.to_owned(),
        session_id: dialog.session_id.clone(),
        frame_id: dialog.frame_id.clone(),
    });
    trim_recent_dialogs(&mut events);
}

fn recent_dialogs_payload(recent: &Arc<Mutex<Vec<DialogRecord>>>) -> Vec<Value> {
    recent
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .map(DialogRecord::to_json)
        .collect()
}

struct Supervisor {
    endpoint: String,
    client: Arc<CdpClient>,
    pending: Arc<Mutex<Vec<PendingDialog>>>,
    recent_dialogs: Arc<Mutex<Vec<DialogRecord>>>,
    frames: Arc<Mutex<frames::FrameTracker>>,
    frames_notify: Arc<tokio::sync::Notify>,
}

pub struct Browser {
    profile: PathBuf,
    supervisors: Mutex<HashMap<String, Arc<Supervisor>>>,
    session_targets: Mutex<HashMap<String, String>>,
    screenshot_sequence: AtomicU64,
    vault_runtime: Option<Arc<VaultRuntime>>,
    vault_prompts: Arc<dyn VaultPromptSurface>,
    cloud_api: Arc<dyn cloud::CloudApi>,
    cloud_lifecycle: Arc<cloud::CloudSessionLifecycle>,
    session_launcher: Arc<dyn session_launch::SessionBrowserLauncher>,
    real_profile_endpoint: Mutex<Option<String>>,
    local_endpoints: Mutex<HashMap<String, String>>,
    session_notes: Mutex<HashMap<String, String>>,
    local_keepalives: Mutex<Vec<Arc<dyn session_launch::SessionKeepalive>>>,
}

impl Browser {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            supervisors: Mutex::new(HashMap::new()),
            session_targets: Mutex::new(HashMap::new()),
            screenshot_sequence: AtomicU64::new(1),
            vault_runtime: None,
            vault_prompts: Arc::new(UnavailableVaultPrompts),
            cloud_api: Arc::new(cloud::ReqwestCloudApi),
            cloud_lifecycle: Arc::new(cloud::CloudSessionLifecycle::new()),
            session_launcher: Arc::new(session_launch::SystemSessionLauncher),
            real_profile_endpoint: Mutex::new(None),
            local_endpoints: Mutex::new(HashMap::new()),
            session_notes: Mutex::new(HashMap::new()),
            local_keepalives: Mutex::new(Vec::new()),
        }
    }

    /// Inject the local session launcher (real-profile launch + fresh fallback). Tests supply
    /// a fake so no browser process is ever spawned; production defaults to
    /// [`session_launch::SystemSessionLauncher`].
    pub fn with_session_launcher(
        mut self,
        launcher: Arc<dyn session_launch::SessionBrowserLauncher>,
    ) -> Self {
        self.session_launcher = launcher;
        self
    }

    /// Use an explicit vault runtime (local encrypted vault + configured external managers
    /// with an injectable command runner) for `browser_vault`.
    pub fn with_vault_runtime(mut self, runtime: Arc<VaultRuntime>) -> Self {
        self.vault_runtime = Some(runtime);
        self
    }

    /// Use an explicit user-prompt surface for vault unlock and payment confirmation.
    pub fn with_vault_prompts(mut self, prompts: Arc<dyn VaultPromptSurface>) -> Self {
        self.vault_prompts = prompts;
        self
    }

    /// Inject the cloud browser provider REST client used when no CDP override/endpoint is
    /// configured (tests use [`cloud::FakeCloudApi`]; production defaults to reqwest).
    pub fn with_cloud_api(mut self, api: Arc<dyn cloud::CloudApi>) -> Self {
        self.cloud_api = api;
        self
    }

    /// Release any cached cloud browser session through the configured provider.
    pub fn release_cloud_session(&self) -> Result<bool, String> {
        self.cloud_lifecycle
            .release(&self.profile, self.cloud_api.as_ref())
    }

    pub fn profile(&self) -> &Path {
        &self.profile
    }

    fn remember_local_launch(
        &self,
        key: &str,
        launch: session_launch::SessionLaunch,
        note: Option<String>,
    ) -> String {
        let url = launch.cdp_url.clone();
        if let Some(keepalive) = launch.keepalive {
            self.local_keepalives
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(keepalive);
        }
        self.local_endpoints
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key.to_owned(), url.clone());
        if let Some(note) = note {
            self.session_notes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(key.to_owned(), note);
        }
        url
    }

    /// Resolve the endpoint for a browser session: configured/live CDP override first, then a
    /// cached local launch, then the cloud provider. When neither serves the task and
    /// `browser.use_real_profile` is on, launch the consented real profile and fall back to a
    /// fresh local browser (carrying the `real_profile_unavailable` note) if it cannot load.
    async fn resolve_session_endpoint(
        &self,
        runtime: &Runtime,
        task_id: Option<&str>,
    ) -> Result<ResolvedSessionEndpoint, String> {
        let raw = configured_cdp_url(&runtime.profile).unwrap_or_default();
        if !raw.trim().is_empty() {
            return resolve_endpoint(&raw)
                .await
                .map(|url| ResolvedSessionEndpoint { url, cloud: false });
        }
        let key = task_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("browser")
            .to_owned();
        if let Some(url) = self
            .local_endpoints
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .cloned()
        {
            return Ok(ResolvedSessionEndpoint { url, cloud: false });
        }
        if let Some(url) = runtime.cloud_endpoint(Some(&key)).await? {
            return Ok(ResolvedSessionEndpoint { url, cloud: true });
        }
        if !runtime.settings.use_real_profile {
            return Err(no_endpoint_error());
        }
        if let Some(url) = self
            .real_profile_endpoint
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            self.local_endpoints
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(key.clone(), url.clone());
            return Ok(ResolvedSessionEndpoint { url, cloud: false });
        }
        match self
            .session_launcher
            .launch_real_profile(&runtime.profile, &runtime.settings)
            .await
        {
            Ok(Some(launch)) => {
                *self
                    .real_profile_endpoint
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some(launch.cdp_url.clone());
                let url = self.remember_local_launch(&key, launch, None);
                Ok(ResolvedSessionEndpoint { url, cloud: false })
            }
            Ok(None) => Err(no_endpoint_error()),
            Err(real_error) => {
                let note = real_profile::real_profile_fallback_note(&real_error);
                match self
                    .session_launcher
                    .launch_fresh(&runtime.profile, &runtime.settings, &key)
                    .await
                {
                    Ok(launch) => {
                        let url = self.remember_local_launch(&key, launch, Some(note.clone()));
                        Ok(ResolvedSessionEndpoint { url, cloud: false })
                    }
                    Err(fresh_error) => Err(format!(
                        "{real_error} Fresh browser fallback also failed: {fresh_error}"
                    )),
                }
            }
        }
    }

    /// Hybrid local sidecar (`<key>::local`): a fresh browser that never loads the user's real
    /// profile, used when a cloud provider is configured but the call carries a private/LAN URL
    /// (`browser.auto_local_for_private_urls`). Reuses the sidecar launch across calls.
    async fn resolve_sidecar_endpoint(
        &self,
        runtime: &Runtime,
        key: &str,
    ) -> Result<String, String> {
        let sidecar_key = format!("{key}::local");
        if let Some(url) = self
            .local_endpoints
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&sidecar_key)
            .cloned()
        {
            return Ok(url);
        }
        let launch = self
            .session_launcher
            .launch_fresh(&runtime.profile, &runtime.settings, &sidecar_key)
            .await?;
        Ok(self.remember_local_launch(&sidecar_key, launch, None))
    }

    /// Retire a cached cloud session and provision a fresh one after its endpoint stops
    /// accepting connections (closed session or rotated signed URL).
    async fn refresh_cloud_endpoint(
        &self,
        runtime: &Runtime,
        task_id: &str,
    ) -> Result<Option<String>, String> {
        let profile = runtime.profile.clone();
        let task = task_id.to_owned();
        let api = Arc::clone(&self.cloud_api);
        let lifecycle = Arc::clone(&self.cloud_lifecycle);
        let refreshed =
            tokio::task::spawn_blocking(move || lifecycle.refresh(&profile, &task, api.as_ref()))
                .await
                .map_err(|error| format!("cloud browser session refresh task failed: {error}"))?;
        Ok(refreshed?.map(|session| session.cdp_url))
    }

    fn take_session_note(&self, key: &str) -> Option<String> {
        self.session_notes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(key)
    }

    fn runtime(&self) -> Runtime {
        Runtime::load(
            &self.profile,
            Arc::clone(&self.cloud_api),
            Arc::clone(&self.cloud_lifecycle),
        )
    }

    pub async fn browser_cdp(
        &self,
        arguments: &Value,
        cancel: Option<&CancellationToken>,
    ) -> String {
        let runtime = self.runtime();
        let method = arguments
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if method.is_empty() {
            return error_json(
                "'method' is required (e.g. 'Target.getTargets')",
                json!({"cdp_docs": CDP_DOCS_URL}),
            );
        }
        let params = match arguments.get("params") {
            None | Some(Value::Null) => json!({}),
            Some(Value::Object(map)) => Value::Object(map.clone()),
            Some(_) => {
                return error_json("'params' must be an object/dict", json!({"method": method}));
            }
        };
        if arguments.get("target_id").is_some() && arguments.get("frame_id").is_some() {
            return error_json(
                "target_id and frame_id are mutually exclusive",
                json!({"method": method}),
            );
        }
        let target_id = arguments
            .get("target_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let frame_id = arguments
            .get("frame_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let guard_target = target_id.or(frame_id);
        let endpoint = match runtime.endpoint(None).await {
            Ok(endpoint) => endpoint,
            Err(error) => {
                return error_json(&error, json!({"method": method, "cdp_docs": CDP_DOCS_URL}));
            }
        };
        if let Some(blocked) =
            policy::cdp_guard(method, &params, &runtime.policy, guard_target).await
        {
            return error_json(
                &blocked,
                json!({"method": method, "cdp_docs": CDP_DOCS_URL}),
            );
        }
        let timeout = clamp_timeout(arguments.get("timeout"), 30.0);
        if policy::cdp_private_page_probe_required(method, &runtime.policy) {
            let probe_timeout = timeout.min(Duration::from_secs(5));
            let probe = async {
                let client = CdpClient::connect(&endpoint, probe_timeout).await?;
                client
                    .request("Target.getTargets", json!({}), None, probe_timeout, cancel)
                    .await
            }
            .await;
            match probe {
                Ok(targets) => {
                    let infos = targets
                        .get("targetInfos")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if let Some(blocked_url) =
                        policy::private_page_violation(&infos, guard_target, &runtime.policy).await
                    {
                        return error_json(
                            &format!(
                                "Blocked: page URL targets a private or internal address ({blocked_url}). Raw CDP method {method:?} could expose private page content or state."
                            ),
                            json!({"method": method, "cdp_docs": CDP_DOCS_URL}),
                        );
                    }
                }
                Err(_) => {
                    return error_json(
                        &format!(
                            "Blocked: could not read the browser's targets to verify that raw CDP method {method:?} cannot reach a private or internal page."
                        ),
                        json!({"method": method, "cdp_docs": CDP_DOCS_URL}),
                    );
                }
            }
        }
        if let Some(frame_id) = frame_id {
            return self
                .browser_cdp_via_supervisor(
                    &runtime, &endpoint, method, &params, frame_id, timeout, cancel,
                )
                .await;
        }
        let client = match CdpClient::connect(&endpoint, timeout).await {
            Ok(client) => client,
            Err(error) => {
                return error_json(
                    &format!(
                        "Could not connect to CDP endpoint {}: {}",
                        redact_cdp_url(&endpoint),
                        redact_cdp_url(&error)
                    ),
                    json!({"method": method}),
                );
            }
        };
        // A navigating call can open a native dialog before the stateless call returns; make sure
        // a supervisor is attached best-effort so `browser_dialog` can answer it.
        if matches!(method, "Page.navigate" | "Page.reload") {
            let _ = self
                .ensure_supervisor(
                    "default",
                    &endpoint,
                    &runtime,
                    timeout.min(Duration::from_secs(3)),
                )
                .await;
        }
        match client
            .call(method, params, target_id, timeout, cancel)
            .await
        {
            Ok(result) => {
                let mut payload = json!({
                    "success": true,
                    "method": method,
                    "result": redact_cdp_result(method, &result),
                });
                if let Some(target_id) = target_id {
                    payload["target_id"] = json!(target_id);
                }
                payload.to_string()
            }
            Err(error) => error_json(&redact_cdp_url(&error), json!({"method": method})),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn browser_cdp_via_supervisor(
        &self,
        runtime: &Runtime,
        endpoint: &str,
        method: &str,
        params: &Value,
        frame_id: &str,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> String {
        let supervisor = match self
            .ensure_supervisor(
                "default",
                endpoint,
                runtime,
                timeout.min(Duration::from_secs(3)),
            )
            .await
        {
            Ok(supervisor) => supervisor,
            Err(error) => {
                return error_json(
                    &format!(
                        "CDP supervisor is not available: {}",
                        redact_cdp_url(&error)
                    ),
                    json!({"method": method, "cdp_docs": CDP_DOCS_URL}),
                );
            }
        };
        // Frame events arrive asynchronously after Page.enable/Target.setAutoAttach; wait for
        // the tracker notification (bounded by the call timeout) instead of a fixed sleep.
        let lookup = |supervisor: &Supervisor| {
            supervisor
                .frames
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(frame_id)
                .cloned()
        };
        let mut frame_info = lookup(&supervisor);
        if frame_info.is_none() {
            let deadline = Instant::now() + Duration::from_millis(500).min(timeout);
            loop {
                let notified = supervisor.frames_notify.notified();
                frame_info = lookup(&supervisor);
                if frame_info.is_some() {
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                if tokio::time::timeout(remaining, notified).await.is_err() {
                    break;
                }
            }
        }
        let Some(frame_info) = frame_info else {
            return error_json(
                &format!(
                    "frame_id {frame_id:?} not found in supervisor state. Call Page.getFrameTree to see the current frames."
                ),
                json!({"method": method, "cdp_docs": CDP_DOCS_URL}),
            );
        };
        let Some(child_sid) = frame_info
            .cdp_session_id
            .as_deref()
            .filter(|sid| !sid.is_empty())
        else {
            return error_json(
                &format!(
                    "frame_id {frame_id:?} is not an out-of-process iframe (no dedicated CDP session). For same-origin iframes, use `browser_cdp(method='Runtime.evaluate', params={{'expression': \"document.querySelector('iframe').contentDocument.title\"}})` at the top-level page instead."
                ),
                json!({"method": method, "cdp_docs": CDP_DOCS_URL}),
            );
        };
        match supervisor
            .client
            .request(method, params.clone(), Some(child_sid), timeout, cancel)
            .await
        {
            Ok(result) => json!({
                "success": true,
                "method": method,
                "frame_id": frame_id,
                "session_id": child_sid,
                "result": redact_cdp_result(method, &result),
            })
            .to_string(),
            Err(error) => error_json(
                &format!("CDP call via supervisor failed: {}", redact_cdp_url(&error)),
                json!({"method": method, "frame_id": frame_id, "cdp_docs": CDP_DOCS_URL}),
            ),
        }
    }

    pub async fn browser_exec(
        &self,
        arguments: &Value,
        cancel: Option<&CancellationToken>,
    ) -> String {
        let runtime = self.runtime();
        let code = arguments.get("code").and_then(Value::as_str).unwrap_or("");
        if code.trim().is_empty() {
            return error_json(
                "No code provided. Pass a bounded helper script, e.g. new_tab(\"https://example.com\") then print(page_info()).",
                json!({}),
            );
        }
        let session = arguments
            .get("session")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if !session.is_empty()
            && (session.len() > 64
                || !session
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric())
                || !session
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
        {
            return error_json(
                &format!(
                    "Invalid session name {session:?}: use 1-64 letters, digits, dashes, or underscores."
                ),
                json!({}),
            );
        }
        let mut runtime = runtime;
        let task_key = if session.is_empty() {
            "browser".to_owned()
        } else {
            session.clone()
        };
        let hybrid_sidecar = configured_cdp_url(&runtime.profile)
            .map(|value| value.trim().is_empty())
            .unwrap_or(true)
            && runtime.settings.auto_local_for_private_urls
            && cloud::provider_configured(&runtime.profile)
            && {
                let mut private = false;
                for literal in policy::url_literals(code, false) {
                    if policy::url_is_private(&literal).await {
                        private = true;
                        break;
                    }
                }
                private
            };
        if hybrid_sidecar {
            // The hybrid sidecar is local: private targets are allowed there (metadata still
            // blocked by the unconditional floor).
            runtime.policy.allow_private = true;
        }
        if let Some(blocked) = policy::check_text_literals(code, &runtime.policy, true).await {
            return error_json(&blocked, json!({}));
        }
        let resolved = if hybrid_sidecar {
            match self.resolve_sidecar_endpoint(&runtime, &task_key).await {
                Ok(url) => ResolvedSessionEndpoint { url, cloud: false },
                Err(error) => return error_json(&error, json!({})),
            }
        } else {
            match self
                .resolve_session_endpoint(
                    &runtime,
                    (!session.is_empty()).then_some(session.as_str()),
                )
                .await
            {
                Ok(resolved) => resolved,
                Err(error) => return error_json(&error, json!({})),
            }
        };
        let timeout = clamp_timeout(
            arguments
                .get("timeout_s")
                .and_then(|value| value.as_f64().map(|v| json!(v)))
                .as_ref(),
            300.0,
        )
        .min(Duration::from_secs(300));
        let mut endpoint = resolved.url;
        let client = match CdpClient::connect(&endpoint, timeout.min(Duration::from_secs(30))).await
        {
            Ok(client) => client,
            Err(error) if resolved.cloud => {
                match self.refresh_cloud_endpoint(&runtime, &task_key).await {
                    Ok(Some(refreshed)) => {
                        endpoint = refreshed;
                        match CdpClient::connect(&endpoint, timeout.min(Duration::from_secs(30)))
                            .await
                        {
                            Ok(client) => client,
                            Err(refreshed_error) => {
                                return error_json(
                                    &format!(
                                        "Could not connect to CDP endpoint {}: {}",
                                        redact_cdp_url(&endpoint),
                                        redact_cdp_url(&refreshed_error)
                                    ),
                                    json!({"cloud_session_refreshed": true}),
                                );
                            }
                        }
                    }
                    Ok(None) => {
                        return error_json(
                            &format!(
                                "Could not connect to CDP endpoint {}: {}",
                                redact_cdp_url(&endpoint),
                                redact_cdp_url(&error)
                            ),
                            json!({}),
                        );
                    }
                    Err(refresh_error) => {
                        return error_json(
                            &format!(
                                "Could not connect to CDP endpoint {}: {}; cloud session refresh failed: {}",
                                redact_cdp_url(&endpoint),
                                redact_cdp_url(&error),
                                redact_cdp_url(&refresh_error)
                            ),
                            json!({"cloud_session_refresh_failed": true}),
                        );
                    }
                }
            }
            Err(error) => {
                return error_json(
                    &format!(
                        "Could not connect to CDP endpoint {}: {}",
                        redact_cdp_url(&endpoint),
                        redact_cdp_url(&error)
                    ),
                    json!({}),
                );
            }
        };
        let mut output = Vec::new();
        let mut last_value = Value::Null;
        let mut target: Option<String> = None;
        let mut vars: HashMap<String, Value> = HashMap::new();
        for raw_line in code.lines() {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return error_json(
                    "browser_exec cancelled",
                    json!({"output": output.join("\n")}),
                );
            }
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Err(error) = harness::handle_import(line) {
                return error_json(&error, json!({"line": line, "output": output.join("\n")}));
            }
            if line.starts_with("import ") || line.starts_with("from ") {
                continue;
            }
            if let Some((name, rhs)) = harness::split_assignment(line) {
                let outcome = if parse_call(rhs).is_some() {
                    self.exec_statement(
                        &runtime,
                        &client,
                        &session,
                        &mut target,
                        rhs,
                        &vars,
                        &timeout,
                        cancel,
                    )
                    .await
                } else {
                    harness::evaluate_expression(rhs, &vars)
                };
                match outcome {
                    Ok(value) => {
                        vars.insert(name.to_owned(), value.clone());
                        last_value = value;
                    }
                    Err(error) => {
                        return error_json(
                            &error,
                            json!({"line": line, "output": output.join("\n")}),
                        );
                    }
                }
                continue;
            }
            let (print_line, statement) = if let Some(inner) = line
                .strip_prefix("print(")
                .and_then(|rest| rest.strip_suffix(')'))
            {
                (true, inner.trim())
            } else {
                (false, line)
            };
            let outcome = if print_line && parse_call(statement).is_none() {
                harness::split_arguments(statement)
                    .into_iter()
                    .map(|part| harness::evaluate_expression(&part, &vars))
                    .collect::<Result<Vec<_>, _>>()
                    .map(|values| {
                        let rendered: Vec<String> = values
                            .iter()
                            .map(|value| match value {
                                Value::String(text) => text.clone(),
                                other => other.to_string(),
                            })
                            .collect();
                        Value::String(rendered.join(" "))
                    })
            } else {
                self.exec_statement(
                    &runtime,
                    &client,
                    &session,
                    &mut target,
                    statement,
                    &vars,
                    &timeout,
                    cancel,
                )
                .await
            };
            match outcome {
                Ok(value) => {
                    last_value = value.clone();
                    if print_line {
                        match value {
                            Value::String(text) => output.push(text),
                            other => output.push(other.to_string()),
                        }
                    }
                }
                Err(error) => {
                    return error_json(
                        &error,
                        json!({
                            "line": line,
                            "output": output.join("\n"),
                        }),
                    );
                }
            }
        }
        let mut payload = json!({
            "success": true,
            "exit_code": 0,
            "output": truncated(output.join("\n")),
        });
        if !last_value.is_null() {
            payload["result"] = last_value;
        }
        if !session.is_empty() {
            payload["session"] = json!(session);
        }
        if let Some(workspace) = self.workspace_dir(&session) {
            payload["workspace"] = json!(workspace.display().to_string());
        }
        let note_key = if session.is_empty() {
            "browser"
        } else {
            session.as_str()
        };
        if let Some(note) = self.take_session_note(note_key) {
            payload["real_profile_unavailable"] = json!(note);
        }
        payload.to_string()
    }

    fn workspace_dir(&self, session: &str) -> Option<PathBuf> {
        let safe: String = session
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let path = self
            .profile
            .join("cache")
            .join("browser-use")
            .join("workspace")
            .join(if safe.is_empty() { "default" } else { &safe });
        std::fs::create_dir_all(&path).ok()?;
        Some(path)
    }

    fn remember_target(&self, session: &str, target_id: &str) {
        self.session_targets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(session.to_owned(), target_id.to_owned());
        if let Some(workspace) = self.workspace_dir(session) {
            let _ = harness::save_session_target(&workspace, session, target_id);
        }
    }

    async fn current_target(
        &self,
        client: &CdpClient,
        session: &str,
        timeout: &Duration,
    ) -> Result<String, String> {
        if let Some(target) = self
            .session_targets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(session)
            .cloned()
        {
            return Ok(target);
        }
        if let Some(workspace) = self.workspace_dir(session)
            && let Some(target) = harness::load_session_target(&workspace)
        {
            // Validate the persisted target still exists before using it.
            let targets = client
                .request("Target.getTargets", json!({}), None, *timeout, None)
                .await?;
            let still_open = targets
                .get("targetInfos")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|info| info.get("targetId").and_then(Value::as_str) == Some(target.as_str()));
            if still_open {
                self.session_targets
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(session.to_owned(), target.clone());
                return Ok(target);
            }
        }
        let targets = client
            .request("Target.getTargets", json!({}), None, *timeout, None)
            .await?;
        let target = targets
            .get("targetInfos")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|target| target.get("type").and_then(Value::as_str) == Some("page"))
            .and_then(|target| target.get("targetId").and_then(Value::as_str))
            .ok_or_else(|| "No browser page is open; call new_tab(url) first.".to_owned())?
            .to_owned();
        self.session_targets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(session.to_owned(), target.clone());
        Ok(target)
    }

    async fn eval(
        &self,
        client: &CdpClient,
        target: &str,
        expression: &str,
        timeout: &Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, String> {
        let result = client
            .call(
                "Runtime.evaluate",
                json!({"expression": expression, "returnByValue": true, "awaitPromise": false}),
                Some(target),
                *timeout,
                cancel,
            )
            .await?;
        if let Some(exception) = result
            .pointer("/exceptionDetails/text")
            .and_then(Value::as_str)
        {
            return Err(bounded_redact(&format!("JavaScript error: {exception}")));
        }
        let inner = result.get("result").cloned().unwrap_or(Value::Null);
        if let Some(value) = inner.get("value") {
            return Ok(value.clone());
        }
        Ok(inner.get("description").cloned().unwrap_or(Value::Null))
    }

    #[allow(clippy::too_many_arguments)]
    async fn exec_statement(
        &self,
        runtime: &Runtime,
        client: &CdpClient,
        session: &str,
        target: &mut Option<String>,
        statement: &str,
        vars: &HashMap<String, Value>,
        timeout: &Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, String> {
        let (name, raw_args) = parse_call(statement).ok_or_else(|| {
            format!("Unsupported helper statement: {statement}. Use a documented helper call.")
        })?;
        let args = parse_args_with_vars(raw_args, vars)?;
        match name.as_str() {
            "new_tab" => {
                let url = string_arg(&args, 0, "new_tab requires a URL string")?;
                policy::check_url_allowed(&url, &runtime.policy).await?;
                let result = client
                    .request(
                        "Target.createTarget",
                        json!({"url": url}),
                        None,
                        *timeout,
                        cancel,
                    )
                    .await?;
                let target_id = result
                    .get("targetId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Target.createTarget did not return a targetId".to_owned())?
                    .to_owned();
                self.remember_target(session, &target_id);
                *target = Some(target_id.clone());
                Ok(json!({"target_id": target_id}))
            }
            "goto_url" => {
                let url = string_arg(&args, 0, "goto_url requires a URL string")?;
                policy::check_url_allowed(&url, &runtime.policy).await?;
                let target_id = match target.clone() {
                    Some(id) => id,
                    None => self.current_target(client, session, timeout).await?,
                };
                *target = Some(target_id.clone());
                let result = client
                    .call(
                        "Page.navigate",
                        json!({"url": url}),
                        Some(&target_id),
                        *timeout,
                        cancel,
                    )
                    .await?;
                Ok(redact_cdp_result("Page.navigate", &result))
            }
            "wait_for_load" => {
                let target_id = self.current_target(client, session, timeout).await?;
                self.eval(client, &target_id, "document.readyState", timeout, cancel)
                    .await
            }
            "page_info" => {
                let target_id = self.current_target(client, session, timeout).await?;
                self.eval(
                    client,
                    &target_id,
                    "JSON.stringify({url: location.href, title: document.title, readyState: document.readyState})",
                    timeout,
                    cancel,
                )
                .await
                .and_then(|value| {
                    if let Some(text) = value.as_str() {
                        serde_json::from_str::<Value>(text).map_err(|_| "page_info returned invalid JSON".to_owned())
                    } else {
                        Ok(value)
                    }
                })
            }
            "js" => {
                let expression = string_arg(&args, 0, "js requires an expression string")?;
                if let Some(blocked) =
                    policy::check_text_literals(&expression, &runtime.policy, false).await
                {
                    return Err(blocked);
                }
                let target_id = self.current_target(client, session, timeout).await?;
                self.eval(client, &target_id, &expression, timeout, cancel)
                    .await
                    .map(|value| redact_cdp_result("Runtime.evaluate", &value))
            }
            "fill_input" => {
                let selector = string_arg(&args, 0, "fill_input requires a CSS selector and text")?;
                let text = string_arg(&args, 1, "fill_input requires a CSS selector and text")?;
                let target_id = self.current_target(client, session, timeout).await?;
                let expression = format!(
                    "(() => {{ const el = document.querySelector({selector}); if (!el) return false; \
                     const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype; \
                     Object.getOwnPropertyDescriptor(proto, 'value').set.call(el, {text}); \
                     el.dispatchEvent(new Event('input', {{bubbles: true}})); \
                     el.dispatchEvent(new Event('change', {{bubbles: true}})); return true; }})()",
                    selector =
                        serde_json::to_string(&selector).unwrap_or_else(|_| "\"\"".to_owned()),
                    text = serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".to_owned()),
                );
                self.eval(client, &target_id, &expression, timeout, cancel)
                    .await
            }
            "click_at_xy" => {
                let x = number_arg(&args, 0, "click_at_xy requires numeric x and y")?;
                let y = number_arg(&args, 1, "click_at_xy requires numeric x and y")?;
                let target_id = self.current_target(client, session, timeout).await?;
                client
                    .call(
                        "Input.dispatchMouseEvent",
                        json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1}),
                        Some(&target_id),
                        *timeout,
                        cancel,
                    )
                    .await?;
                client
                    .call(
                        "Input.dispatchMouseEvent",
                        json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1}),
                        Some(&target_id),
                        *timeout,
                        cancel,
                    )
                    .await?;
                Ok(json!({"clicked": [x, y]}))
            }
            "capture_screenshot" => {
                let target_id = self.current_target(client, session, timeout).await?;
                let result = client
                    .call(
                        "Page.captureScreenshot",
                        json!({"format": "png"}),
                        Some(&target_id),
                        *timeout,
                        cancel,
                    )
                    .await?;
                let data = result
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Page.captureScreenshot returned no data".to_owned())?;
                let bytes = BASE64
                    .decode(data)
                    .map_err(|_| "Page.captureScreenshot returned invalid base64".to_owned())?;
                let attach = !matches!(
                    args.iter().find_map(|arg| match arg {
                        Arg::Keyword(key, value) if key == "attach" => value.as_bool(),
                        _ => None,
                    }),
                    Some(false)
                );
                let max_dimension = args.iter().find_map(|arg| match arg {
                    Arg::Keyword(key, value) if key == "max_dimension" => {
                        value.as_u64().map(|value| value as u32)
                    }
                    _ => None,
                });
                let prepared = prepare_screenshot(&bytes, attach, max_dimension);
                let workspace = self
                    .workspace_dir(session)
                    .ok_or_else(|| "Could not create browser workspace directory".to_owned())?;
                let sequence = self.screenshot_sequence.fetch_add(1, Ordering::Relaxed);
                let path = workspace.join(format!("screenshot-{sequence}.png"));
                std::fs::write(&path, &prepared.bytes).map_err(|error| error.to_string())?;
                let mut payload = json!({
                    "screenshot_path": path.display().to_string(),
                    "bytes": prepared.bytes.len(),
                    "resized": prepared.resized,
                });
                if let Some(width) = prepared.width {
                    payload["width"] = json!(width);
                }
                if let Some(height) = prepared.height {
                    payload["height"] = json!(height);
                }
                if let Some(data_url) = prepared.data_url {
                    payload["attached"] = json!(true);
                    payload["image_mime_type"] = json!("image/png");
                    payload["screenshot_data_url"] = json!(data_url);
                }
                Ok(payload)
            }
            "cdp" => {
                let method = string_arg(&args, 0, "cdp requires a CDP method string")?;
                let mut params = Map::new();
                for arg in args.iter().skip(1) {
                    let Arg::Keyword(key, value) = arg else {
                        return Err(
                            "cdp helper accepts key=value keyword arguments only".to_owned()
                        );
                    };
                    params.insert(key.clone(), value.clone());
                }
                let params = Value::Object(params);
                let target_id = target.clone();
                if let Some(blocked) =
                    policy::cdp_guard(&method, &params, &runtime.policy, target_id.as_deref()).await
                {
                    return Err(blocked);
                }
                let result = client
                    .call(&method, params, target_id.as_deref(), *timeout, cancel)
                    .await?;
                Ok(redact_cdp_result(&method, &result))
            }
            other => Err(format!(
                "Unknown browser helper {other:?}. Available: new_tab, goto_url, wait_for_load, page_info, js, fill_input, click_at_xy, capture_screenshot, cdp."
            )),
        }
    }

    async fn ensure_supervisor(
        &self,
        task_id: &str,
        endpoint: &str,
        runtime: &Runtime,
        timeout: Duration,
    ) -> Result<Arc<Supervisor>, String> {
        if let Some(existing) = self
            .supervisors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(task_id)
            .cloned()
            && existing.endpoint == endpoint
        {
            return Ok(existing);
        }
        let client = Arc::new(CdpClient::connect(endpoint, timeout).await?);
        let mut events = client.subscribe();
        let pending = Arc::new(Mutex::new(Vec::new()));
        let recent_dialogs = Arc::new(Mutex::new(Vec::new()));
        let sequence = Arc::new(AtomicU64::new(1));
        let frames = Arc::new(Mutex::new(frames::FrameTracker::new()));
        let frames_notify = Arc::new(tokio::sync::Notify::new());
        let supervisor = Arc::new(Supervisor {
            endpoint: endpoint.to_owned(),
            client: Arc::clone(&client),
            pending: Arc::clone(&pending),
            recent_dialogs: Arc::clone(&recent_dialogs),
            frames: Arc::clone(&frames),
            frames_notify: Arc::clone(&frames_notify),
        });
        // Attach to the first page target (if any) and enable Page/Runtime + nested auto-attach.
        let mut page_session: Option<String> = None;
        if let Ok(targets) = client
            .request("Target.getTargets", json!({}), None, timeout, None)
            .await
            && let Some(target_id) = targets
                .get("targetInfos")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|target| target.get("type").and_then(Value::as_str) == Some("page"))
                .and_then(|target| target.get("targetId").and_then(Value::as_str))
            && let Ok(attached) = client
                .request(
                    "Target.attachToTarget",
                    json!({"targetId": target_id, "flatten": true}),
                    None,
                    timeout,
                    None,
                )
                .await
        {
            page_session = attached
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        if let Some(session_id) = page_session.clone() {
            let _ = client
                .request("Page.enable", json!({}), Some(&session_id), timeout, None)
                .await;
            let _ = client
                .request(
                    "Runtime.enable",
                    json!({}),
                    Some(&session_id),
                    timeout,
                    None,
                )
                .await;
            let _ = client
                .request(
                    "Target.setAutoAttach",
                    json!({"autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true}),
                    Some(&session_id),
                    timeout,
                    None,
                )
                .await;
        }
        let dialog_policy = runtime.settings.dialog_policy.clone();
        let dialog_timeout = Duration::from_secs_f64(runtime.settings.dialog_timeout_s.max(1.0));
        let event_client = Arc::clone(&client);
        let event_pending = Arc::clone(&pending);
        let event_recent = Arc::clone(&recent_dialogs);
        let event_sequence = Arc::clone(&sequence);
        let event_frames = Arc::clone(&frames);
        let event_frames_notify = Arc::clone(&frames_notify);
        let event_session = page_session;
        tokio::spawn(async move {
            let respond =
                |accept: bool, prompt_text: Option<String>, session_id: Option<String>| {
                    let event_client = Arc::clone(&event_client);
                    async move {
                        let mut params = json!({"accept": accept});
                        if let Some(text) = prompt_text {
                            params["promptText"] = json!(text);
                        }
                        let _ = event_client
                            .request(
                                "Page.handleJavaScriptDialog",
                                params,
                                session_id.as_deref(),
                                Duration::from_secs(5),
                                None,
                            )
                            .await;
                    }
                };
            let mut ticker = tokio::time::interval(Duration::from_millis(250));
            loop {
                tokio::select! {
                    event = events.recv() => {
                        let Ok(message) = event else { break; };
                        let method = message
                            .get("method")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let event_session_id = message
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        if matches!(
                            method.as_str(),
                            "Page.frameAttached"
                                | "Page.frameNavigated"
                                | "Page.frameDetached"
                                | "Target.attachedToTarget"
                                | "Target.detachedFromTarget"
                        ) {
                            let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
                            let child_session = {
                                let mut tracker = event_frames
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner());
                                tracker.handle_event(
                                    &method,
                                    &params,
                                    event_session_id.as_deref(),
                                )
                            };
                            event_frames_notify.notify_waiters();
                            if let Some(child_sid) = child_session {
                                let _ = event_client
                                    .request(
                                        "Page.enable",
                                        json!({}),
                                        Some(&child_sid),
                                        Duration::from_secs(3),
                                        None,
                                    )
                                    .await;
                                let _ = event_client
                                    .request(
                                        "Runtime.enable",
                                        json!({}),
                                        Some(&child_sid),
                                        Duration::from_secs(3),
                                        None,
                                    )
                                    .await;
                                let _ = event_client
                                    .request(
                                        "Target.setAutoAttach",
                                        json!({
                                            "autoAttach": true,
                                            "waitForDebuggerOnStart": false,
                                            "flatten": true
                                        }),
                                        Some(&child_sid),
                                        Duration::from_secs(3),
                                        None,
                                    )
                                    .await;
                            }
                            continue;
                        }
                        if method == "Page.javascriptDialogClosed" {
                            // Carries only result/userInput: match the oldest pending native
                            // dialog on that session (the JS thread blocks while one is up).
                            let retired = {
                                let mut queue = event_pending
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner());
                                queue
                                    .iter()
                                    .position(|dialog| {
                                        event_session_id.is_none()
                                            || dialog.session_id == event_session_id
                                    })
                                    .map(|index| queue.remove(index))
                            };
                            if let Some(dialog) = retired {
                                archive_dialog(&event_recent, &dialog, "remote");
                            }
                            continue;
                        }
                        if method != "Page.javascriptDialogOpening" {
                            continue;
                        }
                        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
                        let kind = params.get("type").and_then(Value::as_str).unwrap_or("alert").to_owned();
                        let text = crate::redact::redact_sensitive_text(
                            params.get("message").and_then(Value::as_str).unwrap_or(""),
                            true,
                        );
                        let default_prompt = crate::redact::redact_sensitive_text(
                            params
                                .get("defaultPrompt")
                                .and_then(Value::as_str)
                                .unwrap_or(""),
                            true,
                        );
                        let frame_id = params
                            .get("frameId")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let session_id = event_session_id.or_else(|| event_session.clone());
                        let dialog = PendingDialog {
                            id: format!("d-{}", event_sequence.fetch_add(1, Ordering::Relaxed)),
                            kind,
                            message: text,
                            default_prompt: default_prompt.clone(),
                            session_id,
                            frame_id,
                            opened_at: Instant::now(),
                            opened_wall: unix_now(),
                        };
                        match dialog_policy.as_str() {
                            "auto_accept" => {
                                // Archive BEFORE responding so the Page.javascriptDialogClosed
                                // event our response triggers is not re-archived as remote.
                                archive_dialog(&event_recent, &dialog, "auto_policy");
                                respond(
                                    true,
                                    (dialog.kind == "prompt").then(|| dialog.default_prompt.clone()),
                                    dialog.session_id,
                                )
                                .await;
                            }
                            "auto_dismiss" => {
                                archive_dialog(&event_recent, &dialog, "auto_policy");
                                respond(false, None, dialog.session_id).await;
                            }
                            _ => {
                                event_pending
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .push(dialog);
                            }
                        }
                    }
                    _ = ticker.tick() => {
                        let expired: Vec<PendingDialog> = {
                            let mut queue = event_pending.lock().unwrap_or_else(|p| p.into_inner());
                            let now = Instant::now();
                            let mut keep = Vec::new();
                            let mut expired = Vec::new();
                            for dialog in queue.drain(..) {
                                if now.duration_since(dialog.opened_at) >= dialog_timeout {
                                    expired.push(dialog);
                                } else {
                                    keep.push(dialog);
                                }
                            }
                            *queue = keep;
                            expired
                        };
                        for dialog in expired {
                            archive_dialog(&event_recent, &dialog, "watchdog");
                            respond(false, None, dialog.session_id).await;
                        }
                    }
                }
            }
        });
        self.supervisors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(task_id.to_owned(), Arc::clone(&supervisor));
        Ok(supervisor)
    }

    pub async fn browser_dialog(&self, arguments: &Value) -> String {
        let runtime = self.runtime();
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !matches!(action.as_str(), "accept" | "dismiss") {
            return error_json("action must be 'accept' or 'dismiss'", json!({}));
        }
        let endpoint = match runtime.endpoint(None).await {
            Ok(endpoint) => endpoint,
            Err(error) => return error_json(&error, json!({})),
        };
        let supervisor = match self
            .ensure_supervisor("default", &endpoint, &runtime, Duration::from_secs(5))
            .await
        {
            Ok(supervisor) => supervisor,
            Err(error) => {
                return error_json(
                    &format!(
                        "CDP supervisor is not available: {}",
                        redact_cdp_url(&error)
                    ),
                    json!({}),
                );
            }
        };
        // Give a freshly attached supervisor a brief moment to receive any already-emitted event.
        if supervisor
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        let wanted = arguments
            .get("dialog_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let selected = {
            let queue = supervisor.pending.lock().unwrap_or_else(|p| p.into_inner());
            if queue.is_empty() {
                None
            } else if let Some(id) = wanted {
                queue.iter().find(|dialog| dialog.id == id).cloned()
            } else if queue.len() == 1 {
                queue.first().cloned()
            } else {
                let ids: Vec<String> = queue.iter().map(|dialog| dialog.id.clone()).collect();
                drop(queue);
                let mut payload = json!({
                    "success": false,
                    "error": format!("Multiple dialogs are pending ({}); pass dialog_id to choose one.", ids.join(", ")),
                    "dialog_ids": ids,
                });
                let recent = recent_dialogs_payload(&supervisor.recent_dialogs);
                if !recent.is_empty() {
                    payload["recent_dialogs"] = json!(recent);
                }
                return payload.to_string();
            }
        };
        let Some(dialog) = selected else {
            let mut extra = json!({});
            let recent = recent_dialogs_payload(&supervisor.recent_dialogs);
            if !recent.is_empty() {
                extra["recent_dialogs"] = json!(recent);
            }
            return error_json(
                "No pending JS dialog. If the page is blocked, call browser_cdp with Page.handleJavaScriptDialog directly.",
                extra,
            );
        };
        let accept = action == "accept";
        let mut params = json!({"accept": accept});
        if dialog.kind == "prompt"
            && let Some(text) = arguments.get("prompt_text").and_then(Value::as_str)
        {
            params["promptText"] = json!(text);
        }
        let response = supervisor
            .client
            .request(
                "Page.handleJavaScriptDialog",
                params,
                dialog.session_id.as_deref(),
                Duration::from_secs(5),
                None,
            )
            .await;
        // Retire regardless of outcome (a CDP error usually means it already closed); only
        // archive as agent when it was still pending, so a remote close isn't double-archived.
        let retired = {
            let mut queue = supervisor.pending.lock().unwrap_or_else(|p| p.into_inner());
            let before = queue.len();
            queue.retain(|candidate| candidate.id != dialog.id);
            before != queue.len()
        };
        if retired {
            archive_dialog(&supervisor.recent_dialogs, &dialog, "agent");
        }
        match response {
            Ok(_) => {
                let mut payload = json!({
                    "success": true,
                    "action": action,
                    "dialog": {
                        "id": dialog.id,
                        "type": dialog.kind,
                        "message": dialog.message,
                        "default_prompt": dialog.default_prompt,
                    }
                });
                let recent = recent_dialogs_payload(&supervisor.recent_dialogs);
                if !recent.is_empty() {
                    payload["recent_dialogs"] = json!(recent);
                }
                payload.to_string()
            }
            Err(error) => {
                let mut extra = json!({});
                let recent = recent_dialogs_payload(&supervisor.recent_dialogs);
                if !recent.is_empty() {
                    extra["recent_dialogs"] = json!(recent);
                }
                error_json(&redact_cdp_url(&error), extra)
            }
        }
    }

    pub async fn browser_vault(&self, arguments: &Value) -> String {
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("");
        let fenced = matches!(action, "fill" | "save_login" | "enter_code");
        if !fenced {
            return self.browser_vault_unfenced(arguments).await;
        }
        let admitted_epoch = match self.vault_prompts.human_lease() {
            Ok(()) => self.vault_prompts.human_lease_epoch(),
            Err(error) => return human_lease_refusal_value(&error).to_string(),
        };
        let result = self.browser_vault_unfenced(arguments).await;
        if self.vault_prompts.human_lease_epoch() != admitted_epoch {
            return human_lease_discarded_value().to_string();
        }
        result
    }

    async fn browser_vault_unfenced(&self, arguments: &Value) -> String {
        let runtime = self.runtime();
        let target = arguments
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or("browser");
        if target == "preview" {
            return error_json(
                "target='preview' is not ported in this bounded slice; use target='browser'.",
                json!({}),
            );
        }
        if target != "browser" {
            return error_json("target must be 'browser' or 'preview'", json!({}));
        }
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("");
        let runtime_ref = self.vault_runtime.as_deref();
        let prompts = self.vault_prompts.as_ref();
        if matches!(action, "list" | "unlock") {
            return match runtime_ref {
                Some(vault_runtime) => {
                    handle_vault_with_runtime_and_prompts(
                        &runtime.profile,
                        arguments,
                        None,
                        runtime.timeout(),
                        vault_runtime,
                        prompts,
                    )
                    .await
                }
                None => {
                    handle_vault_with_runtime_and_prompts(
                        &runtime.profile,
                        arguments,
                        None,
                        runtime.timeout(),
                        &VaultRuntime::new(),
                        prompts,
                    )
                    .await
                }
            };
        }
        let endpoint = match self.resolve_session_endpoint(&runtime, None).await {
            Ok(resolved) => Some(resolved.url),
            Err(error) => {
                if action == "fill" {
                    return json!({
                        "success": false,
                        "error_type": "supervisor_required",
                        "error": format!("Vault fill requires a reachable CDP endpoint: {error}")
                    })
                    .to_string();
                }
                if action == "save_login" {
                    return json!({
                        "success": false,
                        "error_type": "supervisor_required",
                        "error": format!("Vault save_login requires a reachable CDP endpoint: {error}")
                    })
                    .to_string();
                }
                None
            }
        };
        match runtime_ref {
            Some(vault_runtime) => {
                handle_vault_with_runtime_and_prompts(
                    &runtime.profile,
                    arguments,
                    endpoint.as_deref(),
                    runtime.timeout(),
                    vault_runtime,
                    prompts,
                )
                .await
            }
            None => {
                handle_vault_with_runtime_and_prompts(
                    &runtime.profile,
                    arguments,
                    endpoint.as_deref(),
                    runtime.timeout(),
                    &VaultRuntime::new(),
                    prompts,
                )
                .await
            }
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let keepalives: Vec<Arc<dyn session_launch::SessionKeepalive>> = self
            .local_keepalives
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        for keepalive in keepalives {
            keepalive.stop();
        }
        if !self.cloud_lifecycle.has_session() {
            return;
        }
        let profile = self.profile.clone();
        let api = Arc::clone(&self.cloud_api);
        let lifecycle = Arc::clone(&self.cloud_lifecycle);
        let _ = std::thread::Builder::new()
            .name("hermes-browser-cloud-release".to_owned())
            .spawn(move || {
                let _ = lifecycle.release(&profile, api.as_ref());
            });
    }
}

fn truncated(text: String) -> String {
    let redacted = redact_sensitive_text(&text, true);
    if redacted.chars().count() <= MAX_EXEC_OUTPUT {
        redacted
    } else {
        let head: String = redacted.chars().take(MAX_EXEC_OUTPUT).collect();
        format!("{head}\n… (output truncated)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::harness::parse_args;

    #[test]
    fn helper_parser_handles_strings_keywords_and_commas() {
        let (name, raw) = parse_call("new_tab(\"https://example.com/a,b\")").unwrap();
        assert_eq!(name, "new_tab");
        let args = parse_args(raw).unwrap();
        assert_eq!(
            string_arg(&args, 0, "x").unwrap(),
            "https://example.com/a,b"
        );

        let (name, raw) =
            parse_call("cdp('Network.setBlockedURLs', urls=['http://x/a', 'http://x/b'])").unwrap();
        assert_eq!(name, "cdp");
        let args = parse_args(raw).unwrap();
        assert_eq!(string_arg(&args, 0, "x").unwrap(), "Network.setBlockedURLs");
        match &args[1] {
            Arg::Keyword(key, Value::Array(items)) => {
                assert_eq!(key, "urls");
                assert_eq!(items.len(), 2);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn resolve_endpoint_passes_through_full_devtools_ws() {
        let resolved = resolve_endpoint("ws://127.0.0.1:9222/devtools/browser/abc")
            .await
            .unwrap();
        assert_eq!(resolved, "ws://127.0.0.1:9222/devtools/browser/abc");
        assert_eq!(
            resolve_endpoint("wss://example.com/devtools/browser/abc")
                .await
                .unwrap(),
            "wss://example.com/devtools/browser/abc"
        );
    }

    mod loopback {
        use super::*;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        type Handler = Arc<dyn Fn(&Value) -> (Value, Vec<Value>) + Send + Sync>;

        async fn spawn(handler: Handler) -> (String, tokio::task::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let handler = Arc::clone(&handler);
                    tokio::spawn(async move {
                        let mut request = Vec::new();
                        let mut byte = [0u8; 1];
                        while !request.ends_with(b"\r\n\r\n") {
                            if stream.read_exact(&mut byte).await.is_err() {
                                return;
                            }
                            request.push(byte[0]);
                        }
                        let text = String::from_utf8_lossy(&request);
                        let Some(key) = text.lines().find_map(|line| {
                            line.split_once(':').and_then(|(name, value)| {
                                name.eq_ignore_ascii_case("sec-websocket-key")
                                    .then(|| value.trim().to_owned())
                            })
                        }) else {
                            return;
                        };
                        let response = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                            cdp::accept_key(&key)
                        );
                        if stream.write_all(response.as_bytes()).await.is_err() {
                            return;
                        }
                        while let Ok(Some(frame)) = cdp::read_frame(&mut stream).await {
                            if frame.opcode == 0x8 {
                                break;
                            }
                            if frame.opcode != 0x1 {
                                continue;
                            }
                            let Ok(message) = serde_json::from_slice::<Value>(&frame.payload)
                            else {
                                continue;
                            };
                            let id = message.get("id").cloned().unwrap_or(Value::Null);
                            let (mut reply, events) = handler(&message);
                            reply["id"] = id;
                            for event in events {
                                let _ = stream
                                    .write_all(&cdp::encode_frame(
                                        0x1,
                                        event.to_string().as_bytes(),
                                        false,
                                    ))
                                    .await;
                            }
                            let _ = stream
                                .write_all(&cdp::encode_frame(
                                    0x1,
                                    reply.to_string().as_bytes(),
                                    false,
                                ))
                                .await;
                        }
                    });
                }
            });
            (format!("ws://{address}/devtools/browser/test"), task)
        }

        fn fixture(config: &str) -> (tempfile::TempDir, PathBuf) {
            let temp = tempfile::tempdir().unwrap();
            let profile = temp.path().join("profile");
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(profile.join("config.yaml"), config).unwrap();
            (temp, profile)
        }

        #[tokio::test]
        async fn browser_cdp_private_page_guard_fails_closed_for_browser_level_calls() {
            let evaluated = Arc::new(AtomicBool::new(false));
            let evaluated_ref = Arc::clone(&evaluated);
            let (endpoint, server) = spawn(Arc::new(move |message| {
                let method = message["method"].as_str().unwrap_or("");
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": [
                        {"targetId": "t1", "type": "page", "url": "https://1.1.1.1/"},
                        {"targetId": "t2", "type": "page", "url": "http://127.0.0.1:8080/secret"}
                    ]}),
                    "Runtime.evaluate" => {
                        evaluated_ref.store(true, Ordering::SeqCst);
                        json!({"result": {"value": "leaked", "type": "string"}})
                    }
                    "Page.navigate" => json!({"frameId": "f1"}),
                    "Target.attachToTarget" => json!({"sessionId": "s1"}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let (temp, profile) = fixture(&format!(
                "browser:\n  cdp_url: {endpoint}\n  allow_private_urls: false\n"
            ));
            let browser = Browser::new(&profile);
            let blocked: Value = serde_json::from_str(
                &browser
                    .browser_cdp(
                        &json!({"method": "Runtime.evaluate", "params": {"expression": "document.cookie"}}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(blocked["success"], false, "{blocked}");
            assert!(
                blocked["error"]
                    .as_str()
                    .unwrap()
                    .contains("page URL targets a private or internal address"),
                "{blocked}"
            );
            assert!(!evaluated.load(Ordering::SeqCst));

            let worker_blocked: Value = serde_json::from_str(
                &browser
                    .browser_cdp(
                        &json!({"method": "Runtime.evaluate", "target_id": "t1", "params": {"expression": "1"}}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            // Explicit public page target passes; this call goes through and evaluates.
            assert_eq!(worker_blocked["success"], true, "{worker_blocked}");
            assert!(evaluated.load(Ordering::SeqCst));

            // Allowed navigation method bypasses the private-page probe (its URL is guarded by cdp_guard).
            let nav: Value = serde_json::from_str(
                &browser
                    .browser_cdp(
                        &json!({"method": "Page.navigate", "params": {"url": "https://1.1.1.1/"}}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(nav["success"], true, "{nav}");

            // Probe failure (unreachable freshly) blocks fail closed with the unverified message.
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_cdp_calls_loopback_fake_cdp_and_blocks_private_navigation() {
            let (endpoint, server) = spawn(Arc::new(|message| {
                let method = message["method"].as_str().unwrap_or("");
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": [{"targetId": "t1", "type": "page", "url": "https://example.com/"}]}),
                    "Target.attachToTarget" => json!({"sessionId": "s1"}),
                    "Runtime.evaluate" => json!({"result": {"value": "ok", "type": "string"}}),
                    "Page.navigate" => json!({"frameId": "f1"}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let (temp, profile) = fixture(&format!(
                "browser:\n  cdp_url: {endpoint}\n  allow_private_urls: false\n"
            ));
            let browser = Browser::new(&profile);
            let targets: Value = serde_json::from_str(
                &browser
                    .browser_cdp(&json!({"method": "Target.getTargets", "params": {}}), None)
                    .await,
            )
            .unwrap();
            assert_eq!(targets["success"], true);
            assert_eq!(targets["result"]["targetInfos"][0]["targetId"], "t1");

            let blocked: Value = serde_json::from_str(
                &browser
                    .browser_cdp(
                        &json!({"method": "Page.navigate", "params": {"url": "http://127.0.0.1/"}}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(blocked["success"], false);
            assert!(blocked["error"].as_str().unwrap().contains("Blocked"));

            let metadata: Value = serde_json::from_str(
                &browser
                    .browser_cdp(
                        &json!({"method": "Runtime.evaluate", "params": {"expression": "fetch('http://169.254.169.254/')"}}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(metadata["success"], false);
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_exec_runs_bounded_helpers_against_loopback_cdp() {
            let (endpoint, server) = spawn(Arc::new(|message| {
                let method = message["method"].as_str().unwrap_or("");
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": [{"targetId": "t1", "type": "page", "url": "https://example.com/"}]}),
                    "Target.createTarget" => json!({"targetId": "t2"}),
                    "Target.attachToTarget" => json!({"sessionId": "s1"}),
                    "Runtime.evaluate" => json!({"result": {"value": "{\"url\":\"https://example.com/\",\"title\":\"Example\"}"}}),
                    "Page.captureScreenshot" => json!({"data": "iVBORw0KGgo="}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let (temp, profile) = fixture(&format!(
                "browser:\n  cdp_url: {endpoint}\n  allow_private_urls: true\n"
            ));
            let browser = Browser::new(&profile);
            let result: Value = serde_json::from_str(
                &browser
                    .browser_exec(
                        &json!({"code": "# open\nnew_tab(\"https://example.com\")\nprint(page_info())\nprint(capture_screenshot())", "session": "s1"}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(result["success"], true, "{result}");
            let output = result["output"].as_str().unwrap();
            assert!(output.contains("https://example.com"));
            assert!(output.contains("screenshot_path"));
            assert!(
                profile
                    .join("cache/browser-use/workspace/s1/screenshot-1.png")
                    .exists()
            );

            let blocked: Value = serde_json::from_str(
                &browser
                    .browser_exec(
                        &json!({"code": "new_tab(\"http://169.254.169.254/\")"}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(blocked["success"], false);
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_exec_persists_targets_and_supports_bounded_imports_expressions_screenshots()
         {
            let attached = Arc::new(Mutex::new(Vec::new()));
            let attached_for_server = Arc::clone(&attached);
            let image = crate::image_codec::RgbaImage::solid(200, 100, [1, 2, 3, 255]).unwrap();
            let png_b64 = BASE64.encode(crate::image_codec::encode_png(&image).unwrap());
            let (endpoint, server) = spawn(Arc::new(move |message| {
                let method = message["method"].as_str().unwrap_or("");
                if method == "Target.attachToTarget" {
                    attached_for_server.lock().unwrap().push(message["params"].clone());
                }
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": [
                        {"targetId": "t1", "type": "page", "url": "https://example.com/"},
                        {"targetId": "t2", "type": "page", "url": "https://example.com/page"}
                    ]}),
                    "Target.createTarget" => json!({"targetId": "t2"}),
                    "Target.attachToTarget" => json!({"sessionId": "s1"}),
                    "Runtime.evaluate" => json!({"result": {"value": "{\"url\":\"https://example.com/page\",\"title\":\"Example\"}"}}),
                    "Page.captureScreenshot" => json!({"data": png_b64}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let (temp, profile) = fixture(&format!(
                "browser:\n  cdp_url: {endpoint}\n  allow_private_urls: true\n"
            ));
            let browser = Browser::new(&profile);
            let result: Value = serde_json::from_str(
                &browser
                    .browser_exec(
                        &json!({
                            "code": "import json\nbase = \"https://example.com\"\nnew_tab(base + \"/page\")\nprint(base + \"/page\")\nprint(capture_screenshot(attach=true, max_dimension=64))",
                            "session": "persist"
                        }),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(result["success"], true, "{result}");
            let output = result["output"].as_str().unwrap();
            assert!(output.contains("https://example.com/page"), "{output}");
            assert!(output.contains("screenshot_path"), "{output}");
            assert!(output.contains("\"attached\":true"), "{output}");
            let manifest = profile.join("cache/browser-use/workspace/persist/.hermes-session.json");
            let stored: Value =
                serde_json::from_str(&std::fs::read_to_string(&manifest).unwrap()).unwrap();
            assert_eq!(stored["target_id"], "t2");
            // A fresh Browser instance (new process equivalent) reuses the persisted target.
            let second = Browser::new(&profile);
            let info: Value = serde_json::from_str(
                &second
                    .browser_exec(
                        &json!({"code": "print(page_info())", "session": "persist"}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(info["success"], true, "{info}");
            let targets: Vec<String> = attached
                .lock()
                .unwrap()
                .iter()
                .filter_map(|params| {
                    params
                        .get("targetId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
            assert!(targets.iter().any(|target| target == "t2"), "{targets:?}");

            let rejected: Value = serde_json::from_str(
                &browser
                    .browser_exec(&json!({"code": "import socket\nprint(1)"}), None)
                    .await,
            )
            .unwrap();
            assert_eq!(rejected["success"], false);
            assert!(
                rejected["error"]
                    .as_str()
                    .unwrap()
                    .contains("Unsupported import")
            );
            drop(temp);
            server.abort();
        }

        fn vault_fake_evaluate(expression: &str) -> Value {
            if expression == "window.location.href" {
                return json!("https://example.com/login");
            }
            if expression.contains("elements.forEach") {
                return json!(json!([
                    {"autocomplete": "username", "formIndex": 0, "index": 0, "label": "", "name": "user", "type": "text"},
                    {"autocomplete": "current-password", "formIndex": 0, "index": 1, "label": "", "name": "pw", "type": "password"}
                ]).to_string());
            }
            if expression.contains("iframe, frame, object, embed") {
                return json!(false);
            }
            if expression.contains("let filled = 0") {
                return json!({"filled": expression.matches("\"index\":").count()});
            }
            if expression.contains("let landed = 0;") {
                return json!({
                    "landed": expression.matches("\"index\":").count(),
                    "reverted": 0,
                    "missing": []
                });
            }
            if expression.contains("refused: \"focus_lost\"") {
                return json!({"focused": 0});
            }
            if expression.contains("unstamped") {
                return json!({"unstamped": true});
            }
            json!(null)
        }

        #[tokio::test]
        async fn browser_vault_enforces_exact_origin_and_fills_login() {
            let (endpoint, server) = spawn(Arc::new(|message| {
                let method = message["method"].as_str().unwrap_or("");
                if method == "Runtime.evaluate" {
                    let expression = message["params"]["expression"].as_str().unwrap_or("");
                    return (
                        json!({"result": {"result": {"value": vault_fake_evaluate(expression)}}}),
                        Vec::new(),
                    );
                }
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": [{"targetId": "t1", "type": "page", "url": "https://example.com/login"}]}),
                    "Target.attachToTarget" => json!({"sessionId": "s1"}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let (temp, profile) = fixture(&format!(
                "browser:\n  cdp_url: {endpoint}\n  allow_private_urls: true\n"
            ));
            vault::VaultStore::new(&profile)
                .add_login(
                    "login-1",
                    "Example",
                    "https://example.com",
                    "me@example.com",
                    "hunter2-secret",
                )
                .unwrap();
            let browser = Browser::new(&profile);
            let listed = browser.browser_vault(&json!({"action": "list"})).await;
            assert!(listed.contains("login-1"));
            assert!(!listed.contains("hunter2-secret"));
            let filled: Value = serde_json::from_str(
                &browser
                    .browser_vault(&json!({"action": "fill", "handle": "login-1"}))
                    .await,
            )
            .unwrap();
            assert_eq!(filled["success"], true, "{filled}");
            assert_eq!(filled["origin"], "https://example.com");
            assert_eq!(filled["filled_fields"], json!(["identifier", "password"]));
            assert!(!filled.to_string().contains("hunter2-secret"));
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_vault_browser_profile_handles_guard_origin_and_fail_closed_without_consent()
         {
            let (endpoint, server) = spawn(Arc::new(|message| {
                let method = message["method"].as_str().unwrap_or("");
                if method == "Runtime.evaluate" {
                    let expression = message["params"]["expression"].as_str().unwrap_or("");
                    return (
                        json!({"result": {"result": {"value": vault_fake_evaluate(expression)}}}),
                        Vec::new(),
                    );
                }
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": [{"targetId": "t1", "type": "page", "url": "https://example.com/login"}]}),
                    "Target.attachToTarget" => json!({"sessionId": "s1"}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let (temp, profile) = fixture(&format!(
                "browser:\n  cdp_url: {endpoint}\n  allow_private_urls: true\n"
            ));
            let browser = Browser::new(&profile);
            let handle = vault::browser_login_handle("https://example.com/login", "me@example.com");
            // enter_code knows the browser login has no saved authenticator key.
            let code: Value = serde_json::from_str(
                &browser
                    .browser_vault(&json!({"action": "enter_code", "handle": handle}))
                    .await,
            )
            .unwrap();
            assert_eq!(code["success"], false, "{code}");
            assert_eq!(code["error_type"], "no_otp", "{code}");
            // Fill passes the origin guard, then refuses because consent is off (never launching
            // a real-profile browser or cleaning snapshots from this path).
            let filled: Value = serde_json::from_str(
                &browser
                    .browser_vault(&json!({"action": "fill", "handle": handle}))
                    .await,
            )
            .unwrap();
            assert_eq!(filled["success"], false, "{filled}");
            assert_eq!(filled["error_type"], "browser_profile_disabled", "{filled}");
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_vault_save_login_prompts_masked_surface_stores_and_fills() {
            use crate::browser::vault::{SavedLoginPrompt, VaultPromptOutcome};

            let (endpoint, server) = spawn(Arc::new(|message| {
                let method = message["method"].as_str().unwrap_or("");
                if method == "Runtime.evaluate" {
                    let expression = message["params"]["expression"].as_str().unwrap_or("");
                    return (
                        json!({"result": {"result": {"value": vault_fake_evaluate(expression)}}}),
                        Vec::new(),
                    );
                }
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": [{"targetId": "t1", "type": "page", "url": "https://example.com/login"}]}),
                    "Target.attachToTarget" => json!({"sessionId": "s1"}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let (temp, profile) = fixture(&format!(
                "browser:\n  cdp_url: {endpoint}\n  allow_private_urls: true\n"
            ));

            // No prompt surface: fail closed without touching the vault.
            let headless = Browser::new(&profile);
            let refused: Value = serde_json::from_str(
                &headless
                    .browser_vault(&json!({"action": "save_login", "label": "Example"}))
                    .await,
            )
            .unwrap();
            assert_eq!(refused["success"], false, "{refused}");
            assert_eq!(refused["error_type"], "prompt_unavailable");
            assert!(refused.to_string().contains("hermes vault add"));

            let prompts = TestVaultPrompts::new(
                VaultPromptOutcome::Unavailable,
                VaultPromptOutcome::Unavailable,
            );
            prompts.set_save(VaultPromptOutcome::Answered(SavedLoginPrompt {
                identifier: "alice@example.com".to_owned(),
                password: "prompted-secret-pw".to_owned(),
            }));
            let browser = Browser::new(&profile).with_vault_prompts(prompts.clone());
            let saved: Value = serde_json::from_str(
                &browser
                    .browser_vault(&json!({"action": "save_login", "label": "Example"}))
                    .await,
            )
            .unwrap();
            assert_eq!(saved["success"], true, "{saved}");
            assert_eq!(saved["origin"], "https://example.com");
            assert_eq!(saved["identifier"], "alice@example.com");
            assert_eq!(saved["identifier_type"], "email");
            assert_eq!(saved["fill"]["success"], true, "{saved}");
            assert_eq!(
                saved["fill"]["filled_fields"],
                json!(["identifier", "password"])
            );
            assert!(!saved.to_string().contains("prompted-secret-pw"));
            let handle = saved["handle"].as_str().unwrap();
            let listed = browser.browser_vault(&json!({"action": "list"})).await;
            assert!(listed.contains(handle), "{listed}");
            assert!(!listed.contains("prompted-secret-pw"));
            assert_eq!(
                *prompts.calls.lock().unwrap(),
                vec!["save_login:https://example.com:example.com".to_owned()]
            );

            // A declined prompt stores nothing and returns save_declined.
            prompts.set_save(VaultPromptOutcome::Declined);
            let declined: Value = serde_json::from_str(
                &browser
                    .browser_vault(&json!({"action": "save_login"}))
                    .await,
            )
            .unwrap();
            assert_eq!(declined["success"], false, "{declined}");
            assert_eq!(declined["error_type"], "save_declined");
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_vault_selects_tab_matching_bound_origin_and_honors_human_lease() {
            use crate::browser::vault::VaultPromptOutcome;

            let sessions = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
            let sessions_for_server = Arc::clone(&sessions);
            let detached = Arc::new(Mutex::new(Vec::<String>::new()));
            let detached_for_server = Arc::clone(&detached);
            let (endpoint, server) = spawn(Arc::new(move |message| {
                let method = message["method"].as_str().unwrap_or("");
                let session = message
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if method == "Runtime.evaluate" {
                    sessions_for_server.lock().unwrap().push(session.clone());
                    let expression = message["params"]["expression"].as_str().unwrap_or("");
                    let value = if expression == "window.location.href" {
                        if session.as_deref() == Some("s-want") {
                            json!("https://example.com/login")
                        } else {
                            json!("https://other.example/")
                        }
                    } else {
                        vault_fake_evaluate(expression)
                    };
                    return (json!({"result": {"result": {"value": value}}}), Vec::new());
                }
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": [
                        {"targetId": "t-other", "type": "page", "url": "https://other.example/"},
                        {"targetId": "t-want", "type": "page", "url": "https://example.com/login"}
                    ]}),
                    "Target.attachToTarget" => {
                        let target = message["params"]["targetId"].as_str().unwrap_or("");
                        if target == "t-want" {
                            json!({"sessionId": "s-want"})
                        } else {
                            json!({"sessionId": "s-other"})
                        }
                    }
                    "Target.detachFromTarget" => {
                        detached_for_server.lock().unwrap().push(
                            message["params"]["sessionId"]
                                .as_str()
                                .unwrap_or("")
                                .to_owned(),
                        );
                        json!({})
                    }
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let (temp, profile) = fixture(&format!(
                "browser:\n  cdp_url: {endpoint}\n  allow_private_urls: true\n"
            ));
            vault::VaultStore::new(&profile)
                .add_login(
                    "login-1",
                    "Example",
                    "https://example.com",
                    "me@example.com",
                    "hunter2-secret",
                )
                .unwrap();

            // Fill attaches the tab whose origin matches even when another tab is listed first.
            let browser = Browser::new(&profile);
            let filled: Value = serde_json::from_str(
                &browser
                    .browser_vault(&json!({"action": "fill", "handle": "login-1"}))
                    .await,
            )
            .unwrap();
            assert_eq!(filled["success"], true, "{filled}");
            assert_eq!(filled["origin"], "https://example.com");
            assert_eq!(*detached.lock().unwrap(), vec!["s-other".to_owned()]);
            {
                let sessions = sessions.lock().unwrap();
                assert_eq!(sessions[0].as_deref(), Some("s-other"));
                assert!(
                    sessions
                        .iter()
                        .skip(1)
                        .all(|session| session.as_deref() == Some("s-want"))
                );
            }

            // Human-control lease fence refuses before any secret-bearing script runs.
            sessions.lock().unwrap().clear();
            let prompts = TestVaultPrompts::new(
                VaultPromptOutcome::Unavailable,
                VaultPromptOutcome::Unavailable,
            );
            prompts.set_lease(Err(
                "A human took over this desktop; retry once they hand back.".to_owned(),
            ));
            let fenced_browser = Browser::new(&profile).with_vault_prompts(prompts);
            let refused: Value = serde_json::from_str(
                &fenced_browser
                    .browser_vault(&json!({"action": "fill", "handle": "login-1"}))
                    .await,
            )
            .unwrap();
            assert_eq!(refused["success"], false, "{refused}");
            assert_eq!(refused["error_type"], "human_has_control");
            assert!(
                refused["error"]
                    .as_str()
                    .unwrap()
                    .contains("human took over")
            );
            // Origin check attached a matching tab, then refused before inspecting/filling fields.
            let sessions = sessions.lock().unwrap();
            assert!(
                sessions.len() <= 3,
                "secret-bearing scripts must not run after lease refusal: {sessions:?}"
            );
            drop(sessions);
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_cdp_frame_id_routes_through_live_supervisor_oopif_session() {
            let evaluate_sessions = Arc::new(Mutex::new(Vec::new()));
            let sessions_for_server = Arc::clone(&evaluate_sessions);
            let page_enables = Arc::new(AtomicU64::new(0));
            let enables_for_server = Arc::clone(&page_enables);
            let (endpoint, server) = spawn(Arc::new(move |message| {
                let method = message["method"].as_str().unwrap_or("");
                let session = message
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                match method {
                    "Target.getTargets" => (
                        json!({"result": {"targetInfos": [{"targetId": "t1", "type": "page", "url": "https://example.com/"}]}}),
                        Vec::new(),
                    ),
                    "Target.attachToTarget" => {
                        (json!({"result": {"sessionId": "s1"}}), Vec::new())
                    }
                    "Page.enable" if session.as_deref() == Some("s1") => {
                        enables_for_server.fetch_add(1, Ordering::SeqCst);
                        (
                            json!({"result": {}}),
                            vec![json!({
                                "method": "Target.attachedToTarget",
                                "sessionId": "s1",
                                "params": {
                                    "sessionId": "oopif-sess",
                                    "targetInfo": {
                                        "type": "iframe",
                                        "targetId": "f-oopif",
                                        "url": "https://embed.example/frame",
                                        "title": "Embedded"
                                    }
                                }
                            })],
                        )
                    }
                    "Runtime.evaluate" => {
                        if let Some(session) = &session {
                            sessions_for_server.lock().unwrap().push(session.clone());
                        }
                        (
                            json!({"result": {"result": {"value": "iframe-title", "type": "string"}}}),
                            Vec::new(),
                        )
                    }
                    _ => (json!({"result": {}}), Vec::new()),
                }
            }))
            .await;
            let (temp, profile) = fixture(&format!(
                "browser:\n  cdp_url: {endpoint}\n  allow_private_urls: true\n"
            ));
            let browser = Browser::new(&profile);
            let result: Value = serde_json::from_str(
                &browser
                    .browser_cdp(
                        &json!({
                            "method": "Runtime.evaluate",
                            "params": {"expression": "document.title"},
                            "frame_id": "f-oopif"
                        }),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(result["success"], true, "{result}");
            assert_eq!(result["frame_id"], "f-oopif");
            assert_eq!(result["session_id"], "oopif-sess");
            assert_eq!(result["result"]["result"]["value"], "iframe-title");
            assert_eq!(
                *evaluate_sessions.lock().unwrap(),
                vec!["oopif-sess".to_owned()]
            );
            assert_eq!(page_enables.load(Ordering::SeqCst), 1);
            drop(temp);
            server.abort();
        }

        struct VaultFakeRunner {
            outputs: Mutex<
                std::collections::VecDeque<hermes_config::secret_sources::command::CommandOutput>,
            >,
            requests: Mutex<Vec<hermes_config::secret_sources::command::CommandRequest>>,
        }

        impl hermes_config::secret_sources::command::CommandRunner for VaultFakeRunner {
            fn run(
                &self,
                request: &hermes_config::secret_sources::command::CommandRequest,
            ) -> hermes_config::secret_sources::command::CommandOutput {
                self.requests.lock().unwrap().push(request.clone());
                let mut outputs = self.outputs.lock().unwrap();
                if outputs.len() > 1 {
                    outputs.pop_front().unwrap()
                } else {
                    outputs.front().cloned().unwrap_or_else(|| {
                        hermes_config::secret_sources::command::CommandOutput {
                            status: 1,
                            stdout: Vec::new(),
                            stderr: b"no reply".to_vec(),
                            timed_out: false,
                            stdout_capped: false,
                            stderr_capped: false,
                            spawn_error: None,
                        }
                    })
                }
            }
        }

        fn vault_output(stdout: &str) -> hermes_config::secret_sources::command::CommandOutput {
            hermes_config::secret_sources::command::CommandOutput {
                status: 0,
                stdout: stdout.as_bytes().to_vec(),
                stderr: Vec::new(),
                timed_out: false,
                stdout_capped: false,
                stderr_capped: false,
                spawn_error: None,
            }
        }

        #[tokio::test]
        async fn browser_vault_lists_and_fills_unlocked_external_manager_handle() {
            let list_json = r#"[{"id":"item1","type":1,"name":"Example","creationDate":"2026-01-01T00:00:00Z","login":{"username":"me@example.com","uris":[{"uri":"https://example.com/login"}]}}]"#;
            let runner = Arc::new(VaultFakeRunner {
                outputs: Mutex::new(
                    vec![
                        vault_output("bw-session-token\n"),
                        vault_output(list_json),
                        vault_output(list_json),
                        vault_output(list_json),
                        vault_output("external-secret-pw\n"),
                    ]
                    .into(),
                ),
                requests: Mutex::new(Vec::new()),
            });
            let (endpoint, server) = spawn(Arc::new(|message| {
                let method = message["method"].as_str().unwrap_or("");
                if method == "Runtime.evaluate" {
                    let expression = message["params"]["expression"].as_str().unwrap_or("");
                    return (
                        json!({"result": {"result": {"value": vault_fake_evaluate(expression)}}}),
                        Vec::new(),
                    );
                }
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": [{"targetId": "t1", "type": "page", "url": "https://example.com/login"}]}),
                    "Target.attachToTarget" => json!({"sessionId": "s1"}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let temp = tempfile::tempdir().unwrap();
            let profile = temp.path().join("profile");
            std::fs::create_dir_all(&profile).unwrap();
            let bw = temp.path().join("bw");
            std::fs::write(&bw, "#!/bin/sh\n").unwrap();
            std::fs::write(
                profile.join("config.yaml"),
                format!(
                    "browser:\n  cdp_url: {endpoint}\n  allow_private_urls: true\nvault:\n  bitwarden:\n    binary_path: {}\n",
                    bw.display()
                ),
            )
            .unwrap();
            let runtime = hermes_config::vault::VaultRuntime::with_runner(runner.clone());
            runtime.unlock(&profile, "bitwarden", "master-pw").unwrap();
            let browser = Browser::new(&profile).with_vault_runtime(Arc::new(runtime));
            let listed: Value =
                serde_json::from_str(&browser.browser_vault(&json!({"action": "list"})).await)
                    .unwrap();
            assert_eq!(listed["success"], true, "{listed}");
            assert_eq!(listed["items"][0]["handle"], "bw:item1");
            assert_eq!(listed["items"][0]["backend"], "bitwarden");
            assert!(!listed.to_string().contains("external-secret-pw"));
            let filled: Value = serde_json::from_str(
                &browser
                    .browser_vault(&json!({"action": "fill", "handle": "bw:item1"}))
                    .await,
            )
            .unwrap();
            assert_eq!(filled["success"], true, "{filled}");
            assert_eq!(filled["origin"], "https://example.com");
            assert!(!filled.to_string().contains("external-secret-pw"));
            let requests = runner.requests.lock().unwrap();
            assert!(
                requests.iter().all(|request| !request
                    .args
                    .iter()
                    .any(|arg| arg.contains("external-secret-pw"))),
                "{requests:?}"
            );
            drop(temp);
            server.abort();
        }

        struct TestVaultPrompts {
            payment: crate::browser::vault::VaultPromptOutcome<()>,
            unlock: crate::browser::vault::VaultPromptOutcome<String>,
            save: Mutex<
                crate::browser::vault::VaultPromptOutcome<crate::browser::vault::SavedLoginPrompt>,
            >,
            lease: Mutex<Result<(), String>>,
            epoch: AtomicU64,
            bump_on_payment: AtomicBool,
            calls: Mutex<Vec<String>>,
        }

        impl TestVaultPrompts {
            fn new(
                payment: crate::browser::vault::VaultPromptOutcome<()>,
                unlock: crate::browser::vault::VaultPromptOutcome<String>,
            ) -> Arc<Self> {
                Arc::new(Self {
                    payment,
                    unlock,
                    save: Mutex::new(crate::browser::vault::VaultPromptOutcome::Unavailable),
                    lease: Mutex::new(Ok(())),
                    epoch: AtomicU64::new(0),
                    bump_on_payment: AtomicBool::new(false),
                    calls: Mutex::new(Vec::new()),
                })
            }

            fn set_save(
                &self,
                outcome: crate::browser::vault::VaultPromptOutcome<
                    crate::browser::vault::SavedLoginPrompt,
                >,
            ) {
                *self.save.lock().unwrap() = outcome;
            }

            fn set_lease(&self, outcome: Result<(), String>) {
                *self.lease.lock().unwrap() = outcome;
            }

            fn bump_epoch_on_payment(&self) {
                self.bump_on_payment.store(true, Ordering::SeqCst);
            }
        }

        impl crate::browser::vault::VaultPromptSurface for TestVaultPrompts {
            fn unlock(
                &self,
                backend: &str,
                display_name: &str,
            ) -> crate::browser::vault::VaultPromptOutcome<String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("unlock:{backend}:{display_name}"));
                self.unlock.clone()
            }

            fn confirm_payment(
                &self,
                label: &str,
                origin: &str,
            ) -> crate::browser::vault::VaultPromptOutcome<()> {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("confirm_payment:{label}:{origin}"));
                if self.bump_on_payment.load(Ordering::SeqCst) {
                    self.epoch.fetch_add(1, Ordering::SeqCst);
                }
                self.payment.clone()
            }

            fn save_login(
                &self,
                origin: &str,
                host: &str,
            ) -> crate::browser::vault::VaultPromptOutcome<crate::browser::vault::SavedLoginPrompt>
            {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("save_login:{origin}:{host}"));
                self.save.lock().unwrap().clone()
            }

            fn human_lease(&self) -> Result<(), String> {
                self.lease.lock().unwrap().clone()
            }

            fn human_lease_epoch(&self) -> u64 {
                self.epoch.load(Ordering::SeqCst)
            }
        }

        fn checkout_server(
            controls: Value,
            origin: &'static str,
            evaluations: Arc<Mutex<Vec<String>>>,
        ) -> impl Fn(&Value) -> (Value, Vec<Value>) + Send + Sync {
            move |message| {
                let method = message["method"].as_str().unwrap_or("");
                if method == "Runtime.evaluate" {
                    let expression = message["params"]["expression"].as_str().unwrap_or("");
                    evaluations.lock().unwrap().push(expression.to_owned());
                    let value = if expression == "window.location.href" {
                        json!(origin)
                    } else if expression.contains("elements.forEach") {
                        json!(controls.to_string())
                    } else if expression.contains("iframe, frame, object, embed") {
                        json!(false)
                    } else if expression.contains("let filled = 0") {
                        json!({"filled": expression.matches("\"index\":").count()})
                    } else if expression.contains("let landed = 0;") {
                        json!({
                            "landed": expression.matches("\"index\":").count(),
                            "reverted": 0,
                            "missing": []
                        })
                    } else if expression.contains("unstamped") {
                        json!({"unstamped": true})
                    } else {
                        Value::Null
                    };
                    return (json!({"result": {"result": {"value": value}}}), Vec::new());
                }
                let result = match method {
                    "Target.getTargets" => {
                        json!({"targetInfos": [{"targetId": "t1", "type": "page", "url": origin}]})
                    }
                    "Target.attachToTarget" => json!({"sessionId": "s1"}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }
        }

        #[tokio::test]
        async fn browser_vault_payment_fill_requires_confirmation_and_address_fill_does_not() {
            use crate::browser::vault::VaultPromptOutcome;

            let evaluations = Arc::new(Mutex::new(Vec::new()));
            let payment_controls = json!([
                {"autocomplete": "cc-number", "formIndex": 0, "index": 0, "label": "Card number", "name": "card", "type": "text"},
                {"autocomplete": "cc-csc", "formIndex": 0, "index": 1, "label": "CVC", "name": "cvc", "type": "text"},
                {"autocomplete": "cc-exp", "formIndex": 0, "index": 2, "label": "Expiry", "name": "exp", "type": "text"}
            ]);
            let eval_ref = Arc::clone(&evaluations);
            let (endpoint, server) = spawn(Arc::new(checkout_server(
                payment_controls,
                "https://shop.example.com/checkout",
                eval_ref,
            )))
            .await;
            let (temp, profile) = fixture(&format!(
                "browser:\n  cdp_url: {endpoint}\n  allow_private_urls: true\n"
            ));
            let store = hermes_config::vault::VaultStore::new(&profile);
            let card = store
                .add_item(
                    "payment",
                    "Visa",
                    &json!({
                        "card_number": "4111111111111111",
                        "exp_month": "12",
                        "exp_year": "2030",
                        "cvc": "123"
                    }),
                    Some("https://shop.example.com"),
                )
                .unwrap();

            let refused_prompts = TestVaultPrompts::new(
                VaultPromptOutcome::Declined,
                VaultPromptOutcome::Unavailable,
            );
            let refused_browser =
                Browser::new(&profile).with_vault_prompts(refused_prompts.clone());
            let refused: Value = serde_json::from_str(
                &refused_browser
                    .browser_vault(&json!({"action": "fill", "handle": card.id}))
                    .await,
            )
            .unwrap();
            assert_eq!(refused["success"], false, "{refused}");
            assert_eq!(refused["error_type"], "payment_declined");
            assert_eq!(
                refused_prompts.calls.lock().unwrap().as_slice(),
                &["confirm_payment:Visa:https://shop.example.com".to_owned()]
            );
            assert!(
                evaluations
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|expression| !expression.contains("let filled = 0")),
                "declined card must not reach the page write"
            );

            let accepted_prompts = TestVaultPrompts::new(
                VaultPromptOutcome::Answered(()),
                VaultPromptOutcome::Unavailable,
            );
            let browser = Browser::new(&profile).with_vault_prompts(accepted_prompts.clone());
            let filled: Value = serde_json::from_str(
                &browser
                    .browser_vault(&json!({"action": "fill", "handle": card.id}))
                    .await,
            )
            .unwrap();
            assert_eq!(filled["success"], true, "{filled}");
            assert_eq!(filled["kind"], "payment");
            assert_eq!(filled["filled_fields"], 3);
            assert_eq!(filled["fields"], json!(["cc-csc", "cc-exp", "cc-number"]));
            assert!(!filled.to_string().contains("4111111111111111"));
            assert!(!filled.to_string().contains("123"));
            assert_eq!(accepted_prompts.calls.lock().unwrap().len(), 1);

            // A human takeover during the prompt bumps the lease epoch: the in-flight result is
            // discarded as human_has_control even if the lease is free when the fill completes.
            let takeover_prompts = TestVaultPrompts::new(
                VaultPromptOutcome::Answered(()),
                VaultPromptOutcome::Unavailable,
            );
            takeover_prompts.bump_epoch_on_payment();
            let takeover_browser =
                Browser::new(&profile).with_vault_prompts(takeover_prompts.clone());
            let discarded: Value = serde_json::from_str(
                &takeover_browser
                    .browser_vault(&json!({"action": "fill", "handle": card.id}))
                    .await,
            )
            .unwrap();
            assert_eq!(discarded["success"], false, "{discarded}");
            assert_eq!(discarded["error_type"], "human_has_control", "{discarded}");
            assert!(
                discarded["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("discarded"),
                "{discarded}"
            );
            assert_eq!(takeover_prompts.calls.lock().unwrap().len(), 1);
            drop(temp);
            server.abort();

            // Address fills need no payment confirmation, still enforce the origin binding and
            // write only through the guarded JS path.
            let address_evaluations = Arc::new(Mutex::new(Vec::new()));
            let address_controls = json!([
                {"autocomplete": "address-line1", "formIndex": 0, "index": 0, "label": "Street", "name": "street", "type": "text"},
                {"autocomplete": "address-level2", "formIndex": 0, "index": 1, "label": "City", "name": "city", "type": "text"},
                {"autocomplete": "postal-code", "formIndex": 0, "index": 2, "label": "ZIP", "name": "zip", "type": "text"},
                {"autocomplete": "country", "formIndex": 0, "index": 3, "label": "Country", "name": "country", "type": "text"}
            ]);
            let address_ref = Arc::clone(&address_evaluations);
            let (address_endpoint, address_server) = spawn(Arc::new(checkout_server(
                address_controls,
                "https://shop.example.com/address",
                address_ref,
            )))
            .await;
            let (temp2, profile2) = fixture(&format!(
                "browser:\n  cdp_url: {address_endpoint}\n  allow_private_urls: true\n"
            ));
            let store2 = hermes_config::vault::VaultStore::new(&profile2);
            let address = store2
                .add_item(
                    "address",
                    "Home",
                    &json!({
                        "address_line1": "1 Main St",
                        "city": "Springfield",
                        "postal_code": "ZIP9X8Q",
                        "country": "US"
                    }),
                    Some("https://shop.example.com"),
                )
                .unwrap();
            let prompts = TestVaultPrompts::new(
                VaultPromptOutcome::Declined,
                VaultPromptOutcome::Unavailable,
            );
            let browser2 = Browser::new(&profile2).with_vault_prompts(prompts.clone());
            let filled: Value = serde_json::from_str(
                &browser2
                    .browser_vault(&json!({"action": "fill", "handle": address.id}))
                    .await,
            )
            .unwrap();
            assert_eq!(filled["success"], true, "{filled}");
            assert_eq!(filled["kind"], "address");
            assert_eq!(filled["filled_fields"], 4);
            assert_eq!(
                filled["fields"],
                json!([
                    "address-level2",
                    "address-line1",
                    "country-name",
                    "postal-code"
                ])
            );
            assert!(prompts.calls.lock().unwrap().is_empty());
            assert!(!filled.to_string().contains("1 Main St"));
            drop(temp2);
            address_server.abort();
        }

        #[tokio::test]
        async fn browser_vault_unlock_prompts_for_master_password_and_fails_closed_without_surface()
        {
            use crate::browser::vault::VaultPromptOutcome;

            let list_json = r#"[{"id":"item1","type":1,"name":"Example","creationDate":"2026-01-01T00:00:00Z","login":{"username":"me@example.com","uris":[{"uri":"https://example.com/login"}]}}]"#;
            let runner = Arc::new(VaultFakeRunner {
                outputs: Mutex::new(
                    vec![
                        vault_output("bw-session-token\n"),
                        vault_output(list_json),
                        vault_output(list_json),
                        vault_output("external-secret-pw\n"),
                    ]
                    .into(),
                ),
                requests: Mutex::new(Vec::new()),
            });
            let (endpoint, server) = spawn(Arc::new(|message| {
                let method = message["method"].as_str().unwrap_or("");
                if method == "Runtime.evaluate" {
                    let expression = message["params"]["expression"].as_str().unwrap_or("");
                    return (
                        json!({"result": {"result": {"value": vault_fake_evaluate(expression)}}}),
                        Vec::new(),
                    );
                }
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": [{"targetId": "t1", "type": "page", "url": "https://example.com/login"}]}),
                    "Target.attachToTarget" => json!({"sessionId": "s1"}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let temp = tempfile::tempdir().unwrap();
            let profile = temp.path().join("profile");
            std::fs::create_dir_all(&profile).unwrap();
            let bw = temp.path().join("bw");
            std::fs::write(&bw, "#!/bin/sh\n").unwrap();
            std::fs::write(
                profile.join("config.yaml"),
                format!(
                    "browser:\n  cdp_url: {endpoint}\n  allow_private_urls: true\nvault:\n  bitwarden:\n    binary_path: {}\n",
                    bw.display()
                ),
            )
            .unwrap();
            let runtime = Arc::new(hermes_config::vault::VaultRuntime::with_runner(
                runner.clone(),
            ));

            // No prompt surface: unlock is refused as unavailable, never guessed, and no CLI runs.
            let unavailable = TestVaultPrompts::new(
                VaultPromptOutcome::Declined,
                VaultPromptOutcome::Unavailable,
            );
            let browser = Browser::new(&profile)
                .with_vault_runtime(Arc::clone(&runtime))
                .with_vault_prompts(unavailable.clone());
            let refused: Value = serde_json::from_str(
                &browser
                    .browser_vault(&json!({"action": "unlock", "backend": "bitwarden"}))
                    .await,
            )
            .unwrap();
            assert_eq!(refused["success"], false, "{refused}");
            assert_eq!(refused["error_type"], "unlock_unavailable");
            assert!(runner.requests.lock().unwrap().is_empty());
            assert_eq!(unavailable.calls.lock().unwrap().len(), 1);

            // With a prompt, the master password goes only to the child env (never argv) and fill
            // automatically asks to unlock a locked external manager before resolving its secret.
            let prompts = TestVaultPrompts::new(
                VaultPromptOutcome::Declined,
                VaultPromptOutcome::Answered("master-pw".to_owned()),
            );
            let browser = Browser::new(&profile)
                .with_vault_runtime(Arc::clone(&runtime))
                .with_vault_prompts(prompts.clone());
            let filled: Value = serde_json::from_str(
                &browser
                    .browser_vault(&json!({"action": "fill", "handle": "bw:item1"}))
                    .await,
            )
            .unwrap();
            assert_eq!(filled["success"], true, "{filled}");
            assert_eq!(filled["origin"], "https://example.com");
            assert!(!filled.to_string().contains("external-secret-pw"));
            assert_eq!(
                prompts.calls.lock().unwrap().as_slice(),
                &["unlock:bitwarden:Bitwarden".to_owned()]
            );
            {
                let requests = runner.requests.lock().unwrap();
                assert!(
                    requests.iter().all(|request| {
                        !request.args.iter().any(|arg| {
                            arg.contains("master-pw") || arg.contains("external-secret-pw")
                        })
                    }),
                    "{requests:?}"
                );
                assert!(requests.iter().any(|request| {
                    request.env.get("HERMES_BW_MASTER").map(String::as_str) == Some("master-pw")
                }));
            }

            let again: Value = serde_json::from_str(
                &browser
                    .browser_vault(&json!({"action": "unlock", "backend": "bitwarden"}))
                    .await,
            )
            .unwrap();
            assert_eq!(again["success"], true, "{again}");
            assert_eq!(again["already_unlocked"], true);
            assert_eq!(prompts.calls.lock().unwrap().len(), 1);
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_exec_wires_cloud_session_lifecycle_into_endpoint() {
            let (endpoint, server) = spawn(Arc::new(|_message| {
                (json!({"result": {"targetInfos": []}}), Vec::new())
            }))
            .await;
            let temp = tempfile::tempdir().unwrap();
            let profile = temp.path().join("profile");
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(
                profile.join("config.yaml"),
                "browser:\n  cloud_provider: browser-use\n",
            )
            .unwrap();
            std::fs::write(profile.join(".env"), "BROWSER_USE_API_KEY=bu-key\n").unwrap();
            let api = Arc::new(cloud::FakeCloudApi::new(vec![
                cloud::ApiResponse::ok_json(json!({
                    "id": "bu-1",
                    "cdpUrl": endpoint,
                    "timeoutAt": "2999-01-01T00:00:00Z"
                })),
                cloud::ApiResponse::ok_json(json!({})),
            ]));
            let browser = Browser::new(&profile).with_cloud_api(api.clone());
            let first: Value = serde_json::from_str(
                &browser
                    .browser_exec(&json!({"code": "print('ok')", "session": "cloud"}), None)
                    .await,
            )
            .unwrap();
            assert_eq!(first["success"], true, "{first}");
            assert_eq!(first["output"], "ok");
            assert_eq!(api.requests().len(), 1);
            assert_eq!(api.requests()[0].method, "POST");
            let second: Value = serde_json::from_str(
                &browser
                    .browser_exec(&json!({"code": "print('again')"}), None)
                    .await,
            )
            .unwrap();
            assert_eq!(second["success"], true, "{second}");
            assert_eq!(api.requests().len(), 1);
            assert!(browser.release_cloud_session().unwrap());
            assert!(!browser.release_cloud_session().unwrap());
            assert_eq!(api.requests().len(), 2);
            assert_eq!(api.requests()[1].method, "PATCH");
            drop(temp);
            server.abort();
        }

        struct FakeSessionLauncher {
            real_result: Mutex<
                Option<Result<Option<crate::browser::session_launch::SessionLaunch>, String>>,
            >,
            fresh_result:
                Mutex<Option<Result<crate::browser::session_launch::SessionLaunch, String>>>,
            calls: Mutex<Vec<String>>,
        }

        struct FlagKeepalive(Arc<AtomicBool>);

        impl crate::browser::session_launch::SessionKeepalive for FlagKeepalive {
            fn stop(&self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        impl FakeSessionLauncher {
            fn new(
                real: Result<Option<crate::browser::session_launch::SessionLaunch>, String>,
                fresh: Result<crate::browser::session_launch::SessionLaunch, String>,
            ) -> Self {
                Self {
                    real_result: Mutex::new(Some(real)),
                    fresh_result: Mutex::new(Some(fresh)),
                    calls: Mutex::new(Vec::new()),
                }
            }

            fn with_keepalive(
                endpoint: &str,
                flag: &Arc<AtomicBool>,
            ) -> crate::browser::session_launch::SessionLaunch {
                crate::browser::session_launch::SessionLaunch {
                    cdp_url: endpoint.to_owned(),
                    keepalive: Some(Arc::new(FlagKeepalive(Arc::clone(flag)))),
                }
            }
        }

        #[async_trait::async_trait]
        impl crate::browser::session_launch::SessionBrowserLauncher for FakeSessionLauncher {
            async fn launch_real_profile(
                &self,
                _profile: &std::path::Path,
                _settings: &BrowserSettings,
            ) -> Result<Option<crate::browser::session_launch::SessionLaunch>, String> {
                self.calls.lock().unwrap().push("real".to_owned());
                self.real_result.lock().unwrap().take().unwrap_or(Ok(None))
            }

            async fn launch_fresh(
                &self,
                _profile: &std::path::Path,
                _settings: &BrowserSettings,
                _session_key: &str,
            ) -> Result<crate::browser::session_launch::SessionLaunch, String> {
                self.calls.lock().unwrap().push("fresh".to_owned());
                match self.fresh_result.lock().unwrap().take() {
                    Some(result) => result,
                    None => Err("no scripted fresh launch".to_owned()),
                }
            }
        }

        struct HybridLauncher {
            endpoint: String,
            calls: Mutex<Vec<String>>,
        }

        #[async_trait::async_trait]
        impl crate::browser::session_launch::SessionBrowserLauncher for HybridLauncher {
            async fn launch_real_profile(
                &self,
                _profile: &std::path::Path,
                _settings: &BrowserSettings,
            ) -> Result<Option<crate::browser::session_launch::SessionLaunch>, String> {
                self.calls.lock().unwrap().push("real".to_owned());
                Ok(None)
            }

            async fn launch_fresh(
                &self,
                _profile: &std::path::Path,
                _settings: &BrowserSettings,
                session_key: &str,
            ) -> Result<crate::browser::session_launch::SessionLaunch, String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("fresh:{session_key}"));
                Ok(crate::browser::session_launch::SessionLaunch::endpoint(
                    self.endpoint.clone(),
                ))
            }
        }

        #[tokio::test]
        async fn browser_exec_routes_private_urls_to_hybrid_local_sidecar_under_cloud_provider() {
            let (endpoint, server) = spawn(Arc::new(|message| {
                let method = message["method"].as_str().unwrap_or("");
                let result = match method {
                    "Target.createTarget" => json!({"targetId": "t-sidecar"}),
                    "Target.getTargets" => json!({"targetInfos": []}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let temp = tempfile::tempdir().unwrap();
            let profile = temp.path().join("profile");
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(
                profile.join("config.yaml"),
                "browser:\n  cloud_provider: browserbase\n  auto_local_for_private_urls: true\n",
            )
            .unwrap();
            std::fs::write(
                profile.join(".env"),
                "BROWSERBASE_API_KEY=bb-key\nBROWSERBASE_PROJECT_ID=proj-1\n",
            )
            .unwrap();
            let api = Arc::new(cloud::FakeCloudApi::new(vec![]));
            let launcher = Arc::new(HybridLauncher {
                endpoint: endpoint.clone(),
                calls: Mutex::new(Vec::new()),
            });
            let browser = Browser::new(&profile)
                .with_cloud_api(api.clone())
                .with_session_launcher(launcher.clone());
            let first: Value = serde_json::from_str(
                &browser
                    .browser_exec(
                        &json!({"code": "new_tab(\"http://127.0.0.1:8080/admin\")", "session": "work"}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(first["success"], true, "{first}");
            assert!(
                api.requests().is_empty(),
                "hybrid sidecar must not create a cloud session"
            );
            assert_eq!(
                launcher.calls.lock().unwrap().as_slice(),
                &["fresh:work::local".to_owned()]
            );
            // A second private call on the same session reuses the sidecar launch.
            let second: Value = serde_json::from_str(
                &browser
                    .browser_exec(
                        &json!({"code": "new_tab(\"http://10.0.0.4/status\")", "session": "work"}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(second["success"], true, "{second}");
            assert_eq!(launcher.calls.lock().unwrap().len(), 1);
            assert!(api.requests().is_empty());
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_exec_private_url_sidecar_can_be_disabled_or_yield_to_cdp_override() {
            let (endpoint, server) = spawn(Arc::new(|_message| {
                (json!({"result": {"targetId": "t1"}}), Vec::new())
            }))
            .await;
            let temp = tempfile::tempdir().unwrap();
            let profile = temp.path().join("profile");
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(
                profile.join("config.yaml"),
                "browser:\n  cloud_provider: browserbase\n  auto_local_for_private_urls: false\n",
            )
            .unwrap();
            std::fs::write(
                profile.join(".env"),
                "BROWSERBASE_API_KEY=bb-key\nBROWSERBASE_PROJECT_ID=proj-1\n",
            )
            .unwrap();
            let api = Arc::new(cloud::FakeCloudApi::new(vec![]));
            let launcher = Arc::new(HybridLauncher {
                endpoint: endpoint.clone(),
                calls: Mutex::new(Vec::new()),
            });
            let browser = Browser::new(&profile)
                .with_cloud_api(api.clone())
                .with_session_launcher(launcher.clone());
            let blocked: Value = serde_json::from_str(
                &browser
                    .browser_exec(
                        &json!({"code": "new_tab(\"http://127.0.0.1:8080/admin\")"}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(blocked["success"], false, "{blocked}");
            assert!(
                blocked["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("private or internal"),
                "{blocked}"
            );
            assert!(launcher.calls.lock().unwrap().is_empty());
            assert!(api.requests().is_empty());

            // A configured CDP override owns the whole session even with auto-local on.
            std::fs::write(
                profile.join("config.yaml"),
                format!(
                    "browser:\n  cloud_provider: browserbase\n  auto_local_for_private_urls: true\n  cdp_url: {endpoint}\n"
                ),
            )
            .unwrap();
            let browser = Browser::new(&profile).with_cloud_api(api.clone());
            let blocked: Value = serde_json::from_str(
                &browser
                    .browser_exec(
                        &json!({"code": "new_tab(\"http://127.0.0.1:8080/admin\")"}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(blocked["success"], false, "{blocked}");
            assert!(
                blocked["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("private or internal"),
                "{blocked}"
            );
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_exec_retries_closed_cloud_session_with_fresh_provider_session() {
            let (endpoint, server) = spawn(Arc::new(|message| {
                let method = message["method"].as_str().unwrap_or("");
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": []}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let closed_address = closed.local_addr().unwrap();
            drop(closed);
            let dead_endpoint = format!("ws://{closed_address}/devtools/browser/closed-session");
            let temp = tempfile::tempdir().unwrap();
            let profile = temp.path().join("profile");
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(
                profile.join("config.yaml"),
                "browser:\n  cloud_provider: browser-use\n",
            )
            .unwrap();
            std::fs::write(profile.join(".env"), "BROWSER_USE_API_KEY=bu-key\n").unwrap();
            let api = Arc::new(cloud::FakeCloudApi::new(vec![
                cloud::ApiResponse::ok_json(json!({
                    "id": "bu-old",
                    "cdpUrl": dead_endpoint,
                    "timeoutAt": "2999-01-01T00:00:00Z"
                })),
                cloud::ApiResponse::ok_json(json!({})),
                cloud::ApiResponse::ok_json(json!({
                    "id": "bu-new",
                    "cdpUrl": endpoint,
                    "timeoutAt": "2999-01-01T00:00:00Z"
                })),
            ]));
            let browser = Browser::new(&profile).with_cloud_api(api.clone());
            let result: Value = serde_json::from_str(
                &browser
                    .browser_exec(&json!({"code": "print('ok')", "session": "cloud"}), None)
                    .await,
            )
            .unwrap();
            assert_eq!(result["success"], true, "{result}");
            assert_eq!(result["output"], "ok");
            let requests = api.requests();
            assert_eq!(requests.len(), 3, "{requests:?}");
            assert_eq!(requests[0].method, "POST");
            assert_eq!(requests[1].method, "PATCH");
            assert!(requests[1].url.contains("/browsers/bu-old"));
            assert_eq!(requests[2].method, "POST");
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_exec_launches_real_profile_session_once_and_reuses_endpoint() {
            let (endpoint, server) = spawn(Arc::new(|_message| {
                (json!({"result": {"targetInfos": []}}), Vec::new())
            }))
            .await;
            let temp = tempfile::tempdir().unwrap();
            let profile = temp.path().join("profile");
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(
                profile.join("config.yaml"),
                "browser:\n  use_real_profile: true\n  allow_private_urls: true\n",
            )
            .unwrap();
            let keepalive = Arc::new(AtomicBool::new(false));
            let real = FakeSessionLauncher::with_keepalive(&endpoint, &keepalive);
            let launcher = Arc::new(FakeSessionLauncher::new(
                Ok(Some(real)),
                Err("fresh browser must not be launched".to_owned()),
            ));
            let browser = Browser::new(&profile).with_session_launcher(launcher.clone());
            let first: Value = serde_json::from_str(
                &browser
                    .browser_exec(&json!({"code": "print('real')", "session": "work"}), None)
                    .await,
            )
            .unwrap();
            assert_eq!(first["success"], true, "{first}");
            assert_eq!(first["output"], "real");
            assert!(first.get("real_profile_unavailable").is_none(), "{first}");
            let second: Value = serde_json::from_str(
                &browser
                    .browser_exec(&json!({"code": "print('again')", "session": "work"}), None)
                    .await,
            )
            .unwrap();
            assert_eq!(second["success"], true, "{second}");
            assert_eq!(*launcher.calls.lock().unwrap(), vec!["real".to_owned()]);
            assert!(!keepalive.load(Ordering::SeqCst));
            drop(browser);
            assert!(keepalive.load(Ordering::SeqCst));
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_exec_real_profile_failure_falls_back_to_fresh_with_note_once() {
            let (endpoint, server) = spawn(Arc::new(|_message| {
                (json!({"result": {"targetInfos": []}}), Vec::new())
            }))
            .await;
            let temp = tempfile::tempdir().unwrap();
            let profile = temp.path().join("profile");
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(
                profile.join("config.yaml"),
                "browser:\n  use_real_profile: true\n  allow_private_urls: true\n",
            )
            .unwrap();
            let fresh_keepalive = Arc::new(AtomicBool::new(false));
            let fresh = FakeSessionLauncher::with_keepalive(&endpoint, &fresh_keepalive);
            let launcher = Arc::new(FakeSessionLauncher::new(
                Err("browser.use_real_profile is on, but chrome is running and has its profile locked".to_owned()),
                Ok(fresh),
            ));
            let browser = Browser::new(&profile).with_session_launcher(launcher.clone());
            let first: Value = serde_json::from_str(
                &browser
                    .browser_exec(
                        &json!({"code": "print('fresh')", "session": "fallback"}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(first["success"], true, "{first}");
            let note = first["real_profile_unavailable"].as_str().unwrap();
            assert!(note.contains("profile locked"), "{note}");
            assert!(
                note.contains("Using a fresh browser without the user's logins"),
                "{note}"
            );
            let second: Value = serde_json::from_str(
                &browser
                    .browser_exec(
                        &json!({"code": "print('fresh2')", "session": "fallback"}),
                        None,
                    )
                    .await,
            )
            .unwrap();
            assert_eq!(second["success"], true, "{second}");
            assert!(second.get("real_profile_unavailable").is_none(), "{second}");
            assert_eq!(
                *launcher.calls.lock().unwrap(),
                vec!["real".to_owned(), "fresh".to_owned()]
            );
            drop(browser);
            assert!(fresh_keepalive.load(Ordering::SeqCst));
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_exec_reports_both_real_profile_and_fresh_fallback_failures() {
            let temp = tempfile::tempdir().unwrap();
            let profile = temp.path().join("profile");
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(
                profile.join("config.yaml"),
                "browser:\n  use_real_profile: true\n",
            )
            .unwrap();
            let launcher = Arc::new(FakeSessionLauncher::new(
                Err("real profile unavailable".to_owned()),
                Err("Chromium is not installed".to_owned()),
            ));
            let browser = Browser::new(&profile).with_session_launcher(launcher.clone());
            let result: Value = serde_json::from_str(
                &browser
                    .browser_exec(&json!({"code": "print(1)"}), None)
                    .await,
            )
            .unwrap();
            assert_eq!(result["success"], false);
            let error = result["error"].as_str().unwrap();
            assert!(error.contains("real profile unavailable"), "{error}");
            assert!(error.contains("Chromium is not installed"), "{error}");
            drop(temp);
        }

        #[tokio::test]
        async fn browser_exec_without_endpoint_or_cloud_provider_keeps_error() {
            let temp = tempfile::tempdir().unwrap();
            let profile = temp.path().join("profile");
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(
                profile.join("config.yaml"),
                "browser:\n  cloud_provider: local\n",
            )
            .unwrap();
            let api = Arc::new(cloud::FakeCloudApi::new(vec![cloud::ApiResponse::ok_json(
                json!({}),
            )]));
            let browser = Browser::new(&profile).with_cloud_api(api.clone());
            let result: Value = serde_json::from_str(
                &browser
                    .browser_exec(&json!({"code": "print(1)"}), None)
                    .await,
            )
            .unwrap();
            assert_eq!(result["success"], false);
            assert!(
                result["error"]
                    .as_str()
                    .unwrap()
                    .contains("No CDP endpoint is available")
            );
            assert!(api.requests().is_empty());
            drop(temp);
        }

        #[tokio::test]
        async fn browser_dialog_auto_policy_and_remote_close_archive_recent_dialogs() {
            let handled = Arc::new(Mutex::new(Vec::new()));
            let handled_for_server = Arc::clone(&handled);
            let (endpoint, server) = spawn(Arc::new(move |message| {
                let method = message["method"].as_str().unwrap_or("");
                if method == "Page.enable" {
                    return (
                        json!({"result": {}}),
                        vec![json!({
                            "method": "Page.javascriptDialogOpening",
                            "params": {"type": "prompt", "message": "hi", "defaultPrompt": "fallback", "frameId": "f1"}
                        })],
                    );
                }
                if method == "Page.handleJavaScriptDialog" {
                    handled_for_server
                        .lock()
                        .unwrap()
                        .push(message["params"].clone());
                    return (json!({"result": {}}), Vec::new());
                }
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": [{"targetId": "t1", "type": "page", "url": "https://example.com/"}]}),
                    "Target.attachToTarget" => json!({"sessionId": "s1"}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let (temp, profile) = fixture(&format!(
                "browser:\n  cdp_url: {endpoint}\n  dialog_policy: auto_accept\n  dialog_timeout_s: 30\n"
            ));
            let browser = Browser::new(&profile);
            // First call attaches the supervisor; the auto-policy dialog is answered and archived
            // before the response so the page's javascriptDialogClosed is never double-archived.
            let mut response: Value =
                serde_json::from_str(&browser.browser_dialog(&json!({"action": "accept"})).await)
                    .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if response
                    .get("recent_dialogs")
                    .and_then(Value::as_array)
                    .is_some_and(|events| !events.is_empty())
                    || tokio::time::Instant::now() >= deadline
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
                response = serde_json::from_str(
                    &browser.browser_dialog(&json!({"action": "accept"})).await,
                )
                .unwrap();
            }
            assert_eq!(response["success"], false, "{response}");
            let recent = response["recent_dialogs"].as_array().unwrap();
            assert_eq!(recent.len(), 1, "{recent:?}");
            assert_eq!(recent[0]["id"], "d-1");
            assert_eq!(recent[0]["type"], "prompt");
            assert_eq!(recent[0]["message"], "hi");
            assert_eq!(recent[0]["closed_by"], "auto_policy");
            assert_eq!(recent[0]["frame_id"], "f1");
            {
                let handled = handled.lock().unwrap();
                assert_eq!(handled.len(), 1, "{handled:?}");
                assert_eq!(handled[0]["accept"], true);
                assert_eq!(handled[0]["promptText"], "fallback");
            }
            drop(temp);
            server.abort();

            // Remote close (browser/backend auto-dismissed) archives with closed_by=remote.
            let handled = Arc::new(AtomicBool::new(false));
            let handled_ref = Arc::clone(&handled);
            let (endpoint, server) = spawn(Arc::new(move |message| {
                let method = message["method"].as_str().unwrap_or("");
                if method == "Page.enable" {
                    return (
                        json!({"result": {}}),
                        vec![
                            json!({
                                "method": "Page.javascriptDialogOpening",
                                "params": {"type": "alert", "message": "blocked"}
                            }),
                            json!({
                                "method": "Page.javascriptDialogClosed",
                                "params": {"result": false}
                            }),
                        ],
                    );
                }
                if method == "Page.handleJavaScriptDialog" {
                    handled_ref.store(true, Ordering::SeqCst);
                    return (json!({"result": {}}), Vec::new());
                }
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": [{"targetId": "t1", "type": "page", "url": "https://example.com/"}]}),
                    "Target.attachToTarget" => json!({"sessionId": "s1"}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let (temp, profile) = fixture(&format!(
                "browser:\n  cdp_url: {endpoint}\n  dialog_policy: must_respond\n  dialog_timeout_s: 30\n"
            ));
            let browser = Browser::new(&profile);
            let mut response: Value =
                serde_json::from_str(&browser.browser_dialog(&json!({"action": "accept"})).await)
                    .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if response
                    .get("recent_dialogs")
                    .and_then(Value::as_array)
                    .is_some_and(|events| !events.is_empty())
                    || tokio::time::Instant::now() >= deadline
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
                response = serde_json::from_str(
                    &browser.browser_dialog(&json!({"action": "accept"})).await,
                )
                .unwrap();
            }
            assert_eq!(response["success"], false, "{response}");
            let recent = response["recent_dialogs"].as_array().unwrap();
            assert_eq!(recent.len(), 1, "{recent:?}");
            assert_eq!(recent[0]["closed_by"], "remote");
            assert_eq!(recent[0]["type"], "alert");
            assert!(!handled.load(Ordering::SeqCst));
            drop(temp);
            server.abort();
        }

        #[tokio::test]
        async fn browser_dialog_accepts_captured_native_dialog() {
            let handled = Arc::new(Mutex::new(Vec::new()));
            let handled_for_server = Arc::clone(&handled);
            let (endpoint, server) = spawn(Arc::new(move |message| {
                let method = message["method"].as_str().unwrap_or("");
                if method == "Page.enable" {
                    return (
                        json!({"result": {}}),
                        vec![json!({
                            "method": "Page.javascriptDialogOpening",
                            "params": {"type": "alert", "message": "hello", "defaultPrompt": ""}
                        })],
                    );
                }
                if method == "Page.handleJavaScriptDialog" {
                    handled_for_server
                        .lock()
                        .unwrap()
                        .push(message["params"].clone());
                    return (json!({"result": {}}), Vec::new());
                }
                let result = match method {
                    "Target.getTargets" => json!({"targetInfos": [{"targetId": "t1", "type": "page", "url": "https://example.com/"}]}),
                    "Target.attachToTarget" => json!({"sessionId": "s1"}),
                    _ => json!({}),
                };
                (json!({"result": result}), Vec::new())
            }))
            .await;
            let (temp, profile) = fixture(&format!(
                "browser:\n  cdp_url: {endpoint}\n  dialog_policy: must_respond\n  dialog_timeout_s: 30\n"
            ));
            let browser = Browser::new(&profile);
            let response: Value = serde_json::from_str(
                &browser
                    .browser_dialog(&json!({"action": "accept", "prompt_text": "yes"}))
                    .await,
            )
            .unwrap();
            assert_eq!(response["success"], true, "{response}");
            assert_eq!(response["dialog"]["type"], "alert");
            let handled = handled.lock().unwrap();
            assert_eq!(handled.len(), 1);
            assert_eq!(handled[0]["accept"], true);
            drop(temp);
            server.abort();
        }
    }

    #[test]
    fn recent_dialog_ring_buffer_caps_to_max_entries() {
        let mut events: Vec<DialogRecord> = (0..45)
            .map(|index| DialogRecord {
                id: format!("d-{index}"),
                kind: "alert".to_owned(),
                message: "m".to_owned(),
                opened_at: 0.0,
                closed_at: 1.0,
                closed_by: "agent".to_owned(),
                session_id: None,
                frame_id: None,
            })
            .collect();
        trim_recent_dialogs(&mut events);
        assert_eq!(events.len(), RECENT_DIALOGS_MAX);
        assert_eq!(events.first().unwrap().id, "d-25");
        assert_eq!(events.last().unwrap().id, "d-44");
    }

    #[test]
    fn timeout_is_clamped() {
        assert_eq!(
            clamp_timeout(Some(&json!(0.1)), 30.0),
            Duration::from_secs(1)
        );
        assert_eq!(
            clamp_timeout(Some(&json!(900)), 30.0),
            Duration::from_secs(300)
        );
        assert_eq!(clamp_timeout(None, 30.0), Duration::from_secs(30));
    }
}
