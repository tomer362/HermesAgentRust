//! In-memory trace of the final provider request bodies.
//!
//! The adapters assemble a wire body, apply provider quirks and custom `extra_body` overrides,
//! and record the exact JSON body that is sent. This mirrors the request payload side of
//! upstream `agent/api_request_hooks.py` (`_api_request_payload_for_hook`) without coupling the
//! provider crate to a lifecycle/hook dispatcher. The trace never persists to disk or logs by
//! default; callers attach a [`RequestTrace`] handle explicitly and inspect its events.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One final request body sent to a provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestTraceEvent {
    pub api_mode: String,
    pub provider: Option<String>,
    pub profile: Option<String>,
    pub model: String,
    pub base_url: String,
    pub body: Value,
}

/// Cloneable collector for [`RequestTraceEvent`]s.
#[derive(Clone, Default)]
pub struct RequestTrace {
    events: Arc<Mutex<Vec<RequestTraceEvent>>>,
}

impl RequestTrace {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(
        &self,
        api_mode: &'static str,
        provider: Option<String>,
        model: &str,
        base_url: &str,
        body: &Value,
    ) {
        let profile = crate::request_policy::resolve_profile_name(provider.as_deref(), base_url);
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(model)
            .to_owned();
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(RequestTraceEvent {
                api_mode: api_mode.to_owned(),
                provider,
                profile,
                model,
                base_url: base_url.to_owned(),
                body: body.clone(),
            });
    }

    pub fn events(&self) -> Vec<RequestTraceEvent> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn bodies(&self) -> Vec<Value> {
        self.events().into_iter().map(|event| event.body).collect()
    }

    pub fn last(&self) -> Option<RequestTraceEvent> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last()
            .cloned()
    }

    pub fn clear(&self) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn records_final_body_and_resolved_profile() {
        let trace = RequestTrace::new();
        trace.record(
            "chat_completions",
            Some("deepseek".into()),
            "deepseek-v4-pro",
            "https://api.deepseek.com/v1",
            &json!({"model": "deepseek-v4-pro", "thinking": {"type": "enabled"}}),
        );
        let events = trace.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].api_mode, "chat_completions");
        assert_eq!(events[0].profile.as_deref(), Some("deepseek"));
        assert_eq!(events[0].body["thinking"]["type"], "enabled");
        assert_eq!(trace.last().unwrap().model, "deepseek-v4-pro");
        trace.clear();
        assert!(trace.bodies().is_empty());
    }
}
