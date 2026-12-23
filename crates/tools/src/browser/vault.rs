//! Bounded model-blind local vault for `browser_vault`.
//!
//! Secrets live in a profile-scoped 0600 JSON file and are never returned to the model. A fill
//! resolves the handle locally, requires the current page origin to match the item's exact bound
//! origin, and sends the secret only over the CDP WebSocket inside a script that re-asserts the
//! origin immediately before writing. Encryption-at-rest and external managers remain gaps.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use reqwest::Url;
use serde_json::{Value, json};

use crate::browser::cdp::CdpClient;
use crate::browser::policy;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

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
    path: PathBuf,
}

impl VaultStore {
    pub fn new(profile: &Path) -> Self {
        Self {
            path: profile.join("vault").join("items.json"),
        }
    }

    pub fn store_path(&self) -> &Path {
        &self.path
    }

    pub fn list(&self) -> Result<Vec<VaultItem>, String> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Ok(Vec::new());
        };
        let parsed: Value =
            serde_json::from_str(&text).map_err(|_| "Vault store is unreadable".to_owned())?;
        let mut items = Vec::new();
        for entry in parsed
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(handle) = entry.get("handle").and_then(Value::as_str) else {
                continue;
            };
            let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("login");
            if !matches!(kind, "login" | "payment" | "address") {
                continue;
            }
            let origin = entry.get("origin").and_then(Value::as_str).unwrap_or("");
            let allowed = entry
                .get("allowed_origins")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            items.push(VaultItem {
                handle: handle.to_owned(),
                kind: kind.to_owned(),
                label: entry
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                origin: origin.to_owned(),
                allowed_origins: allowed,
                identifier: entry
                    .get("identifier")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                identifier_type: entry
                    .get("identifier_type")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                secret: entry.get("secret").cloned().unwrap_or(Value::Null),
            });
        }
        Ok(items)
    }

    /// Programmatic insertion used by tests and future `hermes vault add` wiring.
    pub fn add_item(&self, item: VaultItem) -> Result<(), String> {
        let mut items = self.list()?;
        if let Some(existing) = items.iter_mut().find(|entry| entry.handle == item.handle) {
            *existing = item;
        } else {
            items.push(item);
        }
        self.save(&items)
    }

    fn save(&self, items: &[VaultItem]) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let entries: Vec<Value> = items
            .iter()
            .map(|item| {
                json!({
                    "handle": item.handle,
                    "kind": item.kind,
                    "label": item.label,
                    "origin": item.origin,
                    "allowed_origins": item.allowed_origins,
                    "identifier": item.identifier,
                    "identifier_type": item.identifier_type,
                    "secret": item.secret,
                })
            })
            .collect();
        let text = serde_json::to_string_pretty(&json!({"version": 1, "items": entries}))
            .map_err(|error| error.to_string())?;
        let temporary = self.path.with_file_name(format!(
            ".items.{}.{}.tmp",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&temporary, text.as_bytes()).map_err(|error| error.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&temporary, &self.path).map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            error.to_string()
        })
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
        self.add_item(VaultItem {
            handle: handle.to_owned(),
            kind: "login".to_owned(),
            label: label.to_owned(),
            origin: origin.clone(),
            allowed_origins: vec![origin],
            identifier: Some(identifier.to_owned()),
            identifier_type: Some(identifier_type.to_owned()),
            secret: json!({"identifier": identifier, "password": password}),
        })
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

fn js_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
}

fn login_fill_script(identifier: &str, password: &str, expected_origin: &str) -> String {
    format!(
        r#"(() => {{
  const expected = {expected};
  const actualOrigin = window.location.origin;
  if (String(actualOrigin).toLowerCase() !== expected) {{
    return JSON.stringify({{error_type: "origin_mismatch", origin: actualOrigin}});
  }}
  const setValue = (el, value) => {{
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set;
    setter.call(el, value);
    el.dispatchEvent(new Event("input", {{bubbles: true}}));
    el.dispatchEvent(new Event("change", {{bubbles: true}}));
  }};
  const passwordInput = document.querySelector('input[type="password"]');
  if (!passwordInput) {{
    return JSON.stringify({{error_type: "no_password_field", origin: actualOrigin}});
  }}
  let identifierInput = document.querySelector('input[autocomplete="username"], input[type="email"], input[name*="user" i], input[name*="email" i], input[id*="user" i], input[id*="email" i], input[type="text"]');
  const filled = [];
  let identifierFilled = false;
  if (identifierInput) {{
    setValue(identifierInput, {identifier});
    filled.push("identifier");
    identifierFilled = true;
  }}
  setValue(passwordInput, {password});
  filled.push("password");
  return JSON.stringify({{origin: actualOrigin, filled_fields: filled, identifier_filled: identifierFilled}});
}})()"#,
        expected = js_string(expected_origin),
        identifier = js_string(identifier),
        password = js_string(password),
    )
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

pub async fn vault_fill(
    profile: &Path,
    handle: &str,
    endpoint: Option<&str>,
    timeout: std::time::Duration,
) -> String {
    let store = VaultStore::new(profile);
    let items = match store.list() {
        Ok(items) => items,
        Err(error) => return json!({"success": false, "error": error}).to_string(),
    };
    let Some(item) = items.into_iter().find(|item| item.handle == handle) else {
        return json!({"success": false, "error_type": "unknown_handle", "error": format!("No vault item named {handle:?}.")}).to_string();
    };
    if item.kind != "login" {
        return json!({"success": false, "error_type": "unsupported_kind", "error": "This bounded vault slice fills saved logins only."}).to_string();
    }
    let allowed = allowed_origins(&item);
    if allowed.is_empty() {
        return json!({"success": false, "error_type": "no_origin", "error": "Vault item has no bound origin; credentials are filled only on the site they were saved for."}).to_string();
    }
    let Some(endpoint) = endpoint else {
        return json!({"success": false, "error_type": "supervisor_required", "error": "Vault fill requires a reachable supervised CDP browser session. Open the page with browser_exec first."}).to_string();
    };
    let client = match CdpClient::connect(endpoint, timeout).await {
        Ok(client) => client,
        Err(error) => {
            return json!({"success": false, "error_type": "supervisor_required", "error": crate::redact::redact_sensitive_text(&error, true)}).to_string();
        }
    };
    let (target_id, href) = match current_page_url(&client, timeout).await {
        Ok(value) => value,
        Err(error) => {
            return json!({"success": false, "error_type": "eval_failed", "error": crate::redact::redact_sensitive_text(&error, true)}).to_string();
        }
    };
    let Some(actual_origin) = normalize_origin(&href) else {
        return json!({"success": false, "error_type": "no_page", "error": "Could not determine the current page origin. Navigate to the login page first."}).to_string();
    };
    if !allowed.contains(&actual_origin) {
        return json!({
            "success": false,
            "error_type": "origin_mismatch",
            "error": format!("Refused: current page origin ({actual_origin}) does not match the vault item's bound origin(s) ({}).", allowed.join(", "))
        })
        .to_string();
    }
    let identifier = item
        .secret
        .get("identifier")
        .and_then(Value::as_str)
        .or(item.identifier.as_deref())
        .unwrap_or("");
    let password = item
        .secret
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or("");
    if password.is_empty() {
        return json!({"success": false, "error_type": "no_secret", "error": "Vault item has no saved password."}).to_string();
    }
    let expression = login_fill_script(identifier, password, &actual_origin);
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
    let raw = result
        .pointer("/result/value")
        .and_then(Value::as_str)
        .unwrap_or("{}");
    let parsed: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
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

pub fn vault_list(profile: &Path) -> String {
    let store = VaultStore::new(profile);
    match store.list() {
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
    let action = args.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "list" => vault_list(profile),
        "fill" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            vault_fill(profile, handle, endpoint, timeout).await
        }
        "save_login" => json!({
            "success": false,
            "error_type": "prompt_unavailable",
            "error": "This session has no masked credential prompt surface. Ask the user to add the login via `hermes vault add` / the desktop settings, then retry."
        })
        .to_string(),
        "enter_code" => json!({
            "success": false,
            "error_type": "prompt_unavailable",
            "error": "One-time-code minting/prompting is not ported in this bounded vault slice."
        })
        .to_string(),
        "unlock" => json!({
            "success": false,
            "error_type": "unlock_unavailable",
            "error": "External password managers are not ported in this bounded vault slice."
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
