//! Credential-vault JSON-RPC handlers — the Desktop's door to the local vault.
//!
//! Bounded port of upstream `tui_gateway/methods_vault.py`:
//!
//! * `vault.list` — metadata only across the local encrypted vault and unlocked password managers;
//! * `vault.add` — validates through `VaultStore.add_item`, secret values never in the response and
//!   scrubbed from error text;
//! * `vault.remove` — `{removed: bool}` by id;
//! * `vault.sources` / `vault.source.set` — external login manager status and `vault.<name>.enabled`
//!   toggle (disabling also locks the manager);
//! * `vault.unlock` / `vault.lock` — per-session manager unlock with the master password consumed by
//!   the manager CLI and lock of one/all managers;
//! * `vault.preview.fill` — guarded fill into a pinned preview page via the injectable page backend.
//!
//! JSON-RPC error code 5095 is a vault failure (validation + store errors), matching upstream.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value, json};

use hermes_config::vault::{
    PreviewPageBackend, VaultRuntime, VaultStore, fill_preview, scrub_secret_from_text,
};

use crate::protocol::{INTERNAL_ERROR, RpcError};

pub const VAULT_ERROR_CODE: i32 = 5095;

fn vault_error(message: impl Into<String>) -> RpcError {
    RpcError::new(VAULT_ERROR_CODE, message.into())
}

fn required_string(
    params: &Map<String, Value>,
    key: &str,
    message: &str,
) -> Result<String, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| vault_error(message))
}

fn handle_sync(
    root: &Path,
    method: &str,
    params: &Map<String, Value>,
    runtime: &VaultRuntime,
    preview: &dyn PreviewPageBackend,
) -> Result<Value, RpcError> {
    match method {
        "vault.list" => {
            let items = runtime
                .list_items(root)
                .map_err(|error| vault_error(error.to_string()))?;
            Ok(json!({
                "items": items.iter().map(|item| item.to_json()).collect::<Vec<_>>(),
            }))
        }
        "vault.add" => {
            let secret = match params.get("secret") {
                Some(Value::Object(map)) if !map.is_empty() => Value::Object(map.clone()),
                _ => return Err(vault_error("secret payload is required")),
            };
            let kind = params.get("kind").and_then(Value::as_str).unwrap_or("");
            let label = params.get("label").and_then(Value::as_str).unwrap_or("");
            let origin = params.get("origin").and_then(Value::as_str);
            let store = VaultStore::new(root);
            match store.add_item(kind, label, &secret, origin) {
                Ok(meta) => Ok(json!({"id": meta.id})),
                Err(error) => Err(vault_error(scrub_secret_from_text(
                    &error.to_string(),
                    &secret,
                ))),
            }
        }
        "vault.remove" => {
            let id = required_string(params, "id", "id is required")?;
            let store = VaultStore::new(root);
            let removed = store
                .remove_item(&id)
                .map_err(|error| vault_error(error.to_string()))?;
            Ok(json!({"removed": removed}))
        }
        "vault.sources" => Ok(json!({
            "sources": runtime
                .sources(root)
                .iter()
                .map(|row| row.to_json())
                .collect::<Vec<_>>(),
        })),
        "vault.source.set" => {
            let name = required_string(params, "name", "name is required")?;
            let enabled = params
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            runtime
                .set_source_enabled(root, &name, enabled)
                .map_err(vault_error)?;
            Ok(json!({"name": name, "enabled": enabled}))
        }
        "vault.unlock" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let password = params.get("password").and_then(Value::as_str).unwrap_or("");
            if password.is_empty() {
                return Err(vault_error("master password is required"));
            }
            runtime
                .unlock(root, name, password)
                .map_err(|error| vault_error(scrub_secret_from_text(&error, &json!(password))))?;
            Ok(json!({"name": name, "unlocked": true}))
        }
        "vault.lock" => {
            let name = params.get("name").and_then(Value::as_str).map(str::trim);
            runtime.lock(root, name.filter(|name| !name.is_empty()));
            Ok(json!({"locked": true}))
        }
        "vault.preview.fill" => {
            let handle = required_string(params, "handle", "handle and target are required")?;
            let target = required_string(params, "target", "handle and target are required")?;
            let outcome =
                fill_preview(runtime, root, &handle, &target, preview).map_err(vault_error)?;
            Ok(outcome.to_json())
        }
        other => Err(RpcError::new(
            INTERNAL_ERROR,
            format!("unsupported vault method {other}"),
        )),
    }
}

/// Blocking-safe vault method runner; called on the blocking pool so unlock/list CLI calls do not
/// hold the socket's ordered request lane.
pub async fn handle(
    root: PathBuf,
    method: String,
    params: Map<String, Value>,
    runtime: Arc<VaultRuntime>,
    preview: Arc<dyn PreviewPageBackend>,
) -> Result<Value, RpcError> {
    tokio::task::spawn_blocking(move || {
        handle_sync(&root, &method, &params, runtime.as_ref(), preview.as_ref())
    })
    .await
    .map_err(|error| RpcError::new(INTERNAL_ERROR, error.to_string()))?
}
