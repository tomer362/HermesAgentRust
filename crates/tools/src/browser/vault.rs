//! Bounded model-blind local vault for `browser_vault`.
//!
//! Backed by the profile-scoped encrypted [`ConfigVaultStore`] (`<profile>/vault/vault.json.enc`,
//! 0600, authenticated ChaCha20-Poly1305, atomic replace). Secrets are never returned to the
//! model. Listing is metadata-only; a fill checks the current page origin against the item's
//! exact bound origins BEFORE resolving the password, registers resolved values in the exact-value
//! redaction registry, and sends the secret only over the CDP WebSocket inside a script that
//! re-asserts the origin immediately before writing. External managers/plugin backends remain
//! ported at the RPC/CLI layer (`VaultRuntime`) and are a recorded gap in this tool.

use std::path::{Path, PathBuf};

use reqwest::Url;
use serde_json::{Value, json};

use crate::browser::cdp::CdpClient;
use crate::browser::policy;
use hermes_config::vault::backends::{VaultResolveError, VaultRuntime};
use hermes_config::vault::{self as config_vault, VaultItemMeta, VaultStore as ConfigVaultStore};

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

async fn current_page_url(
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
    let result = client
        .call(
            "Runtime.evaluate",
            json!({"expression": "window.location.href", "returnByValue": true}),
            Some(&target_id),
            timeout,
            None,
        )
        .await?;
    let href = result
        .pointer("/result/value")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok((target_id, href.to_owned()))
}

fn parse_page_payload(result: &Value) -> Value {
    let raw = result
        .pointer("/result/value")
        .and_then(Value::as_str)
        .unwrap_or("{}");
    serde_json::from_str(raw).unwrap_or(Value::Null)
}

async fn check_page_origin(
    profile: &Path,
    handle: &str,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
    runtime: &VaultRuntime,
) -> Result<(VaultItemMeta, CdpClient, String, String), Value> {
    let meta = match runtime.lookup_meta(profile, handle) {
        Ok(Some(item)) => item.meta,
        Ok(None) => {
            return Err(json!({
                "success": false,
                "error_type": "unknown_handle",
                "error": format!("No vault item named {handle:?}.")
            }));
        }
        Err(VaultResolveError::Locked { source }) => {
            return Err(json!({
                "success": false,
                "error_type": "vault_locked",
                "error": format!("{} is locked; unlock it with `hermes vault unlock {}` before filling.", source.display_name(), source.name())
            }));
        }
        Err(error) => {
            return Err(json!({
                "success": false,
                "error_type": "vault_error",
                "error": error.to_string()
            }));
        }
    };
    if meta.kind != "login" {
        return Err(json!({
            "success": false,
            "error_type": "unsupported_kind",
            "error": "This bounded vault slice fills saved logins only."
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
    let (target_id, href) = match current_page_url(&client, timeout).await {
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
    Ok((meta, client, target_id, actual_origin))
}

pub async fn vault_fill(
    profile: &Path,
    handle: &str,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
    runtime: &VaultRuntime,
) -> String {
    let (meta, client, target_id, actual_origin) =
        match check_page_origin(profile, handle, endpoint, timeout, runtime).await {
            Ok(value) => value,
            Err(refusal) => return refusal.to_string(),
        };
    // The origin guard passed; only now resolve the secret payload (local encrypted store or
    // an unlocked external manager through the shared vault runtime).
    let secret = match runtime.resolve_secret(profile, handle) {
        Ok(secret) => secret,
        Err(VaultResolveError::Locked { source }) => {
            return json!({
                "success": false,
                "error_type": "vault_locked",
                "error": format!("{} is locked; unlock it with `hermes vault unlock {}` before filling.", source.display_name(), source.name())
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
    let identifier = meta
        .identifier
        .clone()
        .or_else(|| secret.get("identifier").cloned())
        .unwrap_or_default();
    let password = secret.get("password").cloned().unwrap_or_default();
    if password.is_empty() {
        return json!({"success": false, "error_type": "no_secret", "error": "Vault item has no saved password."}).to_string();
    }
    let expression = config_vault::login_fill_script(&identifier, &password, &actual_origin);
    let result = match client
        .call(
            "Runtime.evaluate",
            json!({"expression": expression, "returnByValue": true}),
            Some(&target_id),
            timeout,
            None,
        )
        .await
    {
        Ok(result) => result,
        Err(_) => {
            return json!({"success": false, "error_type": "eval_failed", "error": "The browser could not run the vault script."}).to_string();
        }
    };
    let parsed = parse_page_payload(&result);
    if let Some(error_type) = parsed.get("error_type").and_then(Value::as_str) {
        return json!({"success": false, "error_type": error_type, "error": "Vault fill was refused by the page guard."}).to_string();
    }
    let filled_fields = parsed
        .get("filled_fields")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let identifier_filled = parsed
        .get("identifier_filled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    json!({
        "success": true,
        "kind": "login",
        "origin": actual_origin,
        "filled_fields": filled_fields,
        "identifier_filled": identifier_filled,
    })
    .to_string()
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
    let (meta, client, target_id, actual_origin) =
        match check_page_origin(profile, handle, endpoint, timeout, runtime).await {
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
    let Some(code) = runtime.resolve_otp(profile, handle) else {
        return json!({"success": false, "error_type": "no_otp", "error": "The saved authenticator key could not be used."}).to_string();
    };
    let expected = serde_json::to_string(&actual_origin).unwrap_or_else(|_| "\"\"".to_owned());
    let code_js = serde_json::to_string(&code).unwrap_or_else(|_| "\"\"".to_owned());
    let expression = format!(
        r#"(() => {{
  const actualOrigin = window.location.origin;
  if (String(actualOrigin).toLowerCase() !== {expected}) {{
    return JSON.stringify({{error_type: "origin_mismatch", origin: actualOrigin}});
  }}
  const codeInput = document.querySelector('input[autocomplete="one-time-code"], input[name*="otp" i], input[name*="code" i], input[id*="otp" i], input[id*="code" i], input[type="tel"]');
  if (!codeInput) {{
    return JSON.stringify({{error_type: "no_code_field", origin: actualOrigin}});
  }}
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set;
  setter.call(codeInput, {code_js});
  codeInput.dispatchEvent(new Event("input", {{bubbles: true}}));
  codeInput.dispatchEvent(new Event("change", {{bubbles: true}}));
  return JSON.stringify({{origin: actualOrigin, filled: true}});
}})()"#,
        expected = expected,
        code_js = code_js,
    );
    let result = match client
        .call(
            "Runtime.evaluate",
            json!({"expression": expression, "returnByValue": true}),
            Some(&target_id),
            timeout,
            None,
        )
        .await
    {
        Ok(result) => result,
        Err(_) => {
            return json!({"success": false, "error_type": "eval_failed", "error": "The browser could not run the vault script."}).to_string();
        }
    };
    let parsed = parse_page_payload(&result);
    if let Some(error_type) = parsed.get("error_type").and_then(Value::as_str) {
        return json!({"success": false, "error_type": error_type, "error": "One-time-code entry was refused by the page guard."}).to_string();
    }
    json!({
        "success": true,
        "kind": "login",
        "origin": actual_origin,
        "code_entered": true,
    })
    .to_string()
}

pub fn vault_list_with_runtime(profile: &Path, runtime: &VaultRuntime) -> String {
    match runtime.list_items(profile) {
        Ok(items) => {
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
    let action = args.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "list" => vault_list_with_runtime(profile, runtime),
        "fill" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            vault_fill(profile, handle, endpoint, timeout, runtime).await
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
            vault_enter_code(profile, handle, endpoint, timeout, runtime).await
        }
        "save_login" => json!({
            "success": false,
            "error_type": "prompt_unavailable",
            "error": "This session has no masked credential prompt surface. Ask the user to add the login via `hermes vault add` / the desktop settings, then retry."
        })
        .to_string(),
        "unlock" => json!({
            "success": false,
            "error_type": "unlock_unavailable",
            "error": "External password manager unlock is available through `hermes vault unlock` / vault.unlock RPC; this tool has no master-password prompt surface."
        })
        .to_string(),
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
