//! `diagnostics.share_nous`: build a force-redacted support bundle and hand it to an injectable
//! upload seam. The default backend fails closed with a structured `{ok: false, error}` envelope
//! (no network I/O); hosts/tests inject their own [`DiagnosticsBackend`].

use std::collections::BTreeMap;
use std::path::Path;

use hermes_tools::redact::redact_debug_support_text;
use serde_json::{Map, Value, json};

const DEFAULT_LOG_LINES: i64 = 200;
const MAX_ERROR_CONTEXT_CHARS: usize = 8_000;
const MAX_EXTRA_FILE_CHARS: usize = 524_288;
const MAX_EXTRA_FILES: usize = 4;
const MAX_LABEL_CHARS: usize = 64;

/// Injectable diagnostics upload seam. A returned object may carry `viewUrl`/`view_url`, `id`,
/// and `expiresAt`/`expires_at`; an `Err` is redacted and rendered in the result envelope.
pub trait DiagnosticsBackend: Send + Sync {
    fn upload(&self, _bundle: &BTreeMap<String, String>) -> Result<Value, String> {
        Err("diagnostics upload is unavailable on this backend (no network support)".to_owned())
    }
}

pub(crate) struct UnavailableDiagnosticsBackend;

impl DiagnosticsBackend for UnavailableDiagnosticsBackend {}

fn safe_client_label(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.chars().count() > MAX_LABEL_CHARS
        || !trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn redact_capped(text: &str, limit: usize) -> String {
    redact_debug_support_text(text, Some(limit))
}

fn build_bundle(profile_root: &Path, params: &Map<String, Value>) -> BTreeMap<String, String> {
    let log_lines = params
        .get("log_lines")
        .and_then(Value::as_i64)
        .filter(|lines| (10..=2000).contains(lines))
        .unwrap_or(DEFAULT_LOG_LINES);
    let mut bundle = BTreeMap::new();
    let summary = format!(
        "Hermes diagnostics bundle\nversion: {}\nos: {}\narch: {}\nlog_lines: {log_lines}\nprofile: {}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        profile_root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("default"),
    );
    bundle.insert(
        "summary.txt".to_owned(),
        redact_debug_support_text(&summary, None),
    );
    if let Some(error_context) = params
        .get("error_context")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        bundle.insert(
            "error-context.txt".to_owned(),
            redact_capped(error_context, MAX_ERROR_CONTEXT_CHARS),
        );
    }
    if let Some(extra) = params.get("extra_files").and_then(Value::as_object) {
        for (label, text) in extra.iter().take(MAX_EXTRA_FILES) {
            let Some(safe) = safe_client_label(label) else {
                continue;
            };
            let Some(text) = text.as_str().map(str::trim).filter(|text| !text.is_empty()) else {
                continue;
            };
            bundle.insert(
                format!("client/{safe}"),
                redact_capped(text, MAX_EXTRA_FILE_CHARS),
            );
        }
    }
    bundle
}

pub(crate) fn share_nous(
    profile_root: &Path,
    params: &Map<String, Value>,
    backend: &dyn DiagnosticsBackend,
) -> Value {
    let bundle = build_bundle(profile_root, params);
    match backend.upload(&bundle) {
        Ok(info) => {
            let field = |keys: &[&str]| {
                keys.iter()
                    .find_map(|key| info.get(*key).filter(|value| !value.is_null()).cloned())
            };
            let view_url = field(&["viewUrl", "view_url"]);
            let upload_id = field(&["id"]);
            if view_url.is_none() && upload_id.is_none() {
                return json!({
                    "ok": false,
                    "error": "upload succeeded but returned no view URL or id",
                });
            }
            json!({
                "ok": true,
                "view_url": view_url.unwrap_or(Value::Null),
                "upload_id": upload_id.unwrap_or(Value::Null),
                "expires_at": field(&["expiresAt", "expires_at"]).unwrap_or(Value::Null),
            })
        }
        Err(error) => json!({
            "ok": false,
            "error": redact_debug_support_text(&error, None),
        }),
    }
}
