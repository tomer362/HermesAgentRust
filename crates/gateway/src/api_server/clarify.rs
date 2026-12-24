//! API-server clarify transport for streamed `/v1/runs` turns.
//!
//! Mirrors the bounded API half of upstream `gateway/platforms/api_server_authority_runs.py`:
//! a streamed turn emits `clarify.request` events on its SSE stream and accepts the answer at
//! `POST /v1/runs/{run_id}/clarify`, resolving the same blocking clarify queue the messaging
//! adapters use. Runs without a pending clarify keep upstream's `409 not_found` refusal.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use hermes_tools::clarify::{ClarifyPrompt, ClarifyQuestion, ClarifyReply};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::GatewayState;
use super::approval::openai_error;
use crate::clarify::{
    CANCELLED, ClarifyAuthority, ClarifyRegistry, SKIPPED, clarify_timeout_for_profile,
};

/// Streamed-turn clarify surface: one `clarify.request` event per question, waiting for the
/// `/v1/runs/{run_id}/clarify` answer or the configured timeout.
pub struct SseClarifyPrompt {
    pub registry: Arc<ClarifyRegistry>,
    pub run_id: String,
    pub timeout: Option<Duration>,
    pub events: mpsc::UnboundedSender<Value>,
}

impl SseClarifyPrompt {
    pub fn new(
        registry: Arc<ClarifyRegistry>,
        run_id: impl Into<String>,
        timeout: Option<Duration>,
        events: mpsc::UnboundedSender<Value>,
    ) -> Self {
        Self {
            registry,
            run_id: run_id.into(),
            timeout,
            events,
        }
    }
}

#[async_trait]
impl ClarifyPrompt for SseClarifyPrompt {
    async fn ask(&self, questions: &[ClarifyQuestion]) -> ClarifyReply {
        let mut answers = HashMap::new();
        for question in questions {
            let clarify_id = format!("clr_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
            let choices = question
                .choices
                .clone()
                .filter(|choices| !choices.is_empty());
            let offered = question
                .choices_offered
                .clone()
                .filter(|choices| !choices.is_empty());
            self.registry.register_with_display(
                &clarify_id,
                &self.run_id,
                &question.question,
                choices.clone(),
                offered,
                question.multi_select,
                Some(ClarifyAuthority {
                    requester_id: "api".to_owned(),
                    requester_name: "API".to_owned(),
                    chat_type: "api".to_owned(),
                    approvers: vec!["*".to_owned()],
                }),
            );
            let payload = json!({
                "event": "clarify.request",
                "type": "clarify.request",
                "run_id": self.run_id,
                "request_id": clarify_id,
                "prompt_id": clarify_id,
                "question": question.question,
                "choices": choices,
                "multi_select": question.multi_select,
                "timeout_s": self.timeout.map(|timeout| timeout.as_secs()),
            });
            if self.events.send(payload).is_err() {
                self.registry.clear_session(&self.run_id);
                return ClarifyReply {
                    answers,
                    outcome: "cancelled".to_owned(),
                    notice: None,
                };
            }
            let response = self
                .registry
                .wait_for_response(&clarify_id, self.timeout, None)
                .await;
            match response {
                Some(value) if value == CANCELLED => {
                    return ClarifyReply {
                        answers,
                        outcome: "cancelled".to_owned(),
                        notice: None,
                    };
                }
                Some(value) if value == SKIPPED => {
                    answers.insert(question.qid.clone(), None);
                }
                Some(value) => {
                    answers.insert(question.qid.clone(), Some(value));
                }
                None => {
                    let minutes = self
                        .timeout
                        .map(|timeout| timeout.as_secs() / 60)
                        .unwrap_or(0);
                    return ClarifyReply {
                        answers,
                        outcome: "timed_out".to_owned(),
                        notice: Some(format!("[user did not respond within {minutes}m]")),
                    };
                }
            }
        }
        ClarifyReply {
            answers,
            outcome: "submitted".to_owned(),
            notice: None,
        }
    }
}

fn parse_body(body: &Bytes) -> Result<serde_json::Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(openai_error(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
            None,
        )),
        Err(_) => Err(openai_error(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
            None,
        )),
    }
}

/// `POST /v1/runs/{run_id}/clarify`: answer a pending streamed-turn clarify.
pub(super) async fn answer(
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
    state.runs.hydrate(&run_id, &owner).await;
    let known = state.runs.owns(&run_id, &owner) || state.approvals.owns(&run_id, &owner);
    if !known {
        return openai_error(
            StatusCode::NOT_FOUND,
            &format!("Run not found: {run_id}"),
            Some("run_not_found"),
        );
    }
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let pending = state.clarify.pending_for_session(&run_id);
    if pending.is_empty() {
        return openai_error(StatusCode::CONFLICT, "not_found", Some("not_found"));
    }
    let request_id = match body.get("request_id") {
        Some(Value::String(text)) if !text.trim().is_empty() => text.trim().to_owned(),
        None | Some(Value::Null) => {
            // Single-pending convenience: resolve the oldest when no id is supplied.
            pending
                .first()
                .map(|entry| entry.clarify_id.clone())
                .unwrap_or_default()
        }
        _ => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "clarify request_id is invalid.",
                Some("invalid_params"),
            );
        }
    };
    let answer = match body.get("answer") {
        Some(Value::String(text)) => text.clone(),
        _ => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "clarify answer must be a string.",
                Some("invalid_params"),
            );
        }
    };
    if let Some(generation) = body.get("execution_generation")
        && !generation.is_null()
        && (generation.as_i64().is_none() || generation.is_boolean())
    {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "execution_generation must be an integer.",
            Some("invalid_params"),
        );
    }
    if let Some(generation) = body
        .get("execution_generation")
        .filter(|value| !value.is_null())
        .and_then(Value::as_i64)
        && let Some(expected) = state.runs.execution_generation(&run_id, &owner)
        && generation != expected
    {
        return openai_error(
            StatusCode::CONFLICT,
            "stale_generation",
            Some("stale_generation"),
        );
    }
    if !pending.iter().any(|entry| entry.clarify_id == request_id) {
        return openai_error(
            StatusCode::CONFLICT,
            "approval_not_pending",
            Some("approval_not_pending"),
        );
    }
    let response = if answer.trim().is_empty() {
        SKIPPED
    } else {
        answer.as_str()
    };
    let resolved = state.clarify.resolve_gateway_clarify(&request_id, response);
    Json(json!({
        "status": if resolved { "resolved" } else { "already_resolved" },
        "prompt_id": request_id,
    }))
    .into_response()
}

/// The clarify timeout for API streamed turns.
pub(super) fn timeout_for(profile_root: &std::path::Path) -> Option<Duration> {
    clarify_timeout_for_profile(profile_root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[tokio::test]
    async fn sse_prompt_emits_event_and_resolves_from_registry() {
        let registry = Arc::new(ClarifyRegistry::new());
        let (events, mut receiver) = mpsc::unbounded_channel();
        let prompt = SseClarifyPrompt::new(
            Arc::clone(&registry),
            "run_1",
            Some(Duration::from_secs(90)),
            events,
        );
        let questions = hermes_tools::clarify::normalize_questions(Some(&json!([
            {"question": "Pick", "choices": ["first", "second"]}
        ])))
        .unwrap();
        let task = tokio::spawn(async move { prompt.ask(&questions).await });
        let event = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event["event"], "clarify.request");
        assert_eq!(event["question"], "Pick");
        assert_eq!(event["choices"][0], "first (Recommended)");
        let id = event["request_id"].as_str().unwrap().to_owned();
        assert!(registry.resolve_gateway_clarify(&id, "first (Recommended)"));
        let reply = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.outcome, "submitted");
        assert_eq!(
            reply.answers.get("q0").cloned().flatten().as_deref(),
            Some("first (Recommended)")
        );
    }

    #[test]
    fn timeout_for_reads_profile_config_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(timeout_for(dir.path()), Some(Duration::from_secs(90)));
        std::fs::write(
            Path::new(dir.path()).join("config.yaml"),
            "agent:\n  clarify_timeout: 0\n",
        )
        .unwrap();
        assert_eq!(timeout_for(dir.path()), None);
    }
}
