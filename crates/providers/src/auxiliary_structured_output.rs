//! Structured-output (`response_format`) capability gating for auxiliary requests, mirroring
//! `agent/auxiliary_structured_output.py`.
//!
//! Two sources decide whether an auxiliary request may carry a `response_format` type up front:
//! the provider profile's `unsupported_response_formats` (DeepSeek's native API only implements
//! `json_object` for example), and a process memo of route/model/type triples that already
//! rejected the format capability. A 400/422 rejection retries once without the field and, when
//! the error names the capability rather than this request's schema, remembers the triple so
//! later calls drop it before the first request.

use std::collections::BTreeSet;
use std::error::Error;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use crate::auxiliary_recovery;
use crate::provider_data;
use crate::registry;

const CAPABILITY_REJECTION_MARKERS: [&str; 9] = [
    "unavailable",
    "does not support",
    "doesn't support",
    "not supported",
    "unsupported parameter",
    "unsupported_parameter",
    "unknown parameter",
    "unrecognized request argument",
    "unrecognized parameter",
];

static REJECTED_ROUTES: OnceLock<Mutex<BTreeSet<(String, String, String)>>> = OnceLock::new();

fn rejected_routes() -> &'static Mutex<BTreeSet<(String, String, String)>> {
    REJECTED_ROUTES.get_or_init(|| Mutex::new(BTreeSet::new()))
}

/// Endpoint host:port when known, else the provider name (`_route_key`).
pub fn route_key(provider: Option<&str>, base_url: &str) -> String {
    if let Ok(url) = reqwest::Url::parse(base_url.trim())
        && let Some(host) = url.host_str().map(str::to_ascii_lowercase)
        && !host.is_empty()
    {
        return match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host,
        };
    }
    provider.unwrap_or("").trim().to_ascii_lowercase()
}

/// The provider profile's declared unsupported `response_format` types. A `custom` route whose
/// base URL belongs to a profiled provider inherits that provider's unsupported types.
pub fn profile_unsupported_formats(provider: Option<&str>, base_url: &str) -> Vec<&'static str> {
    let raw = provider.unwrap_or("").trim().to_ascii_lowercase();
    let profile_name = if raw == "custom" || raw.starts_with("custom:") {
        if base_url.trim().is_empty() {
            None
        } else {
            registry::infer_provider_from_url(base_url).map(|profile| profile.name.to_owned())
        }
    } else {
        crate::request_policy::resolve_profile_name(provider, base_url)
    };
    let Some(profile_name) = profile_name else {
        return Vec::new();
    };
    provider_data::resolve_provider_data(&profile_name)
        .or_else(|| provider_data::provider_data(&profile_name))
        .map(|data| data.unsupported_response_formats.to_vec())
        .unwrap_or_default()
}

/// Whether a structured-output rejection names the route/model capability (memoizable) rather
/// than this request's schema (retry once, remember nothing).
pub fn is_capability_rejection(error_text: &str) -> bool {
    let lower = error_text.to_ascii_lowercase();
    if lower.contains("invalid schema") {
        return false;
    }
    CAPABILITY_REJECTION_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
        || lower.contains("unavailable")
}

/// Whether an auxiliary adapter error is a 400/422 rejecting the structured-output field.
pub fn is_structured_output_rejection(error: &(dyn Error + 'static)) -> bool {
    let (status, text) = if let Some(failure) = auxiliary_recovery::model_failure(error) {
        if failure
            .status
            .is_some_and(|status| !matches!(status, 400 | 422))
        {
            return false;
        }
        let mut text = String::new();
        if let Some(body) = failure.body.as_deref() {
            text.push_str(body);
            text.push('\n');
        }
        text.push_str(&failure.message);
        (failure.status, text)
    } else {
        (None, error.to_string())
    };
    if status.is_some_and(|status| !matches!(status, 400 | 422)) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    if ["guided_grammar", "xgrammar", "compile_grammar_error"]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return true;
    }
    if lower.contains("extra inputs are not permitted")
        && (lower.contains("response_format") || lower.contains("output_config"))
    {
        return true;
    }
    if lower.contains("response_format") && lower.contains("unavailable") {
        return true;
    }
    if lower.contains("response_format") && lower.contains("json_schema") {
        return true;
    }
    if [
        "response mime type",
        "response_schema",
        "response_json_schema",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return true;
    }
    ["response_format", "output_config"].iter().any(|param| {
        lower.contains(param)
            && CAPABILITY_REJECTION_MARKERS
                .iter()
                .any(|marker| lower.contains(marker))
    })
}

/// Record that this route/model rejected the capability for `format_type`. Only capability
/// rejections are remembered; schema-validation 400s stay per-request retries.
pub fn remember_structured_output_rejection(
    provider: Option<&str>,
    base_url: &str,
    model: &str,
    format_type: &str,
    error_text: &str,
) {
    if format_type.trim().is_empty() || !is_capability_rejection(error_text) {
        return;
    }
    rejected_routes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((
            route_key(provider, base_url),
            model.trim().to_owned(),
            format_type.trim().to_owned(),
        ));
}

/// Clear the process rejection memo (tests / profile switches).
#[doc(hidden)]
pub fn clear_structured_output_rejections() {
    rejected_routes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

/// Return `extra_body` minus a `response_format` whose type this route+model is known (profile
/// declared or process-memoized) to reject; unchanged otherwise.
pub fn without_unsupported_response_format(
    extra_body: Value,
    provider: Option<&str>,
    base_url: &str,
    model: Option<&str>,
    task: Option<&str>,
) -> Value {
    let _ = task;
    let Some(object) = extra_body.as_object() else {
        return extra_body;
    };
    let Some(format_type) = object
        .get("response_format")
        .and_then(|value| value.get("type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return extra_body;
    };
    let declared = profile_unsupported_formats(provider, base_url).contains(&format_type);
    let remembered = rejected_routes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&(
            route_key(provider, base_url),
            model.unwrap_or("").trim().to_owned(),
            format_type.to_owned(),
        ));
    if !declared && !remembered {
        return extra_body;
    }
    let mut stripped = object.clone();
    stripped.remove("response_format");
    Value::Object(stripped)
}

/// Copy of an extra-body map without `response_format`; `None` when the field was absent (so a
/// retry is never re-sent unchanged).
pub fn without_structured_output_format(extra_body: &Value) -> Option<Value> {
    let object = extra_body.as_object()?;
    let mut stripped = object.clone();
    stripped
        .remove("response_format")
        .map(|_| Value::Object(stripped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deepseek_profile_and_custom_host_strip_json_schema_up_front() {
        let input = json!({"response_format": {"type": "json_schema", "json_schema": {}}});
        let stripped = without_unsupported_response_format(
            input.clone(),
            Some("deepseek"),
            "https://api.deepseek.com/v1",
            Some("deepseek-chat"),
            Some("goal_judge"),
        );
        assert!(stripped.get("response_format").is_none());
        // A custom route pointed at the profiled host inherits the declaration.
        let custom = without_unsupported_response_format(
            input.clone(),
            Some("custom"),
            "https://api.deepseek.com/v1",
            Some("deepseek-chat"),
            None,
        );
        assert!(custom.get("response_format").is_none());
        // json_object is supported by DeepSeek and survives.
        let json_object = without_unsupported_response_format(
            json!({"response_format": {"type": "json_object"}}),
            Some("deepseek"),
            "https://api.deepseek.com/v1",
            Some("deepseek-chat"),
            None,
        );
        assert!(json_object.get("response_format").is_some());
        // Unknown custom endpoint keeps the caller's format.
        let unknown = without_unsupported_response_format(
            input.clone(),
            Some("custom"),
            "https://other-relay.example/v1",
            Some("other-model"),
            None,
        );
        assert!(unknown.get("response_format").is_some());
        assert!(without_structured_output_format(&input).is_some());
        assert!(without_structured_output_format(&json!({"temperature": 1})).is_none());
    }

    #[test]
    fn capability_rejections_are_remembered_but_schema_errors_are_not() {
        let error = hermes_runtime::compaction::ModelFailure::http(
            400,
            "model HTTP status 400 Bad Request",
        )
        .with_error_response(
            Some("This response_format type is unavailable now".to_owned()),
            Vec::new(),
        );
        let boxed: hermes_runtime::AdapterError = Box::new(error);
        assert!(is_structured_output_rejection(&*boxed));
        assert!(is_capability_rejection(
            "This response_format type is unavailable now"
        ));
        assert!(!is_capability_rejection(
            "Invalid schema for response_format 'json_schema': additionalProperties must be false"
        ));
        remember_structured_output_rejection(
            Some("relay"),
            "https://memo-relay.example/v1",
            "memo-model",
            "json_schema",
            "This response_format type is unavailable now",
        );
        let stripped = without_unsupported_response_format(
            json!({"response_format": {"type": "json_schema"}}),
            Some("relay"),
            "https://memo-relay.example/v1",
            Some("memo-model"),
            None,
        );
        assert!(stripped.get("response_format").is_none());
        // A different model on the same endpoint still gets its own capability probe.
        let other = without_unsupported_response_format(
            json!({"response_format": {"type": "json_schema"}}),
            Some("relay"),
            "https://memo-relay.example/v1",
            Some("other-model"),
            None,
        );
        assert!(other.get("response_format").is_some());
    }
}
