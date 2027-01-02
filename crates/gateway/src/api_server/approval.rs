//! Gateway approval transport for streamed chat turns.
//!
//! Upstream registers a streaming completion as a run keyed by its completion ID
//! (`api_server_openai_routes.py::_register_stream_approval`), emits an
//! `approval.request` SSE event when a tool call needs a human, and takes the
//! answer at `POST /v1/runs/{run_id}/approval` (`api_server_runs.py::
//! _handle_run_approval`). The run lifecycle routes live in `runs.rs`; pending
//! approvals share [`crate::approval::ApprovalRegistry`] with messaging turns.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use hermes_contracts::SessionId;
use hermes_runtime::approval::{
    ApprovalPrompt, ApprovalRequest, ApprovalScope, PromptChoice, SessionApprovals,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::GatewayState;
use crate::approval::ApprovalWait;
pub use crate::approval::{ApprovalRegistry, Resolution, RunGuard};

const MAX_REQUEST_ID_CHARS: usize = 256;

/// Asks the streaming client through an `approval.request` SSE event.
pub struct SsePrompt {
    pub registry: Arc<ApprovalRegistry>,
    pub run_id: String,
    pub session_id: String,
    pub timeout_seconds: u64,
    pub events: mpsc::UnboundedSender<Value>,
}

/// Upstream `_approval_event_choices`.
fn event_choices(allow_session: bool, allow_permanent: bool) -> Vec<&'static str> {
    if !allow_session {
        vec!["once", "deny"]
    } else if allow_permanent {
        vec!["once", "session", "always", "deny"]
    } else {
        vec!["once", "session", "deny"]
    }
}

#[async_trait]
impl ApprovalPrompt for SsePrompt {
    async fn ask(&self, session: &SessionId, request: &ApprovalRequest<'_>) -> PromptChoice {
        let Some(request_id) = self.registry.begin_run_request_with_session(
            &self.run_id,
            session.as_str(),
            request,
            None,
        ) else {
            return PromptChoice::Unavailable;
        };
        let (allow_session, allow_permanent, rule) = match request.scope {
            ApprovalScope::Once => (false, false, ""),
            ApprovalScope::Session(rule) => (true, false, rule),
            ApprovalScope::Permanent(rule) => (true, true, rule),
        };
        let pattern_key = if rule.is_empty() {
            request.tool_name.to_owned()
        } else {
            format!("{}:{rule}", request.tool_name)
        };
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let display =
            hermes_tools::redact::redact_approval_display(request.description, true, false);
        let event = json!({
            "command": display.clone(),
            "pattern_key": pattern_key,
            "pattern_keys": [pattern_key],
            "description": display,
            "allow_permanent": allow_permanent,
            "allow_session": allow_session,
            "request_id": request_id,
            "timeout_s": self.timeout_seconds,
            "event": "approval.request",
            "run_id": self.run_id,
            "timestamp": timestamp,
            "session_id": self.session_id,
            "choices": event_choices(allow_session, allow_permanent),
        });
        if self.events.send(event).is_err() {
            let _ = self.registry.withdraw_request(&request_id, "notify_failed");
            return PromptChoice::Unavailable;
        }
        match self
            .registry
            .wait_for_request(&request_id, None, None)
            .await
        {
            ApprovalWait::Resolved(choice) => choice,
            ApprovalWait::TimedOut => PromptChoice::TimedOut,
            ApprovalWait::Cancelled => PromptChoice::Unavailable,
        }
    }
}

/// Everything a streamed or messaging turn needs to prompt and keep its grants.
pub struct StreamApprovals {
    pub approvals: SessionApprovals<'static>,
    pub prompt: Arc<dyn ApprovalPrompt>,
}

/// Upstream `canonical_approval_choice` plus the four answers the route accepts.
fn parse_choice(raw: Option<&Value>) -> Option<(&'static str, PromptChoice)> {
    let text = raw.and_then(Value::as_str)?;
    crate::approval::prompt_choice(text)
}

pub(super) fn openai_error(status: StatusCode, message: &str, code: Option<&str>) -> Response {
    (
        status,
        Json(json!({"error": {
            "message": message,
            "type": "invalid_request_error",
            "param": null,
            "code": code,
        }})),
    )
        .into_response()
}

/// `POST /v1/runs/{run_id}/approval`.
pub async fn answer(
    State(state): State<GatewayState>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let owner = match super::rooms::authorize_run_request(
        &state,
        &headers,
        Some("approve"),
        &Method::POST,
        &uri,
    ) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    if !state.approvals.owns(&run_id, &owner) {
        return openai_error(
            StatusCode::NOT_FOUND,
            &format!("Run not found: {run_id}"),
            Some("run_not_found"),
        );
    }
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        return openai_error(StatusCode::BAD_REQUEST, "Invalid JSON", None);
    };
    let request_id = match body.get("request_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(text))
            if !text.trim().is_empty() && text.trim().chars().count() <= MAX_REQUEST_ID_CHARS =>
        {
            Some(text.trim().to_owned())
        }
        Some(_) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "Approval request_id is invalid.",
                Some("invalid_approval_request"),
            );
        }
    };
    let Some((choice, prompt_choice)) = parse_choice(body.get("choice")) else {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "Invalid approval choice; expected one of: always, deny, once, session",
            Some("invalid_approval_choice"),
        );
    };
    let room_scoped = !super::rooms::room_grant_token(&headers).is_empty();
    let resolve_all = super::messages::coerce_request_bool(body.get("all"))
        || super::messages::coerce_request_bool(body.get("resolve_all"));
    if room_scoped {
        if !matches!(choice, "once" | "deny") {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "Room approvals require once or deny",
                Some("invalid_approval_choice"),
            );
        }
        if resolve_all {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "Room approvals can resolve only one exact request",
                Some("invalid_approval_scope"),
            );
        }
        if request_id.is_none() {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "Room approvals require the exact request_id.",
                Some("approval_request_required"),
            );
        }
    }
    match state.approvals.resolve(
        &run_id,
        &owner,
        request_id.as_deref(),
        resolve_all,
        prompt_choice,
    ) {
        Resolution::NotFound => openai_error(
            StatusCode::NOT_FOUND,
            &format!("Run not found: {run_id}"),
            Some("run_not_found"),
        ),
        Resolution::NotActive => openai_error(
            StatusCode::CONFLICT,
            &format!("Run has no active approval session: {run_id}"),
            Some("approval_not_active"),
        ),
        Resolution::NotPending => openai_error(
            StatusCode::CONFLICT,
            &format!("Run has no pending approval: {run_id}"),
            Some("approval_not_pending"),
        ),
        Resolution::Resolved(resolved) => {
            let mut response = json!({
                "object": "hermes.run.approval_response",
                "run_id": run_id,
                "choice": choice,
            });
            if let Some(request_id) = request_id {
                response["request_id"] = Value::String(request_id);
            }
            response["resolved"] = json!(resolved);
            state.runs.approval_responded(&run_id, &response);
            Json(response).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{ApprovalRegistry, Resolution};
    use hermes_runtime::approval::{ApprovalRequest, ApprovalScope, PromptChoice};

    const REQUEST: ApprovalRequest<'static> = ApprovalRequest {
        tool_name: "terminal",
        description: "Run a flagged command",
        scope: ApprovalScope::Session("recursive delete"),
    };

    #[test]
    fn resolve_all_drains_every_pending_approval_for_the_run() {
        let registry = ApprovalRegistry::default();
        let owner: Arc<str> = Arc::from("scope");
        registry.register("run_1", &owner);
        let first_id = registry.begin_run_request("run_1", &REQUEST, None).unwrap();
        let second_id = registry.begin_run_request("run_1", &REQUEST, None).unwrap();
        assert_ne!(first_id, second_id);

        assert!(matches!(
            registry.resolve("run_1", &owner, Some("missing"), true, PromptChoice::Deny),
            Resolution::NotPending
        ));
        let Resolution::Resolved(resolved) =
            registry.resolve("run_1", &owner, None, true, PromptChoice::Once)
        else {
            panic!("resolve_all did not resolve pending approvals");
        };
        assert_eq!(resolved, 2);
        assert!(matches!(
            registry.resolve("run_1", &owner, None, true, PromptChoice::Deny),
            Resolution::NotPending
        ));

        registry.register("run_2", &owner);
        let wanted_id = registry.begin_run_request("run_2", &REQUEST, None).unwrap();
        let _other_id = registry.begin_run_request("run_2", &REQUEST, None).unwrap();
        // An explicit request_id wins over resolve_all, as upstream's gate does.
        let Resolution::Resolved(resolved) = registry.resolve(
            "run_2",
            &owner,
            Some(&wanted_id),
            true,
            PromptChoice::Always,
        ) else {
            panic!("explicit request_id did not resolve");
        };
        assert_eq!(resolved, 1);
        assert_eq!(registry.pending_for_run("run_2").len(), 1);
        registry.finish("run_2");
        assert!(matches!(
            registry.resolve("run_2", &owner, None, false, PromptChoice::Once),
            Resolution::NotActive
        ));
    }
}
