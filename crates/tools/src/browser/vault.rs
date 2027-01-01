//! Bounded model-blind local vault for `browser_vault`.
//!
//! Backed by the profile-scoped encrypted [`ConfigVaultStore`] (`<profile>/vault/vault.json.enc`,
//! 0600, authenticated ChaCha20-Poly1305, atomic replace). Secrets are never returned to the
//! model. Listing is metadata-only; a fill checks the current page origin against the item's
//! exact bound origins BEFORE resolving the password, registers resolved values in the exact-value
//! redaction registry, and sends the secret only over the CDP WebSocket inside a script that
//! re-asserts the origin immediately before writing. External managers/plugin backends remain
//! ported at the RPC/CLI layer (`VaultRuntime`) and are a recorded gap in this tool.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Url;
use serde_json::{Value, json};

use crate::browser::cdp::CdpClient;
use crate::browser::policy;
use hermes_config::vault::backends::{VaultLoginSource, VaultResolveError, VaultRuntime};
use hermes_config::vault::{
    self as config_vault, ADDRESS_FIELD_TOKENS, ClassifiedLoginControl, Fill, LoginControl,
    PAYMENT_FIELD_TOKENS, VaultItemMeta, VaultStore as ConfigVaultStore, build_fill_js,
    build_fill_verify_js, build_focus_js, build_inspection_js, build_origin_check_js,
    build_otp_fills, build_unstamp_js, classify_checkout_control, classify_login_control,
    classify_otp_controls, frame_probe_js, is_excluded_login_control, parse_inspected_controls,
    register_secret_value, select_checkout_fills, select_password_fill,
};

/// Result of a user-surface prompt (unlock master password or payment confirmation).
/// Headless sessions have no surface and answer [`VaultPromptOutcome::Unavailable`], never a
/// decline; only a real user answer can accept or decline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VaultPromptOutcome<T> {
    Answered(T),
    Declined,
    Unavailable,
}

/// Values entered in the masked save-login prompt (never the model): identifier and password.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedLoginPrompt {
    pub identifier: String,
    pub password: String,
}

/// Injectable user-prompt surface for vault actions. The default [`UnavailableVaultPrompts`]
/// fails closed: no master password is guessed, no payment card is filled without a human, and
/// no login is saved without a masked prompt answer.
pub trait VaultPromptSurface: Send + Sync {
    fn unlock(&self, _backend: &str, _display_name: &str) -> VaultPromptOutcome<String> {
        VaultPromptOutcome::Unavailable
    }

    fn confirm_payment(&self, _label: &str, _origin: &str) -> VaultPromptOutcome<()> {
        VaultPromptOutcome::Unavailable
    }

    /// Masked prompt for `save_login` on the current page's origin. `host` is the
    /// human-recognizable site host; the answer's password never enters the model conversation.
    fn save_login(&self, _origin: &str, _host: &str) -> VaultPromptOutcome<SavedLoginPrompt> {
        VaultPromptOutcome::Unavailable
    }

    /// Bot-Desktop human-control lease fence (upstream `_human_lease_refusal`). Surfaces that
    /// observe a human takeover return `Err(reason)`; the vault re-checks before every write so
    /// a takeover since the origin check refuses before the credential lands in the page.
    fn human_lease(&self) -> Result<(), String> {
        Ok(())
    }

    /// Monotonic lease epoch captured when an operation is admitted (upstream `run_fenced`).
    /// A change between admission and completion discards the in-flight result even when the
    /// lease is free again by the time the result is checked. Default surfaces never change it.
    fn human_lease_epoch(&self) -> u64 {
        0
    }
}

pub fn human_lease_refusal_value(error: &str) -> Value {
    json!({
        "success": false,
        "error_type": "human_has_control",
        "error": error,
    })
}

pub fn human_lease_discarded_value() -> Value {
    human_lease_refusal_value(
        "A human took over the bot's screen while this browser command ran; its result was discarded. Tell the user what you need; retry once they hand back.",
    )
}

fn human_lease_refusal(prompts: &dyn VaultPromptSurface) -> Option<Value> {
    prompts
        .human_lease()
        .err()
        .map(|error| human_lease_refusal_value(&error))
}

pub struct UnavailableVaultPrompts;

impl VaultPromptSurface for UnavailableVaultPrompts {}

#[derive(Clone, Debug, PartialEq)]
pub struct VaultItem {
    pub handle: String,
    pub kind: String,
    pub label: String,
    pub origin: String,
    pub allowed_origins: Vec<String>,
    pub identifier: Option<String>,
    pub identifier_type: Option<String>,
    pub secret: Value,
}

#[derive(Clone, Debug, Default)]
pub struct VaultStore {
    profile: PathBuf,
}

impl VaultStore {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_path_buf(),
        }
    }

    fn inner(&self) -> ConfigVaultStore {
        ConfigVaultStore::new(&self.profile)
    }

    /// Encrypted vault file path (kept for availability checks and tests).
    pub fn store_path(&self) -> PathBuf {
        self.inner().vault_path()
    }

    fn to_item(meta: VaultItemMeta, secret: Value) -> VaultItem {
        VaultItem {
            handle: meta.id,
            kind: meta.kind,
            label: meta.label,
            origin: meta.origin.unwrap_or_default(),
            allowed_origins: meta.allowed_origins,
            identifier: meta.identifier,
            identifier_type: meta.identifier_type,
            secret,
        }
    }

    fn metadata_item(meta: VaultItemMeta) -> VaultItem {
        Self::to_item(meta, Value::Null)
    }

    /// Metadata-only listing (never resolves/decrypts secret payloads).
    pub fn list_metadata(&self) -> Result<Vec<VaultItem>, String> {
        self.inner()
            .list_items()
            .map(|items| items.into_iter().map(Self::metadata_item).collect())
            .map_err(|error| error.to_string())
    }

    /// Full listing including resolved secrets. Server-side helper used by compatibility tests;
    /// model-facing callers use [`Self::list_metadata`] or `vault_list` (metadata only).
    pub fn list(&self) -> Result<Vec<VaultItem>, String> {
        let inner = self.inner();
        let items = inner.list_items().map_err(|error| error.to_string())?;
        let mut out = Vec::new();
        for meta in items {
            let secret = inner
                .resolve_secret(&meta.id)
                .map(|map| {
                    Value::Object(
                        map.into_iter()
                            .map(|(key, value)| (key, Value::String(value)))
                            .collect(),
                    )
                })
                .unwrap_or(Value::Null);
            out.push(Self::to_item(meta, secret));
        }
        Ok(out)
    }

    /// Programmatic insertion used by tests and `hermes vault add`-style callers.
    pub fn add_item(&self, item: VaultItem) -> Result<(), String> {
        let origin = if item.origin.trim().is_empty() {
            None
        } else {
            Some(item.origin.as_str())
        };
        if item.kind == "login" {
            let mut secret = item.secret.as_object().cloned().unwrap_or_default();
            let identifier = item
                .identifier
                .clone()
                .or_else(|| {
                    secret
                        .get("identifier")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            let identifier_type = item.identifier_type.clone().unwrap_or_else(|| {
                if identifier.contains('@') {
                    "email".to_owned()
                } else {
                    "username".to_owned()
                }
            });
            secret.insert("identifier_type".to_owned(), Value::String(identifier_type));
            secret.insert("identifier".to_owned(), Value::String(identifier));
            self.inner()
                .add_item_with_id(
                    &item.handle,
                    &item.kind,
                    &item.label,
                    &Value::Object(secret),
                    origin,
                )
                .map(|_| ())
                .map_err(|error| error.to_string())
        } else {
            self.inner()
                .add_item_with_id(&item.handle, &item.kind, &item.label, &item.secret, origin)
                .map(|_| ())
                .map_err(|error| error.to_string())
        }
    }

    pub fn add_login(
        &self,
        handle: &str,
        label: &str,
        origin: &str,
        identifier: &str,
        password: &str,
    ) -> Result<(), String> {
        let origin = normalize_origin(origin)
            .ok_or_else(|| "Vault item origin must be an http(s) origin".to_owned())?;
        let identifier_type = if identifier.contains('@') {
            "email"
        } else {
            "username"
        };
        let secret = json!({
            "identifier_type": identifier_type,
            "identifier": identifier,
            "password": password,
        });
        self.inner()
            .add_item_with_id(handle, "login", label, &secret, Some(&origin))
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

/// Lowercase exact `scheme://host[:port]` origin (default ports removed, IPv6 bracketed).
pub fn normalize_origin(url: &str) -> Option<String> {
    let parsed = Url::parse(url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let port = parsed.port();
    let default_port = (parsed.scheme() == "http" && port == Some(80))
        || (parsed.scheme() == "https" && port == Some(443));
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host
    };
    Some(match port {
        Some(port) if !default_port => format!("{}://{host}:{port}", parsed.scheme()),
        _ => format!("{}://{host}", parsed.scheme()),
    })
}

/// Opaque handle for a read-only real-profile saved login: `browser:<saved-url>\x1f<username>`
/// (the path is preserved so autofill opens the exact sign-in page; username is metadata).
pub fn browser_login_handle(nav_url: &str, username: &str) -> String {
    format!("browser:{nav_url}\u{1f}{username}")
}

fn parse_browser_login_handle(handle: &str) -> Option<(String, String)> {
    let body = handle.strip_prefix("browser:")?;
    let (nav_url, username) = body.split_once('\u{1f}')?;
    if nav_url.trim().is_empty() {
        return None;
    }
    Some((nav_url.to_owned(), username.to_owned()))
}

fn browser_login_meta(nav_url: &str, username: &str) -> Result<VaultItemMeta, Value> {
    let Some(origin) = normalize_origin(nav_url) else {
        return Err(json!({
            "success": false,
            "error_type": "unknown_handle",
            "error": "Browser profile login handle has no web origin."
        }));
    };
    let host = origin.split("://").nth(1).unwrap_or(&origin);
    let display_username = username.trim();
    let label = if display_username.is_empty() {
        host.to_owned()
    } else {
        format!("{host} ({display_username})")
    };
    Ok(VaultItemMeta {
        id: browser_login_handle(nav_url, username),
        kind: "login".to_owned(),
        label,
        origin: Some(origin.clone()),
        created_at: String::new(),
        identifier_type: (!username.is_empty()).then(|| "username".to_owned()),
        identifier: (!username.is_empty()).then(|| username.to_owned()),
        has_otp: false,
        allowed_origins: vec![origin],
    })
}

/// Read-only real-profile saved-login metadata from an explicit snapshot directory (pure
/// seam for tests/config resolution). Only plaintext origin/username columns are read.
pub fn browser_profile_login_items_with(
    settings: &hermes_config::browser::BrowserSettings,
    browser: Option<&str>,
    copy_dir: &Path,
) -> Vec<VaultItemMeta> {
    if !settings.use_real_profile {
        return Vec::new();
    }
    if !browser.is_some_and(crate::browser::real_profile::is_real_profile_browser) {
        return Vec::new();
    }
    if !crate::browser::real_profile::login_data_present(copy_dir) {
        return Vec::new();
    }
    let Ok(rows) = crate::browser::real_profile::read_login_metadata(copy_dir) else {
        return Vec::new();
    };
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for row in rows {
        let nav_url = row.origin_url.trim().to_owned();
        if normalize_origin(&nav_url).is_none() {
            continue;
        }
        let raw_username = row.username;
        let key = (nav_url.clone(), raw_username.clone());
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        if let Ok(meta) = browser_login_meta(&nav_url, &raw_username) {
            out.push(meta);
        }
    }
    out
}

/// Real-profile saved-login items for the active consent/browser/snapshot.
pub fn browser_profile_login_items(profile: &Path) -> Vec<VaultItemMeta> {
    let raw = crate::profile_config::read_config(profile).unwrap_or_default();
    let settings = hermes_config::browser::BrowserSettings::parse(&raw).unwrap_or_default();
    if !settings.use_real_profile {
        return Vec::new();
    }
    let platform = crate::browser::real_profile::host_platform();
    let browser = crate::browser::real_profile::detect_default_chromium(platform);
    let browser = browser.as_deref().filter(|name| {
        *name != crate::browser::real_profile::UNSUPPORTED_CHANNEL
            && crate::browser::real_profile::is_real_profile_browser(name)
    });
    let Some(browser) = browser else {
        return Vec::new();
    };
    let copy_dir = crate::browser::real_profile::real_profile_copy_dir(profile, browser);
    browser_profile_login_items_with(&settings, Some(browser), &copy_dir)
}

pub fn allowed_origins(item: &VaultItem) -> Vec<String> {
    let mut origins = Vec::new();
    if !item.origin.is_empty() {
        origins.push(item.origin.clone());
    }
    for origin in &item.allowed_origins {
        if !origins.contains(origin) {
            origins.push(origin.clone());
        }
    }
    origins
}

async fn evaluate_script(
    client: &CdpClient,
    session_id: &str,
    expression: &str,
    timeout: std::time::Duration,
) -> Result<Value, String> {
    let result = client
        .request(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": false
            }),
            Some(session_id),
            timeout,
            None,
        )
        .await?;
    Ok(result
        .pointer("/result/value")
        .cloned()
        .unwrap_or(Value::Null))
}

async fn attach_page(
    client: &CdpClient,
    timeout: std::time::Duration,
) -> Result<(String, String), String> {
    let targets = client
        .request("Target.getTargets", json!({}), None, timeout, None)
        .await?;
    let target_id = targets
        .get("targetInfos")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|target| {
            target.get("type").and_then(Value::as_str) == Some("page")
                && !target
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .starts_with("devtools://")
        })
        .and_then(|target| target.get("targetId").and_then(Value::as_str))
        .ok_or_else(|| "No browser page is open".to_owned())?
        .to_owned();
    let attached = client
        .request(
            "Target.attachToTarget",
            json!({"targetId": target_id, "flatten": true}),
            None,
            timeout,
            None,
        )
        .await?;
    let session_id = attached
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| "Target.attachToTarget did not return a sessionId".to_owned())?
        .to_owned();
    let href = evaluate_script(client, &session_id, "window.location.href", timeout).await?;
    Ok((session_id, href.as_str().unwrap_or("").to_owned()))
}

async fn attach_page_for_origins(
    client: &CdpClient,
    timeout: std::time::Duration,
    wanted: &[String],
) -> Result<(String, String), String> {
    if wanted.is_empty() {
        return attach_page(client, timeout).await;
    }
    let targets = client
        .request("Target.getTargets", json!({}), None, timeout, None)
        .await?;
    let infos = targets
        .get("targetInfos")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for target in infos {
        if target.get("type").and_then(Value::as_str) != Some("page") {
            continue;
        }
        let Some(target_id) = target.get("targetId").and_then(Value::as_str) else {
            continue;
        };
        let preview_url = target.get("url").and_then(Value::as_str).unwrap_or("");
        if preview_url.starts_with("devtools://") {
            continue;
        }
        let Ok(attached) = client
            .request(
                "Target.attachToTarget",
                json!({"targetId": target_id, "flatten": true}),
                None,
                timeout,
                None,
            )
            .await
        else {
            continue;
        };
        let Some(session_id) = attached.get("sessionId").and_then(Value::as_str) else {
            continue;
        };
        let Ok(href) = evaluate_script(client, session_id, "window.location.href", timeout).await
        else {
            continue;
        };
        let href_text = href.as_str().unwrap_or("").to_owned();
        if normalize_origin(&href_text).is_some_and(|origin| wanted.contains(&origin)) {
            return Ok((session_id.to_owned(), href_text));
        }
        let _ = client
            .request(
                "Target.detachFromTarget",
                json!({"sessionId": session_id}),
                None,
                timeout,
                None,
            )
            .await;
    }
    // No tab matched: fall back to the first page target so the caller surfaces its
    // standard origin_mismatch/no_page error.
    attach_page(client, timeout).await
}

fn parse_page_payload(result: &Value) -> Value {
    match result {
        Value::String(raw) => serde_json::from_str(raw).unwrap_or(Value::Null),
        other => other.clone(),
    }
}

fn operation_nonce() -> String {
    uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(16)
        .collect()
}

fn page_refusal(error_type: &str, error: impl Into<String>) -> Value {
    json!({
        "success": false,
        "error_type": error_type,
        "error": error.into(),
    })
}

fn scrubbed_refusal(error_type: &str, error: impl Into<String>, secret: &Value) -> Value {
    json!({
        "success": false,
        "error_type": error_type,
        "error": config_vault::scrub_secret_from_text(&error.into(), secret),
    })
}

/// The best identifier control for a login fill, mirroring upstream `_identifier_fill`.
fn select_identifier_fill(
    classified: &[ClassifiedLoginControl],
    controls: &[LoginControl],
    password_fills: &[Fill],
    identifier: &str,
    identifier_type: Option<&str>,
) -> Vec<Fill> {
    if identifier.is_empty() {
        return Vec::new();
    }
    let phone = identifier_type == Some("phone");
    let anchor = password_fills.first().map(|fill| fill.index);
    let form = anchor.and_then(|anchor| {
        classified
            .iter()
            .find(|control| control.control.index == anchor)
            .and_then(|control| control.control.form_index)
    });
    let fields: Vec<&ClassifiedLoginControl> = classified
        .iter()
        .filter(|control| {
            matches!(control.token.as_str(), "username" | "email" | "tel")
                && (anchor.is_none() || control.control.form_index == form)
                && (control.score == 100
                    || classify_otp_controls(std::slice::from_ref(&control.control)).is_empty())
        })
        .collect();
    if !fields.is_empty() {
        let best = fields
            .iter()
            .min_by_key(|control| {
                (
                    control.control.form_index != form,
                    -control.score,
                    control.control.index,
                )
            })
            .expect("non-empty fields");
        let token = if phone {
            "tel".to_owned()
        } else {
            best.token.clone()
        };
        return vec![Fill::new(best.control.index, token, identifier)];
    }
    let Some(_anchor) = anchor else {
        return Vec::new();
    };
    let taken: std::collections::BTreeSet<i64> =
        password_fills.iter().map(|fill| fill.index).collect();
    let candidates: Vec<&LoginControl> = controls
        .iter()
        .filter(|control| {
            !taken.contains(&control.index)
                && matches!(control.control_type.as_str(), "text" | "tel" | "email")
                && control.form_index == form
                && !is_excluded_login_control(control)
                && classify_otp_controls(std::slice::from_ref(control)).is_empty()
        })
        .collect();
    if candidates.len() == 1 {
        let token = if phone { "tel" } else { "username" };
        return vec![Fill::new(candidates[0].index, token, identifier)];
    }
    Vec::new()
}

async fn js_write(
    client: &CdpClient,
    session_id: &str,
    fills: &[Fill],
    origin: &str,
    nonce: &str,
    timeout: Duration,
    secret: &Value,
) -> Result<(), Value> {
    let expression = build_fill_js(fills, origin, nonce);
    let result = evaluate_script(client, session_id, &expression, timeout)
        .await
        .map_err(|_| {
            scrubbed_refusal(
                "eval_failed",
                "The browser could not run the vault script.",
                secret,
            )
        })?;
    let parsed = parse_page_payload(&result);
    if parsed.get("refused").and_then(Value::as_str) == Some("origin_changed") {
        let found = parsed
            .get("found")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Err(page_refusal(
            "origin_changed",
            format!(
                "Refused: the page navigated away from the bound origin ({origin}) before the fill could run (now on {found}). Nothing was written."
            ),
        ));
    }
    let filled = parsed.get("filled").and_then(Value::as_i64).unwrap_or(0);
    if filled <= 0 {
        return Err(page_refusal(
            "fill_not_written",
            "No field accepted the write: nothing was filled on this page.",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn verify_fills(
    client: &CdpClient,
    session_id: &str,
    fills: &[Fill],
    origin: &str,
    nonce: &str,
    unstamp: bool,
    timeout: Duration,
    secret: &Value,
) -> Result<Value, Value> {
    let expression = build_fill_verify_js(fills, nonce, origin, unstamp);
    let result = evaluate_script(client, session_id, &expression, timeout)
        .await
        .map_err(|_| {
            scrubbed_refusal(
                "fill_unverified",
                "The page could not be read back; treating the fill as failed rather than claiming it landed.",
                secret,
            )
        })?;
    let parsed = parse_page_payload(&result);
    if parsed.get("refused").and_then(Value::as_str) == Some("origin_changed") {
        let found = parsed
            .get("found")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Err(page_refusal(
            "origin_changed",
            format!(
                "The page left the bound origin ({origin}) before the fill could be read back (now on {found}); treating it as failed."
            ),
        ));
    }
    if !parsed.is_object() {
        return Err(scrubbed_refusal(
            "fill_unverified",
            "The page could not be read back; treating the fill as failed rather than claiming it landed.",
            secret,
        ));
    }
    Ok(parsed)
}

fn verify_landed(parsed: &Value, expected: usize) -> bool {
    let landed = parsed.get("landed").and_then(Value::as_i64).unwrap_or(0);
    let reverted = parsed.get("reverted").and_then(Value::as_i64).unwrap_or(0);
    landed == expected as i64 && reverted == 0
}

#[allow(clippy::too_many_arguments)]
async fn trusted_typing_fill(
    client: &CdpClient,
    session_id: &str,
    type_fills: &[Fill],
    js_fills: &[Fill],
    origin: &str,
    nonce: &str,
    timeout: Duration,
    secret: &Value,
) -> Result<(), Value> {
    let origin_check = evaluate_script(client, session_id, &build_origin_check_js(origin), timeout)
        .await
        .map_err(|_| {
            scrubbed_refusal(
                "eval_failed",
                "The browser could not run the vault script.",
                secret,
            )
        })?;
    let origin_parsed = parse_page_payload(&origin_check);
    if origin_parsed.get("refused").and_then(Value::as_str) == Some("origin_changed") {
        let found = origin_parsed
            .get("found")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Err(page_refusal(
            "origin_changed",
            format!(
                "Refused: the page navigated away from the bound origin ({origin}) before the value could be typed (now on {found}). Nothing was written."
            ),
        ));
    }
    if !js_fills.is_empty() {
        js_write(client, session_id, js_fills, origin, nonce, timeout, secret).await?;
    }
    for fill in type_fills {
        let focus = evaluate_script(
            client,
            session_id,
            &build_focus_js(std::slice::from_ref(fill), nonce, origin, true),
            timeout,
        )
        .await
        .map_err(|_| {
            scrubbed_refusal(
                "eval_failed",
                "The browser could not run the vault script.",
                secret,
            )
        })?;
        let focus_parsed = parse_page_payload(&focus);
        if focus_parsed.get("focused").and_then(Value::as_i64) != Some(fill.index) {
            let refused = focus_parsed
                .get("refused")
                .and_then(Value::as_str)
                .unwrap_or("focus_lost");
            return Err(match refused {
                "origin_changed" => page_refusal(
                    "origin_changed",
                    format!(
                        "Refused: the page navigated away from the bound origin ({origin}) while the value was being typed (now on {}). Nothing further was typed.",
                        focus_parsed
                            .get("found")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                    ),
                ),
                "frame_on_page" => page_refusal(
                    "frame_on_page",
                    "Refused: a frame appeared on the page before the value could be typed; a frame can take the focus. Nothing further was typed.",
                ),
                "not_found" => page_refusal(
                    "focus_lost",
                    "Refused: the target field was not found before the value could be typed. Nothing further was typed.",
                ),
                _ => page_refusal(
                    "focus_lost",
                    format!(
                        "Refused: focus moved off the target field (tag {}, focus now on {}) before the value could be typed. Nothing further was typed.",
                        focus_parsed
                            .get("tag")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown"),
                        focus_parsed
                            .get("found")
                            .and_then(Value::as_str)
                            .unwrap_or("nothing")
                    ),
                ),
            });
        }
        client
            .request(
                "Input.insertText",
                json!({"text": fill.value}),
                Some(session_id),
                timeout,
                None,
            )
            .await
            .map_err(|error| {
                scrubbed_refusal(
                    "fill_unverified",
                    format!("The browser refused the trusted input for one field: {error}"),
                    secret,
                )
            })?;
        let checked = verify_fills(
            client,
            session_id,
            std::slice::from_ref(fill),
            origin,
            nonce,
            false,
            timeout,
            secret,
        )
        .await?;
        if verify_landed(&checked, 1) {
            continue;
        }
        // A bulk insert can land wrong in a masked field: clear it and type key by key, asserting
        // focus before every keystroke. No sleep is needed: each CDP call awaits the page.
        let _ = evaluate_script(
            client,
            session_id,
            &config_vault::build_clear_js(std::slice::from_ref(fill), nonce, origin),
            timeout,
        )
        .await;
        for (position, ch) in fill.value.chars().enumerate() {
            let focus = evaluate_script(
                client,
                session_id,
                &build_focus_js(std::slice::from_ref(fill), nonce, origin, position == 0),
                timeout,
            )
            .await
            .map_err(|_| {
                scrubbed_refusal(
                    "eval_failed",
                    "The browser could not run the vault script.",
                    secret,
                )
            })?;
            let focus_parsed = parse_page_payload(&focus);
            if focus_parsed.get("focused").and_then(Value::as_i64) != Some(fill.index) {
                return Err(page_refusal(
                    "focus_lost",
                    "Refused: focus moved off the target field while the value was being typed. Nothing further was typed.",
                ));
            }
            client
                .request(
                    "Input.insertText",
                    json!({"text": ch.to_string()}),
                    Some(session_id),
                    timeout,
                    None,
                )
                .await
                .map_err(|error| {
                    scrubbed_refusal(
                        "fill_unverified",
                        format!("The browser refused the trusted input for one field: {error}"),
                        secret,
                    )
                })?;
        }
        let checked = verify_fills(
            client,
            session_id,
            std::slice::from_ref(fill),
            origin,
            nonce,
            false,
            timeout,
            secret,
        )
        .await?;
        if !verify_landed(&checked, 1) {
            return Err(page_refusal(
                "fill_reverted",
                "The page rejected the value: the field did not hold it after it was typed key by key. Nothing is filled.",
            ));
        }
    }
    Ok(())
}

/// Digits with the separators people type a number with (`+48 600 100 200`,
/// `(600) 100-200`, `(+48) 600 ...`): at least seven digits, so a short numeric handle stays a
/// username.
fn looks_like_phone(identifier: &str) -> bool {
    let text = identifier.trim();
    if text.is_empty() {
        return false;
    }
    if !text
        .chars()
        .all(|ch| ch.is_ascii_digit() || matches!(ch, ' ' | '(' | ')' | '.' | '-' | '+'))
    {
        return false;
    }
    let plus_positions: Vec<usize> = text.match_indices('+').map(|(index, _)| index).collect();
    if plus_positions.len() > 1 {
        return false;
    }
    if let Some(index) = plus_positions.first() {
        let before = text[..*index].trim();
        if !(before.is_empty() || before == "(") {
            return false;
        }
    }
    text.chars().filter(|ch| ch.is_ascii_digit()).count() >= 7
}

/// Ask the user (masked prompt) for the login of the CURRENT page, store it in the local
/// encrypted vault bound to that origin, and fill it at once. Values never enter the result.
pub async fn vault_save_login_with_prompts(
    profile: &Path,
    label: &str,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
    runtime: &VaultRuntime,
    prompts: &dyn VaultPromptSurface,
) -> String {
    let Some(endpoint) = endpoint else {
        return json!({
            "success": false,
            "error_type": "supervisor_required",
            "error": "Vault save_login requires a reachable supervised CDP browser session. Open the login page with browser_exec first."
        })
        .to_string();
    };
    let client = match CdpClient::connect(endpoint, timeout).await {
        Ok(client) => client,
        Err(error) => {
            return json!({
                "success": false,
                "error_type": "supervisor_required",
                "error": crate::redact::redact_sensitive_text(&error, true)
            })
            .to_string();
        }
    };
    let (_, href) = match attach_page(&client, timeout).await {
        Ok(value) => value,
        Err(error) => {
            return json!({
                "success": false,
                "error_type": "eval_failed",
                "error": crate::redact::redact_sensitive_text(&error, true)
            })
            .to_string();
        }
    };
    let Some(origin) = normalize_origin(&href) else {
        return json!({
            "success": false,
            "error_type": "no_page",
            "error": "Could not determine the current page origin. Open the site's login page first; the login is saved for that page's origin."
        })
        .to_string();
    };
    if let Some(refusal) = human_lease_refusal(prompts) {
        return refusal.to_string();
    }
    let host = origin.split("://").nth(1).unwrap_or(&origin).to_owned();
    let prompt = match prompts.save_login(&origin, &host) {
        VaultPromptOutcome::Answered(answer) => answer,
        VaultPromptOutcome::Declined => {
            return json!({
                "success": false,
                "error_type": "save_declined",
                "error": "The user chose not to save a login for this site. Do not ask again this turn."
            })
            .to_string();
        }
        VaultPromptOutcome::Unavailable => {
            return json!({
                "success": false,
                "error_type": "prompt_unavailable",
                "error": format!(
                    "This session cannot ask the user for a login (headless/cron/API). Tell them to run `hermes vault add` or use Desktop → Settings → Passwords & Logins for {origin}."
                )
            })
            .to_string();
        }
    };
    let identifier = prompt.identifier.trim().to_owned();
    if identifier.is_empty() || prompt.password.is_empty() {
        return json!({
            "success": false,
            "error_type": "save_declined",
            "error": "The user chose not to save a login for this site. Do not ask again this turn."
        })
        .to_string();
    }
    let identifier_type = if identifier.contains('@') {
        "email"
    } else if looks_like_phone(&identifier) {
        "phone"
    } else {
        "username"
    };
    let site = label.trim();
    let site = if site.is_empty() { host.as_str() } else { site };
    let store = ConfigVaultStore::new(profile);
    let meta = match store.add_item(
        "login",
        site,
        &json!({
            "identifier_type": identifier_type,
            "identifier": identifier.clone(),
            "password": prompt.password.clone(),
        }),
        Some(&origin),
    ) {
        Ok(meta) => meta,
        Err(error) => {
            return json!({
                "success": false,
                "error_type": "save_failed",
                "error": error.to_string().chars().take(200).collect::<String>()
            })
            .to_string();
        }
    };
    let filled =
        vault_fill_with_prompts(profile, &meta.id, Some(endpoint), timeout, runtime, prompts).await;
    let fill: Value = serde_json::from_str(&filled).unwrap_or(Value::String(filled));
    let next = fill
        .get("next")
        .and_then(Value::as_str)
        .unwrap_or(
            "The login is saved but the fill did not land (see fill); call browser_vault action=fill with this handle once the form is ready.",
        )
        .to_owned();
    json!({
        "success": true,
        "handle": meta.id,
        "origin": origin,
        "identifier": identifier,
        "identifier_type": identifier_type,
        "fill": fill,
        "next": next,
    })
    .to_string()
}

#[allow(clippy::too_many_arguments)]
async fn fill_login_on_page(
    client: &CdpClient,
    session_id: &str,
    meta: &VaultItemMeta,
    identifier: &str,
    password: &str,
    origin: &str,
    nonce: &str,
    timeout: Duration,
    secret: &Value,
) -> Result<Value, Value> {
    let inspect = evaluate_script(client, session_id, &build_inspection_js(nonce), timeout)
        .await
        .map_err(|_| page_refusal("eval_failed", "Could not inspect page inputs: eval failed"))?;
    let inspected = parse_page_payload(&inspect);
    let controls = parse_inspected_controls(&inspected).map_err(|_| {
        page_refusal(
            "no_form_field",
            "Page input inspection returned no usable controls.",
        )
    })?;
    let classified: Vec<ClassifiedLoginControl> =
        controls.iter().filter_map(classify_login_control).collect();
    if classified.is_empty() {
        return Err(page_refusal(
            "no_form_field",
            "No login form fields were found on the current page.",
        ));
    }
    let password_fills = select_password_fill(&classified, password);
    if password_fills.is_empty() {
        return Err(page_refusal(
            "no_fillable_field",
            "No fillable login field matched the saved item on this page.",
        ));
    }
    let identifier_fill = select_identifier_fill(
        &classified,
        &controls,
        &password_fills,
        identifier,
        meta.identifier_type.as_deref(),
    );
    let mut fills = password_fills.clone();
    fills.extend(identifier_fill.iter().cloned());
    if fills.is_empty() {
        return Err(page_refusal(
            "no_fillable_field",
            "No fillable login field matched the saved item on this page.",
        ));
    }

    let control_type = |index: i64| -> Option<String> {
        controls
            .iter()
            .find(|control| control.index == index)
            .map(|control| control.control_type.clone())
    };
    let frame_present = evaluate_script(client, session_id, &frame_probe_js(), timeout)
        .await
        .ok()
        .and_then(|value| parse_page_payload(&value).as_bool())
        .unwrap_or(false);
    let trusted = !frame_present;
    let type_fills: Vec<Fill> = if trusted {
        identifier_fill
            .iter()
            .filter(|fill| {
                control_type(fill.index)
                    .is_some_and(|kind| !matches!(kind.as_str(), "select" | "checkbox" | "radio"))
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let js_fills: Vec<Fill> = fills
        .iter()
        .filter(|fill| !type_fills.iter().any(|typed| typed.index == fill.index))
        .cloned()
        .collect();
    if !type_fills.is_empty() {
        trusted_typing_fill(
            client,
            session_id,
            &type_fills,
            &js_fills,
            origin,
            nonce,
            timeout,
            secret,
        )
        .await?;
    } else {
        js_write(client, session_id, &fills, origin, nonce, timeout, secret).await?;
    }
    let checked = verify_fills(
        client, session_id, &fills, origin, nonce, false, timeout, secret,
    )
    .await?;
    if !verify_landed(&checked, fills.len()) {
        let reverted = checked.get("reverted").and_then(Value::as_i64).unwrap_or(0);
        return Err(page_refusal(
            "fill_reverted",
            format!(
                "The page did not keep the value: {reverted} of {} field(s) reverted or were re-rendered. Nothing is filled.",
                fills.len()
            ),
        ));
    }
    let identifier_filled = !identifier_fill.is_empty();
    let mut filled_fields = Vec::new();
    if identifier_filled {
        filled_fields.push("identifier".to_owned());
    }
    if fills.iter().any(|fill| fill.token == "current-password") {
        filled_fields.push("password".to_owned());
    }
    Ok(json!({
        "success": true,
        "kind": "login",
        "origin": origin,
        "filled_fields": filled_fields,
        "identifier_filled": identifier_filled,
        "landed": fills.len(),
    }))
}

/// Fill a saved card or address after origin binding (and, for cards, explicit human
/// confirmation). Only the guarded JS write path is used: trusted typing is reserved for a
/// login identifier; card and address values go through stamped writes verified by read-back.
#[allow(clippy::too_many_arguments)]
async fn fill_checkout_on_page(
    client: &CdpClient,
    session_id: &str,
    meta: &VaultItemMeta,
    secret: &BTreeMap<String, String>,
    origin: &str,
    nonce: &str,
    timeout: Duration,
    secret_json: &Value,
) -> Result<Value, Value> {
    let inspect = evaluate_script(client, session_id, &build_inspection_js(nonce), timeout)
        .await
        .map_err(|_| page_refusal("eval_failed", "Could not inspect page inputs: eval failed"))?;
    let inspected = parse_page_payload(&inspect);
    let controls = parse_inspected_controls(&inspected).map_err(|_| {
        page_refusal(
            "no_form_field",
            "Page input inspection returned no usable controls.",
        )
    })?;
    let classified: Vec<ClassifiedLoginControl> = controls
        .iter()
        .filter_map(classify_checkout_control)
        .collect();
    if classified.is_empty() {
        return Err(page_refusal(
            "no_form_field",
            format!(
                "No {} form fields were found on the current page.",
                meta.kind
            ),
        ));
    }
    let field_tokens: &[(&str, &str)] = if meta.kind == "payment" {
        &PAYMENT_FIELD_TOKENS
    } else {
        &ADDRESS_FIELD_TOKENS
    };
    let fills = select_checkout_fills(&classified, secret, field_tokens);
    if fills.is_empty() {
        return Err(page_refusal(
            "no_fillable_field",
            format!(
                "No fillable {} field matched the saved item on this page.",
                meta.kind
            ),
        ));
    }
    js_write(
        client,
        session_id,
        &fills,
        origin,
        nonce,
        timeout,
        secret_json,
    )
    .await?;
    let checked = verify_fills(
        client,
        session_id,
        &fills,
        origin,
        nonce,
        false,
        timeout,
        secret_json,
    )
    .await?;
    if !verify_landed(&checked, fills.len()) {
        let reverted = checked.get("reverted").and_then(Value::as_i64).unwrap_or(0);
        return Err(page_refusal(
            "fill_reverted",
            format!(
                "The page did not keep the value: {reverted} of {} field(s) reverted or were re-rendered. Nothing is filled.",
                fills.len()
            ),
        ));
    }
    let mut fields: Vec<String> = fills.iter().map(|fill| fill.token.clone()).collect();
    fields.sort();
    Ok(json!({
        "success": true,
        "kind": meta.kind,
        "origin": origin,
        "filled_fields": fills.len(),
        "fields": fields,
    }))
}

async fn check_page_origin(
    profile: &Path,
    handle: &str,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
    runtime: &VaultRuntime,
    prompts: &dyn VaultPromptSurface,
) -> Result<(VaultItemMeta, CdpClient, String, String), Value> {
    let meta = if let Some((nav_url, username)) = parse_browser_login_handle(handle) {
        browser_login_meta(&nav_url, &username)?
    } else {
        let mut allow_unlock = true;
        loop {
            let lookup = runtime.lookup_meta(profile, handle);
            match lookup {
                Ok(Some(item)) => break item.meta,
                Ok(None) => {
                    return Err(json!({
                        "success": false,
                        "error_type": "unknown_handle",
                        "error": format!("No vault item named {handle:?}.")
                    }));
                }
                Err(VaultResolveError::Locked { source }) if allow_unlock => {
                    allow_unlock = false;
                    if let Some(refusal) = unlock_for_source(profile, source, runtime, prompts) {
                        return Err(refusal);
                    }
                }
                Err(VaultResolveError::Locked { source }) => {
                    return Err(json!({
                        "success": false,
                        "error_type": "unlock_required",
                        "error": format!("{} locked again; call browser_vault action=unlock.", source.display_name())
                    }));
                }
                Err(error) => {
                    return Err(json!({
                        "success": false,
                        "error_type": "vault_error",
                        "error": error.to_string()
                    }));
                }
            }
        }
    };
    check_page_origin_with_meta(meta, endpoint, timeout).await
}

async fn check_page_origin_with_meta(
    meta: VaultItemMeta,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
) -> Result<(VaultItemMeta, CdpClient, String, String), Value> {
    if !matches!(meta.kind.as_str(), "login" | "payment" | "address") {
        return Err(json!({
            "success": false,
            "error_type": "unsupported_kind",
            "error": "This vault item kind cannot be filled."
        }));
    }
    let allowed = meta.fill_origins();
    if allowed.is_empty() {
        return Err(json!({
            "success": false,
            "error_type": "no_origin",
            "error": "Vault item has no bound origin; credentials are filled only on the site they were saved for."
        }));
    }
    let Some(endpoint) = endpoint else {
        return Err(json!({
            "success": false,
            "error_type": "supervisor_required",
            "error": "Vault fill requires a reachable supervised CDP browser session. Open the page with browser_exec first."
        }));
    };
    let client = match CdpClient::connect(endpoint, timeout).await {
        Ok(client) => client,
        Err(error) => {
            return Err(json!({
                "success": false,
                "error_type": "supervisor_required",
                "error": crate::redact::redact_sensitive_text(&error, true)
            }));
        }
    };
    let (session_id, href) = match attach_page_for_origins(&client, timeout, &allowed).await {
        Ok(value) => value,
        Err(error) => {
            return Err(json!({
                "success": false,
                "error_type": "eval_failed",
                "error": crate::redact::redact_sensitive_text(&error, true)
            }));
        }
    };
    let Some(actual_origin) = normalize_origin(&href) else {
        return Err(json!({
            "success": false,
            "error_type": "no_page",
            "error": "Could not determine the current page origin. Navigate to the login page first."
        }));
    };
    if !allowed.contains(&actual_origin) {
        return Err(json!({
            "success": false,
            "error_type": "origin_mismatch",
            "error": format!("Refused: current page origin ({actual_origin}) does not match the vault item's bound origin(s) ({}).", allowed.join(", "))
        }));
    }
    Ok((meta, client, session_id, actual_origin))
}

fn unlock_backend_value(
    profile: &Path,
    backend: &str,
    runtime: &VaultRuntime,
    prompts: &dyn VaultPromptSurface,
) -> Value {
    let name = backend.trim();
    let Some(source) = VaultLoginSource::from_name(name).filter(|source| source.needs_unlock())
    else {
        return json!({
            "success": false,
            "error": format!("No unlockable vault backend named {name:?}.")
        });
    };
    let Some(row) = runtime.source_status(profile, source.name()) else {
        return json!({
            "success": false,
            "error": format!("No unlockable vault backend named {name:?}.")
        });
    };
    if !row.enabled {
        return json!({
            "success": false,
            "error": format!("No unlockable vault backend named {name:?}.")
        });
    }
    if row.unlocked {
        return json!({
            "success": true,
            "backend": row.name,
            "already_unlocked": true
        });
    }
    let master = match prompts.unlock(&row.name, &row.display_name) {
        VaultPromptOutcome::Answered(master) if !master.is_empty() => master,
        VaultPromptOutcome::Answered(_) | VaultPromptOutcome::Declined => {
            return json!({
                "success": false,
                "error_type": "unlock_cancelled",
                "error": format!("The user declined to unlock {}.", row.display_name)
            });
        }
        VaultPromptOutcome::Unavailable => {
            return json!({
                "success": false,
                "error_type": "unlock_unavailable",
                "error": format!(
                    "{} is locked and this session cannot prompt for the master password (headless/cron/API). Unlock it from an interactive Hermes session or the Desktop app first.",
                    row.display_name
                )
            });
        }
    };
    match runtime.unlock(profile, &row.name, &master) {
        Ok(()) => json!({"success": true, "backend": row.name}),
        Err(error) => {
            let message =
                config_vault::scrub_secret_from_text(&error, &Value::String(master.clone()));
            json!({
                "success": false,
                "error_type": "unlock_failed",
                "error": message.chars().take(300).collect::<String>()
            })
        }
    }
}

fn unlock_for_source(
    profile: &Path,
    source: VaultLoginSource,
    runtime: &VaultRuntime,
    prompts: &dyn VaultPromptSurface,
) -> Option<Value> {
    let unlocked = unlock_backend_value(profile, source.name(), runtime, prompts);
    if unlocked.get("success").and_then(Value::as_bool) == Some(true) {
        None
    } else {
        Some(unlocked)
    }
}

/// Ask the user to unlock an external password manager for this session. The master password is
/// answered by the prompt surface (never the model), passed only to the manager CLI, and scrubbed
/// from any failure text.
pub fn vault_unlock(
    profile: &Path,
    backend: &str,
    runtime: &VaultRuntime,
    prompts: &dyn VaultPromptSurface,
) -> String {
    unlock_backend_value(profile, backend, runtime, prompts).to_string()
}

async fn vault_fill_with_prompts(
    profile: &Path,
    handle: &str,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
    runtime: &VaultRuntime,
    prompts: &dyn VaultPromptSurface,
) -> String {
    if let Some((nav_url, username)) = parse_browser_login_handle(handle) {
        return vault_fill_browser_login(profile, &nav_url, &username, endpoint, timeout, prompts)
            .await;
    }
    let (meta, client, session_id, actual_origin) =
        match check_page_origin(profile, handle, endpoint, timeout, runtime, prompts).await {
            Ok(value) => value,
            Err(refusal) => return refusal.to_string(),
        };
    // A card is never written into a page without explicit human confirmation, after the origin
    // guard passed and before any secret value is resolved or touched.
    if meta.kind == "payment"
        && prompts.confirm_payment(&meta.label, &actual_origin) != VaultPromptOutcome::Answered(())
    {
        return json!({
            "success": false,
            "error_type": "payment_declined",
            "error": "The user did not confirm filling this payment card. Do not retry; ask them instead."
        })
        .to_string();
    }
    // Re-admit at the write: a human takeover during the origin check or payment prompt must
    // refuse before any credential is resolved or lands in a page the human is typing into.
    if let Some(refusal) = human_lease_refusal(prompts) {
        return refusal.to_string();
    }
    // The origin guard passed; only now resolve the secret payload (local encrypted store or
    // an unlocked external manager through the shared vault runtime).
    let secret = match runtime.resolve_secret(profile, handle) {
        Ok(secret) => secret,
        Err(VaultResolveError::Locked { source }) => {
            return json!({
                "success": false,
                "error_type": "unlock_required",
                "error": format!("{} locked again; call browser_vault action=unlock.", source.display_name())
            })
            .to_string();
        }
        Err(error) => {
            return json!({
                "success": false,
                "error_type": "vault_error",
                "error": error.to_string()
            })
            .to_string();
        }
    };
    let secret_json = Value::Object(
        secret
            .iter()
            .map(|(key, value)| (key.clone(), Value::String(value.clone())))
            .collect(),
    );
    let nonce = operation_nonce();
    let outcome = if meta.kind == "login" {
        let identifier = meta
            .identifier
            .clone()
            .or_else(|| secret.get("identifier").cloned())
            .unwrap_or_default();
        let password = secret.get("password").cloned().unwrap_or_default();
        if password.is_empty() {
            return json!({"success": false, "error_type": "no_secret", "error": "Vault item has no saved password."}).to_string();
        }
        register_secret_value(&password);
        if !identifier.is_empty() {
            register_secret_value(&identifier);
        }
        fill_login_on_page(
            &client,
            &session_id,
            &meta,
            &identifier,
            &password,
            &actual_origin,
            &nonce,
            timeout,
            &secret_json,
        )
        .await
    } else {
        if meta.kind == "payment" {
            for value in secret.values() {
                register_secret_value(value);
            }
        }
        fill_checkout_on_page(
            &client,
            &session_id,
            &meta,
            &secret,
            &actual_origin,
            &nonce,
            timeout,
            &secret_json,
        )
        .await
    };
    // Every exit after the inspection removes this operation's own stamps.
    let _ = evaluate_script(&client, &session_id, &build_unstamp_js(&nonce), timeout).await;
    match outcome {
        Ok(result) => result.to_string(),
        Err(refusal) => refusal.to_string(),
    }
}

/// Fill a read-only real-profile saved login: origin-guard the current page, resolve the
/// password by letting the real-profile browser autofill it (origin + username re-checked),
/// and fill it through the same guarded login path. Never decrypts `Login Data`.
async fn vault_fill_browser_login(
    profile: &Path,
    nav_url: &str,
    username: &str,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
    prompts: &dyn VaultPromptSurface,
) -> String {
    let meta = match browser_login_meta(nav_url, username) {
        Ok(meta) => meta,
        Err(refusal) => return refusal.to_string(),
    };
    let (meta, client, session_id, actual_origin) =
        match check_page_origin_with_meta(meta, endpoint, timeout).await {
            Ok(value) => value,
            Err(refusal) => return refusal.to_string(),
        };
    if let Some(refusal) = human_lease_refusal(prompts) {
        return refusal.to_string();
    }
    let raw = crate::profile_config::read_config(profile).unwrap_or_default();
    let settings = hermes_config::browser::BrowserSettings::parse(&raw).unwrap_or_default();
    if !settings.use_real_profile {
        return json!({
            "success": false,
            "error_type": "browser_profile_disabled",
            "error": "browser.use_real_profile is off; the real-profile saved-login source is disabled."
        })
        .to_string();
    }
    let session = match crate::browser::real_profile_lifecycle::real_profile_cdp(profile, &settings)
        .await
    {
        Ok(Some(session)) => session,
        Ok(None) => {
            return json!({
                "success": false,
                "error_type": "browser_profile_disabled",
                "error": "browser.use_real_profile is off; the real-profile saved-login source is disabled."
            })
            .to_string();
        }
        Err(error) => {
            return json!({
                "success": false,
                "error_type": "real_profile_unavailable",
                "error": crate::redact::redact_sensitive_text(&error, true)
            })
            .to_string();
        }
    };
    let Some(password) = crate::browser::real_profile_logins::resolve_login_password(
        &session.cdp_url,
        nav_url,
        &actual_origin,
        username,
    )
    .await
    else {
        return json!({
            "success": false,
            "error_type": "resolve_failed",
            "error": "The browser did not autofill a saved password for this login. It may have been removed, need a chooser (several accounts on this site), redirect off its origin, or be unavailable in this session. Save it to the Hermes vault, or sign in in the browser."
        })
        .to_string();
    };
    register_secret_value(&password);
    if !username.is_empty() {
        register_secret_value(username);
    }
    let secret_json = json!({"password": password, "identifier": username});
    let nonce = operation_nonce();
    let outcome = fill_login_on_page(
        &client,
        &session_id,
        &meta,
        username,
        &password,
        &actual_origin,
        &nonce,
        timeout,
        &secret_json,
    )
    .await;
    let _ = evaluate_script(&client, &session_id, &build_unstamp_js(&nonce), timeout).await;
    match outcome {
        Ok(result) => result.to_string(),
        Err(refusal) => refusal.to_string(),
    }
}

pub async fn vault_fill(
    profile: &Path,
    handle: &str,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
    runtime: &VaultRuntime,
) -> String {
    vault_fill_with_prompts(
        profile,
        handle,
        endpoint,
        timeout,
        runtime,
        &UnavailableVaultPrompts,
    )
    .await
}

/// Mint a TOTP code for a saved login and type it into the page's one-time-code control. The
/// code is never returned in the tool result.
pub async fn vault_enter_code(
    profile: &Path,
    handle: &str,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
    runtime: &VaultRuntime,
) -> String {
    vault_enter_code_with_prompts(
        profile,
        handle,
        endpoint,
        timeout,
        runtime,
        &UnavailableVaultPrompts,
    )
    .await
}

async fn vault_enter_code_with_prompts(
    profile: &Path,
    handle: &str,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
    runtime: &VaultRuntime,
    prompts: &dyn VaultPromptSurface,
) -> String {
    let (meta, client, session_id, actual_origin) =
        match check_page_origin(profile, handle, endpoint, timeout, runtime, prompts).await {
            Ok(value) => value,
            Err(refusal) => return refusal.to_string(),
        };
    if !meta.has_otp {
        return json!({
            "success": false,
            "error_type": "no_otp",
            "error": "This login has no saved authenticator key; ask the user for the one-time code."
        })
        .to_string();
    }
    if let Some(refusal) = human_lease_refusal(prompts) {
        return refusal.to_string();
    }
    let Some(code) = runtime.resolve_otp(profile, handle) else {
        return json!({"success": false, "error_type": "no_otp", "error": "The saved authenticator key could not be used."}).to_string();
    };
    register_secret_value(&code);
    let secret = json!({"otp": code});
    let nonce = operation_nonce();
    let outcome: Result<Value, Value> = async {
        let inspect = evaluate_script(&client, &session_id, &build_inspection_js(&nonce), timeout)
            .await
            .map_err(|_| {
                page_refusal(
                    "eval_failed",
                    "Could not inspect page inputs: eval failed",
                )
            })?;
        let inspected = parse_page_payload(&inspect);
        let controls = parse_inspected_controls(&inspected)
            .map_err(|_| page_refusal("no_code_field", "Page input inspection returned no usable controls."))?;
        let otp_controls = classify_otp_controls(&controls);
        if otp_controls.is_empty() {
            return Err(page_refusal(
                "no_code_field",
                "No one-time-code field on the current page. If the site wants a passkey, hardware key or an approval tap in an app, tell the user to complete it on their device and wait for the page to move on.",
            ));
        }
        let fills = build_otp_fills(&otp_controls, &code);
        if fills.is_empty() {
            return Err(page_refusal(
                "no_code_field",
                "No one-time-code field on the current page.",
            ));
        }
        js_write(
            &client,
            &session_id,
            &fills,
            &actual_origin,
            &nonce,
            timeout,
            &secret,
        )
        .await?;
        let checked = verify_fills(
            &client,
            &session_id,
            &fills,
            &actual_origin,
            &nonce,
            false,
            timeout,
            &secret,
        )
        .await?;
        if !verify_landed(&checked, fills.len()) {
            return Err(page_refusal(
                "fill_reverted",
                "The page did not keep the one-time code in the code field. Nothing is filled.",
            ));
        }
        Ok(json!({
            "success": true,
            "kind": "login",
            "origin": actual_origin,
            "filled_fields": fills.len(),
            "code_entered": true,
        }))
    }
    .await;
    let _ = evaluate_script(&client, &session_id, &build_unstamp_js(&nonce), timeout).await;
    match outcome {
        Ok(result) => result.to_string(),
        Err(refusal) => refusal.to_string(),
    }
}

pub fn vault_list_with_runtime(profile: &Path, runtime: &VaultRuntime) -> String {
    match runtime.list_items(profile) {
        Ok(mut items) => {
            for meta in browser_profile_login_items(profile) {
                items.push(hermes_config::vault::backends::ListedVaultItem {
                    backend: "browser".to_owned(),
                    meta,
                });
            }
            let mut entries = Vec::new();
            for item in items {
                let meta = item.meta;
                let mut entry = json!({
                    "handle": meta.id,
                    "label": meta.label,
                    "kind": meta.kind,
                    "origin": meta.origin.unwrap_or_default(),
                    "backend": item.backend,
                    "available": meta.kind == "login" || !meta.allowed_origins.is_empty(),
                });
                if meta.allowed_origins.len() > 1 {
                    entry["allowed_origins"] = json!(meta.allowed_origins);
                }
                if let Some(identifier) = meta.identifier {
                    entry["identifier"] = json!(identifier);
                    entry["identifier_type"] = json!(
                        meta.identifier_type
                            .unwrap_or_else(|| "username".to_owned())
                    );
                }
                entries.push(entry);
            }
            let mut out = json!({"success": true, "items": entries});
            let locked: Vec<Value> = runtime
                .sources(profile)
                .into_iter()
                .filter(|row| row.enabled && row.needs_unlock && !row.unlocked)
                .map(|row| {
                    json!({
                        "backend": row.name,
                        "display_name": row.display_name,
                        "unlock": "browser_vault action=unlock",
                    })
                })
                .collect();
            if !locked.is_empty() {
                out["locked"] = json!(locked);
            }
            if out["items"].as_array().is_some_and(Vec::is_empty) {
                out["hint"] = json!(
                    "No saved logins. Never type or ask for a password yourself; saved items can be added by the user or the CLI."
                );
            }
            out.to_string()
        }
        Err(error) => json!({"success": false, "error": error.to_string()}).to_string(),
    }
}

pub fn vault_list(profile: &Path) -> String {
    let store = VaultStore::new(profile);
    match store.list_metadata() {
        Ok(items) => {
            let mut entries = Vec::new();
            for item in items {
                let mut entry = json!({
                    "handle": item.handle,
                    "label": item.label,
                    "kind": item.kind,
                    "origin": item.origin,
                    "available": item.kind == "login" || !item.origin.is_empty(),
                });
                if item.allowed_origins.len() > 1 {
                    entry["allowed_origins"] = json!(item.allowed_origins);
                }
                if let Some(identifier) = item.identifier {
                    entry["identifier"] = json!(identifier);
                    entry["identifier_type"] = json!(
                        item.identifier_type
                            .unwrap_or_else(|| "username".to_owned())
                    );
                }
                entries.push(entry);
            }
            let mut out = json!({"success": true, "items": entries});
            if out["items"].as_array().is_some_and(Vec::is_empty) {
                out["hint"] = json!(
                    "No saved logins. Never type or ask for a password yourself; saved items can be added by the user or the CLI."
                );
            }
            out.to_string()
        }
        Err(error) => json!({"success": false, "error": error}).to_string(),
    }
}

pub async fn handle_vault(
    profile: &Path,
    args: &Value,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
) -> String {
    let runtime = VaultRuntime::new();
    handle_vault_with_runtime(profile, args, endpoint, timeout, &runtime).await
}

/// Model-facing `browser_vault` dispatch over an explicit [`VaultRuntime`]: local encrypted
/// items plus any enabled/unlocked external password managers (1Password/Bitwarden) share the
/// same origin guard and secret-fill path.
pub async fn handle_vault_with_runtime(
    profile: &Path,
    args: &Value,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
    runtime: &VaultRuntime,
) -> String {
    handle_vault_with_runtime_and_prompts(
        profile,
        args,
        endpoint,
        timeout,
        runtime,
        &UnavailableVaultPrompts,
    )
    .await
}

/// [`handle_vault_with_runtime`] with an explicit prompt surface for external-manager unlock
/// and payment-card confirmation. Headless callers use the unavailable surface (fail closed).
pub async fn handle_vault_with_runtime_and_prompts(
    profile: &Path,
    args: &Value,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
    runtime: &VaultRuntime,
    prompts: &dyn VaultPromptSurface,
) -> String {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "list" => vault_list_with_runtime(profile, runtime),
        "fill" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            vault_fill_with_prompts(profile, handle, endpoint, timeout, runtime, prompts).await
        }
        "enter_code" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            if handle.is_empty() {
                return json!({
                    "success": false,
                    "error_type": "unknown_handle",
                    "error": "enter_code requires a saved login handle."
                })
                .to_string();
            }
            vault_enter_code_with_prompts(profile, handle, endpoint, timeout, runtime, prompts).await
        }
        "save_login" => {
            let label = args.get("label").and_then(Value::as_str).unwrap_or("");
            vault_save_login_with_prompts(profile, label, endpoint, timeout, runtime, prompts).await
        }
        "unlock" => {
            let backend = args.get("backend").and_then(Value::as_str).unwrap_or("");
            vault_unlock(profile, backend, runtime, prompts)
        }
        other => json!({
            "success": false,
            "error": format!("Unknown action {other:?}; use list, fill, save_login, enter_code or unlock.")
        })
        .to_string(),
    }
}

/// Keep the policy module linked for tests and future vault origin guards.
#[allow(dead_code)]
fn _policy_marker() -> bool {
    policy::url_is_blocked_literal("http://169.254.169.254/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_login_handles_and_snapshot_metadata_respect_consent() {
        let handle = browser_login_handle("https://example.com/login", "me@example.com");
        assert_eq!(
            handle,
            "browser:https://example.com/login\u{1f}me@example.com"
        );
        assert_eq!(
            parse_browser_login_handle(&handle),
            Some((
                "https://example.com/login".to_owned(),
                "me@example.com".to_owned()
            ))
        );
        assert!(parse_browser_login_handle("vault_x").is_none());
        let meta = browser_login_meta("https://example.com/login", "me@example.com").unwrap();
        assert_eq!(meta.kind, "login");
        assert_eq!(meta.origin.as_deref(), Some("https://example.com"));
        assert_eq!(meta.identifier.as_deref(), Some("me@example.com"));
        assert_eq!(meta.identifier_type.as_deref(), Some("username"));
        assert_eq!(meta.allowed_origins, vec!["https://example.com".to_owned()]);

        let temp = tempfile::tempdir().unwrap();
        let copy = temp.path().join("copy");
        std::fs::create_dir_all(copy.join("Default")).unwrap();
        let connection = rusqlite::Connection::open(copy.join("Default/Login Data")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE logins (origin_url TEXT, username_value TEXT, password_value BLOB, blacklisted_by_user INTEGER);
                 INSERT INTO logins VALUES ('https://example.com/login', 'me@example.com', x'deadbeef', 0);
                 INSERT INTO logins VALUES ('https://example.com/login', 'me@example.com', x'deadbeef', 0);
                 INSERT INTO logins VALUES ('file:///local', 'nobody', x'', 0);
                 INSERT INTO logins VALUES ('https://blocked.example/', 'x', x'', 1);",
            )
            .unwrap();
        drop(connection);
        let settings = hermes_config::browser::BrowserSettings {
            use_real_profile: true,
            ..hermes_config::browser::BrowserSettings::default()
        };
        let items = browser_profile_login_items_with(&settings, Some("chrome"), &copy);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, handle);
        assert_eq!(items[0].origin.as_deref(), Some("https://example.com"));
        assert_eq!(items[0].label, "example.com (me@example.com)");
        let mut consent_off = settings.clone();
        consent_off.use_real_profile = false;
        assert!(browser_profile_login_items_with(&consent_off, Some("chrome"), &copy).is_empty());
        assert!(browser_profile_login_items_with(&settings, Some("firefox"), &copy).is_empty());
    }

    #[test]
    fn origins_are_normalized_exactly() {
        assert_eq!(
            normalize_origin("HTTPS://Example.COM:443/login?x=1"),
            Some("https://example.com".to_owned())
        );
        assert_eq!(
            normalize_origin("http://localhost:3000/a"),
            Some("http://localhost:3000".to_owned())
        );
        assert_eq!(normalize_origin("about:blank"), None);
    }

    #[test]
    fn store_round_trips_without_exposing_secret_in_listing() {
        let temp = tempfile::tempdir().unwrap();
        let store = VaultStore::new(temp.path());
        store
            .add_login(
                "login-1",
                "Example",
                "https://example.com",
                "me@example.com",
                "hunter2",
            )
            .unwrap();
        let items = store.list().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].origin, "https://example.com");
        assert_eq!(items[0].secret["password"], "hunter2");
        let listed = vault_list(temp.path());
        assert!(!listed.contains("hunter2"));
        assert!(listed.contains("login-1"));
        let metadata = store.list_metadata().unwrap();
        assert!(metadata[0].secret.is_null());
        let encrypted = std::fs::read_to_string(store.store_path()).unwrap();
        assert!(!encrypted.contains("hunter2"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.store_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
