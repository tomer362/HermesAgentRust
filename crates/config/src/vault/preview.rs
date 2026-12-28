//! Bounded preview-page fill for `vault.preview.fill` (upstream
//! `tools/browser_vault_preview.py` + `tui_gateway/methods_vault.py::vault.preview.fill`).
//!
//! The page transport is an injectable [`PreviewPageBackend`] seam (the desktop renderer answers
//! `preview.act` requests in upstream). The store resolves the login only after the page origin
//! matches an origin the item was saved for, runs the guarded fill script, and returns only counts
//! and the origin — never the password or identifier. Backend failures discard any backend text
//! (an evaluated script can echo the credential) and report fixed safe text.

use std::path::Path;

use serde_json::Value;

use super::backends::{VaultResolveError, VaultRuntime};
use super::items::{login_fill_script, normalize_origin};

const UNAVAILABLE_ERROR: &str = "The preview page could not complete the secure vault operation. Keep the login page open in an updated desktop client, then retry.";
const ORIGIN_MISMATCH_ERROR: &str = "Vault fill was refused by the page guard.";
const UNSEEN_HANDLE_ERROR: &str = "no saved login with this handle";

/// Safe page-transport failure (never carries evaluated script text).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewError {
    pub error_type: String,
    pub error: String,
}

impl PreviewError {
    pub fn unavailable() -> Self {
        Self {
            error_type: "preview_unavailable".to_owned(),
            error: UNAVAILABLE_ERROR.to_owned(),
        }
    }
}

/// Injectable page seam. `page_origin` proves which origin the pinned tab is on before any secret
/// is read; `evaluate` runs the fill script and returns the page's JSON result.
pub trait PreviewPageBackend: Send + Sync {
    fn page_origin(&self, target: &str) -> Result<String, PreviewError>;
    fn evaluate(&self, target: &str, expression: &str) -> Result<Value, PreviewError>;
}

#[derive(Default)]
pub struct UnavailablePreviewBackend;

impl PreviewPageBackend for UnavailablePreviewBackend {
    fn page_origin(&self, _target: &str) -> Result<String, PreviewError> {
        Err(PreviewError::unavailable())
    }

    fn evaluate(&self, _target: &str, _expression: &str) -> Result<Value, PreviewError> {
        Err(PreviewError::unavailable())
    }
}

/// Metadata-only result of one preview fill (matching the upstream `vault.preview.fill` contract).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewFillOutcome {
    pub success: bool,
    pub filled_fields: Option<usize>,
    pub origin: Option<String>,
    pub error: Option<String>,
    pub error_type: Option<String>,
}

impl PreviewFillOutcome {
    fn failure(error_type: &str, error: impl Into<String>) -> Self {
        Self {
            success: false,
            filled_fields: Some(0),
            origin: None,
            error: Some(error.into()),
            error_type: Some(error_type.to_owned()),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("success".to_owned(), Value::Bool(self.success));
        if let Some(filled_fields) = self.filled_fields {
            object.insert("filled_fields".to_owned(), Value::from(filled_fields));
        }
        if let Some(origin) = &self.origin {
            object.insert("origin".to_owned(), Value::String(origin.clone()));
        }
        if let Some(error) = &self.error {
            object.insert("error".to_owned(), Value::String(error.clone()));
        }
        if let Some(error_type) = &self.error_type {
            object.insert("error_type".to_owned(), Value::String(error_type.clone()));
        }
        Value::Object(object)
    }
}

fn parse_page_result(value: Value) -> Value {
    match value {
        Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::Null),
        other => other,
    }
}

/// Run one preview fill against `backend`. `Err` carries a safe validation message (RPC code 5095);
/// page/guard refusals return `Ok(PreviewFillOutcome { success: false, .. })`.
pub fn fill_preview(
    runtime: &VaultRuntime,
    root: &Path,
    handle: &str,
    target: &str,
    backend: &dyn PreviewPageBackend,
) -> Result<PreviewFillOutcome, String> {
    let listed = match runtime.lookup_meta(root, handle) {
        Ok(Some(listed)) => listed,
        Ok(None) => return Err(UNSEEN_HANDLE_ERROR.to_owned()),
        Err(VaultResolveError::Locked { source }) => {
            return Ok(PreviewFillOutcome::failure(
                "unlock_required",
                format!("Unlock {} first.", source.display_name()),
            ));
        }
        Err(VaultResolveError::NotFound) => return Err(UNSEEN_HANDLE_ERROR.to_owned()),
        Err(VaultResolveError::Failed(message)) => return Err(message),
    };
    if listed.meta.kind != "login" {
        return Err(UNSEEN_HANDLE_ERROR.to_owned());
    }
    let raw_origin = match backend.page_origin(target) {
        Ok(origin) => origin,
        Err(_) => {
            return Ok(PreviewFillOutcome::failure(
                "preview_unavailable",
                UNAVAILABLE_ERROR,
            ));
        }
    };
    let Ok(origin) = normalize_origin(&raw_origin) else {
        return Ok(PreviewFillOutcome::failure(
            "no_page",
            "Could not determine the current page origin. Navigate to the login page first.",
        ));
    };
    let allowed = listed.meta.fill_origins();
    if !allowed.contains(&origin) {
        return Ok(PreviewFillOutcome::failure(
            "origin_mismatch",
            format!(
                "Refused: current page origin ({origin}) does not match the vault item's bound origin(s) ({}).",
                allowed.join(", ")
            ),
        ));
    }
    // Origin guard passed: only now resolve the password.
    let secret = match runtime.resolve_secret(root, handle) {
        Ok(secret) => secret,
        Err(VaultResolveError::Locked { source }) => {
            return Ok(PreviewFillOutcome::failure(
                "unlock_required",
                format!("Unlock {} first.", source.display_name()),
            ));
        }
        Err(VaultResolveError::NotFound) => return Err(UNSEEN_HANDLE_ERROR.to_owned()),
        Err(VaultResolveError::Failed(_)) => {
            return Ok(PreviewFillOutcome::failure(
                "no_secret",
                "The saved login could not be resolved.",
            ));
        }
    };
    let password = secret.get("password").map(String::as_str).unwrap_or("");
    if password.is_empty() {
        return Ok(PreviewFillOutcome::failure(
            "no_secret",
            "Vault item has no saved password.",
        ));
    }
    let identifier = listed
        .meta
        .identifier
        .clone()
        .or_else(|| secret.get("identifier").cloned())
        .unwrap_or_default();
    let expression = login_fill_script(&identifier, password, &origin);
    let evaluated = match backend.evaluate(target, &expression) {
        Ok(value) => parse_page_result(value),
        Err(_) => {
            return Ok(PreviewFillOutcome::failure(
                "preview_unavailable",
                UNAVAILABLE_ERROR,
            ));
        }
    };
    if let Some(error_type) = evaluated.get("error_type").and_then(Value::as_str) {
        return Ok(PreviewFillOutcome::failure(
            error_type,
            ORIGIN_MISMATCH_ERROR,
        ));
    }
    let filled = evaluated
        .get("filled_fields")
        .map(|value| match value {
            Value::Array(items) => items.len(),
            Value::Number(number) => number.as_u64().unwrap_or(0) as usize,
            _ => 0,
        })
        .unwrap_or(0);
    let result_origin = evaluated
        .get("origin")
        .and_then(Value::as_str)
        .and_then(|value| normalize_origin(value).ok())
        .unwrap_or(origin);
    Ok(PreviewFillOutcome {
        success: true,
        filled_fields: Some(filled),
        origin: Some(result_origin),
        error: None,
        error_type: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::{VaultRuntime, VaultStore};
    use std::sync::Mutex;

    struct FakePage {
        origin: std::result::Result<String, PreviewError>,
        result: std::result::Result<Value, PreviewError>,
        evaluations: Mutex<Vec<String>>,
    }

    impl PreviewPageBackend for FakePage {
        fn page_origin(&self, _target: &str) -> Result<String, PreviewError> {
            self.origin.clone()
        }

        fn evaluate(&self, _target: &str, expression: &str) -> Result<Value, PreviewError> {
            self.evaluations.lock().unwrap().push(expression.to_owned());
            self.result.clone()
        }
    }

    fn seed_login(root: &Path) -> String {
        VaultStore::new(root)
            .add_item(
                "login",
                "Example",
                &serde_json::json!({
                    "identifier_type": "email",
                    "identifier": "me@example.com",
                    "password": "preview-secret-password",
                }),
                Some("https://example.com"),
            )
            .unwrap()
            .id
    }

    #[test]
    fn preview_fill_checks_origin_before_evaluating_and_never_returns_secrets() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let handle = seed_login(root);
        let runtime = VaultRuntime::new();

        let wrong = FakePage {
            origin: Ok("https://phish.example.com/login".to_owned()),
            result: Ok(serde_json::json!({})),
            evaluations: Mutex::new(Vec::new()),
        };
        let outcome = fill_preview(&runtime, root, &handle, "tab-1", &wrong).unwrap();
        assert!(!outcome.success);
        assert_eq!(outcome.error_type.as_deref(), Some("origin_mismatch"));
        assert!(wrong.evaluations.lock().unwrap().is_empty());
        assert!(
            !outcome
                .to_json()
                .to_string()
                .contains("preview-secret-password")
        );

        let right = FakePage {
            origin: Ok("https://EXAMPLE.com/signin".to_owned()),
            result: Ok(Value::String(
                serde_json::json!({
                    "origin": "https://example.com",
                    "filled_fields": ["identifier", "password"],
                    "identifier_filled": true,
                })
                .to_string(),
            )),
            evaluations: Mutex::new(Vec::new()),
        };
        let outcome = fill_preview(&runtime, root, &handle, "tab-1", &right).unwrap();
        assert!(outcome.success);
        assert_eq!(outcome.filled_fields, Some(2));
        assert_eq!(outcome.origin.as_deref(), Some("https://example.com"));
        assert!(
            !outcome
                .to_json()
                .to_string()
                .contains("preview-secret-password")
        );
        let evaluations = right.evaluations.lock().unwrap();
        assert_eq!(evaluations.len(), 1);
        assert!(evaluations[0].contains("preview-secret-password"));

        let unavailable = UnavailablePreviewBackend;
        let outcome = fill_preview(&runtime, root, &handle, "tab-1", &unavailable).unwrap();
        assert_eq!(outcome.error_type.as_deref(), Some("preview_unavailable"));
        assert!(!outcome.error.unwrap().contains("preview-secret-password"));
    }
}
