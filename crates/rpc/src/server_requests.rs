//! Server→client JSON-RPC requests: the backend asks the renderer a question and
//! waits for the response frame carrying the same `id` (upstream
//! `tui_gateway/server_requests.py`).
//!
//! Requests are pinned to the connection that started the turn so a response
//! from another peer cannot settle them. Timeouts, interrupts, session close
//! and peer disconnect all withdraw the open request fail-closed and emit one
//! `request.cancel` event through the session event stream (and therefore the
//! replay ring). Unanswered requests are replayed as `open_requests` on
//! `session.resume` and `session.events.since`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

/// Server→client request methods this backend can emit. Advertised by
/// `client.capabilities` as the supported subset (upstream advertises the full
/// contract catalog including desktop window/preview/tour/theme bridges).
pub const SUPPORTED_SERVER_REQUESTS: &[&str] = &[
    "approval",
    "clarify",
    "secret",
    "sudo",
    "vault.code",
    "vault.save_login",
    "vault.unlock_prompt",
];

/// Upstream's client refusal when no window shows the session (kept for wire
/// parity; this single-view TUI never sends it).
pub const NOT_SHOWN_CODE: i32 = 4404;

/// Bounded number of open requests across the process.
pub const MAX_OPEN_REQUESTS: usize = 64;

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// How one server request settled for the awaiting backend hook.
#[derive(Clone, Debug)]
pub enum PromptResolution {
    /// A validated response result object.
    Answered(Value),
    /// The client answered with a JSON-RPC error frame (including `-32601` for
    /// an unsupported method): fail closed without a `request.cancel`.
    Declined,
    /// The request was withdrawn (timeout, interrupt, close, disconnect, or the
    /// awaiting future was dropped). The lock map carries any batch clarify
    /// answers locked before withdrawal.
    Cancelled {
        reason: String,
        locked: BTreeMap<String, Option<String>>,
    },
    /// No answerable client connection was attached, or the frame could not be
    /// queued.
    Unavailable,
}

/// One `request.cancel` event to emit on the session event stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CancelNotice {
    pub session_id: String,
    pub id: String,
    pub method: String,
    pub reason: String,
}

struct OpenRequest {
    id: String,
    session_id: String,
    method: String,
    params: Value,
    created_at: f64,
    peer_id: u64,
    qids: Option<Vec<String>>,
    locked: BTreeMap<String, Option<String>>,
    responder: Option<oneshot::Sender<PromptResolution>>,
}

impl OpenRequest {
    fn snapshot(&self) -> Value {
        let mut params = self.params.clone();
        if let Some(object) = params.as_object_mut()
            && self.qids.is_some()
            && !self.locked.is_empty()
        {
            let answers: Map<String, Value> = self
                .locked
                .iter()
                .map(|(qid, answer)| {
                    (
                        qid.clone(),
                        answer
                            .as_ref()
                            .map_or(Value::Null, |value| Value::String(value.clone())),
                    )
                })
                .collect();
            object.insert("answers".to_owned(), Value::Object(answers));
        }
        json!({
            "id": self.id,
            "method": self.method,
            "params": params,
        })
    }

    fn settle(&mut self, resolution: PromptResolution) {
        if let Some(responder) = self.responder.take() {
            let _ = responder.send(resolution);
        }
    }
}

#[derive(Default)]
struct RegistryState {
    open: HashMap<String, OpenRequest>,
    answerable: HashSet<u64>,
}

/// Open server→client requests and client capability advertisements shared by
/// every connection to one [`crate::RpcServer`].
#[derive(Default)]
pub struct ServerRequestRegistry {
    state: Mutex<RegistryState>,
}

/// Outcome of `clarify.lock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockOutcome {
    /// The wait already ended (timeout / cancel / answered): not an error.
    Expired,
    /// The lock was recorded; `remaining` lists question ids still unlocked.
    Remaining(Vec<String>),
}

impl ServerRequestRegistry {
    fn lock(&self) -> MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn advertise(&self, peer_id: u64, answerable: bool) {
        let mut state = self.lock();
        if answerable {
            state.answerable.insert(peer_id);
        } else {
            state.answerable.remove(&peer_id);
        }
    }

    pub fn is_answerable(&self, peer_id: u64) -> bool {
        self.lock().answerable.contains(&peer_id)
    }

    pub fn open_count(&self) -> usize {
        self.lock().open.len()
    }

    /// Unanswered requests for `session_id`, oldest first, as reconnect replay
    /// snapshots (`{id, method, params}`, with locked clarify answers merged).
    pub fn open_requests(&self, session_id: &str) -> Vec<Value> {
        let state = self.lock();
        let mut requests: Vec<&OpenRequest> = state
            .open
            .values()
            .filter(|request| request.session_id == session_id)
            .collect();
        requests.sort_by(|left, right| {
            left.created_at
                .total_cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        requests.into_iter().map(OpenRequest::snapshot).collect()
    }

    /// Oldest open approval request's params for `pending_approval`.
    pub fn pending_approval(&self, session_id: &str) -> Option<Value> {
        let state = self.lock();
        state
            .open
            .values()
            .filter(|request| request.session_id == session_id && request.method == "approval")
            .min_by(|left, right| left.created_at.total_cmp(&right.created_at))
            .map(|request| request.params.clone())
    }

    /// Method of the oldest open request for `session_id`, if any.
    pub fn pending_kind(&self, session_id: &str) -> Option<String> {
        let state = self.lock();
        state
            .open
            .values()
            .filter(|request| request.session_id == session_id)
            .min_by(|left, right| left.created_at.total_cmp(&right.created_at))
            .map(|request| request.method.clone())
    }

    /// All open requests of one method for a session (for `approval.pending`).
    pub fn open_params(&self, session_id: &str, method: &str) -> Vec<Value> {
        let state = self.lock();
        let mut requests: Vec<&OpenRequest> = state
            .open
            .values()
            .filter(|request| request.session_id == session_id && request.method == method)
            .collect();
        requests.sort_by(|left, right| left.created_at.total_cmp(&right.created_at));
        requests
            .into_iter()
            .map(|request| request.params.clone())
            .collect()
    }

    /// Register one open request. Returns `(id, wire_params, receiver)`; the
    /// caller writes the request frame to the pinned peer.
    pub fn register(
        &self,
        session_id: &str,
        method: &str,
        params: Value,
        peer_id: u64,
        qids: Option<Vec<String>>,
    ) -> Option<(String, Value, oneshot::Receiver<PromptResolution>)> {
        let mut params = match params {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            _ => return None,
        };
        params.insert("session_id".to_owned(), json!(session_id));
        let params = Value::Object(params);
        let qids = qids.or_else(|| {
            if method == "clarify" {
                params
                    .get("questions")
                    .and_then(Value::as_array)
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|row| row.get("qid").and_then(Value::as_str))
                            .map(str::to_owned)
                            .collect()
                    })
            } else {
                None
            }
        });
        if let Some(qids) = &qids
            && qids.is_empty()
        {
            return None;
        }
        let (sender, receiver) = oneshot::channel();
        let mut state = self.lock();
        if state.open.len() >= MAX_OPEN_REQUESTS {
            return None;
        }
        let id = loop {
            let candidate = format!("srq-{}", &Uuid::new_v4().simple().to_string()[..12]);
            if !state.open.contains_key(&candidate) {
                break candidate;
            }
        };
        let mut params = params;
        // The approval request_id is the frame id so approval.respond/received
        // can correlate without a separate bookkeeping layer.
        if method == "approval"
            && let Some(object) = params.as_object_mut()
        {
            object.insert("request_id".to_owned(), json!(id));
        }
        state.open.insert(
            id.clone(),
            OpenRequest {
                id: id.clone(),
                session_id: session_id.to_owned(),
                method: method.to_owned(),
                params: params.clone(),
                created_at: now_secs(),
                peer_id,
                qids,
                locked: BTreeMap::new(),
                responder: Some(sender),
            },
        );
        Some((id, params, receiver))
    }

    /// Route one client response frame to its open request. Returns true only
    /// when a live request was settled. Invalid results leave the request open
    /// so the client can retry with a well-formed answer.
    pub fn resolve_response(&self, peer_id: Option<u64>, frame: &Value) -> bool {
        let Some(id) = frame.get("id").and_then(Value::as_str) else {
            return false;
        };
        let mut state = self.lock();
        let Some(request) = state.open.get(id) else {
            return false;
        };
        if let Some(peer_id) = peer_id
            && request.peer_id != peer_id
        {
            return false;
        }
        if frame.get("error").is_some() {
            let Some(mut request) = state.open.remove(id) else {
                return false;
            };
            request.settle(PromptResolution::Declined);
            return true;
        }
        let Some(raw) = frame.get("result") else {
            return false;
        };
        let Some(normalized) = normalize_response(request, raw) else {
            return false;
        };
        let Some(mut request) = state.open.remove(id) else {
            return false;
        };
        request.settle(PromptResolution::Answered(normalized));
        true
    }

    /// Resolve one pending clarify request with the canonical `clarify.respond` answer
    /// (an empty answer marks the question skipped). Returns false when the request is not open
    /// for this session.
    pub fn resolve_clarify(&self, session_id: &str, prompt_id: &str, answer: &str) -> bool {
        let mut state = self.lock();
        let qids = {
            let Some(request) = state.open.get(prompt_id) else {
                return false;
            };
            if request.method != "clarify" || request.session_id != session_id {
                return false;
            }
            request.qids.clone().unwrap_or_default()
        };
        let value = if answer.trim().is_empty() {
            Value::Null
        } else {
            Value::String(answer.to_owned())
        };
        let mut answers = Map::new();
        for qid in qids {
            answers.insert(qid, value.clone());
        }
        let normalized = json!({
            "answers": Value::Object(answers),
            "outcome": "submitted",
        });
        let Some(mut request) = state.open.remove(prompt_id) else {
            return false;
        };
        request.settle(PromptResolution::Answered(normalized));
        true
    }

    /// Settle one open request by id without a connection identity (the
    /// `request.answer` proxy).
    pub fn answer_by_id(&self, id: &str, result: Value) -> bool {
        let frame = json!({"jsonrpc": "2.0", "id": id, "result": result});
        let mut state = self.lock();
        let Some(request) = state.open.get(id) else {
            return false;
        };
        let Some(normalized) = normalize_response(request, &frame["result"]) else {
            return false;
        };
        let Some(mut request) = state.open.remove(id) else {
            return false;
        };
        request.settle(PromptResolution::Answered(normalized));
        true
    }

    /// Lock one batch clarify answer (updatable until all qids are locked).
    pub fn lock_answer(
        &self,
        request_id: &str,
        question_id: &str,
        answer: Option<String>,
    ) -> Result<LockOutcome, String> {
        let mut state = self.lock();
        let Some(request) = state.open.get_mut(request_id) else {
            return Ok(LockOutcome::Expired);
        };
        if request.method != "clarify" || request.qids.is_none() {
            return Ok(LockOutcome::Expired);
        }
        let qids = request.qids.clone().unwrap_or_default();
        if !qids.iter().any(|qid| qid == question_id) {
            return Err(format!("unknown question_id {question_id:?}"));
        }
        request.locked.insert(question_id.to_owned(), answer);
        let remaining: Vec<String> = qids
            .iter()
            .filter(|qid| !request.locked.contains_key(*qid))
            .cloned()
            .collect();
        if remaining.is_empty() {
            let mut answers = Map::new();
            for (qid, answer) in &request.locked {
                answers.insert(
                    qid.clone(),
                    answer
                        .as_ref()
                        .map_or(Value::Null, |value| Value::String(value.clone())),
                );
            }
            let normalized = json!({
                "answers": Value::Object(answers),
                "outcome": "submitted",
            });
            let Some(mut request) = state.open.remove(request_id) else {
                return Ok(LockOutcome::Expired);
            };
            request.settle(PromptResolution::Answered(normalized));
        }
        Ok(LockOutcome::Remaining(remaining))
    }

    pub fn cancel_session(&self, session_id: &str, reason: &str) -> Vec<CancelNotice> {
        let mut notices = Vec::new();
        let mut state = self.lock();
        let ids: Vec<String> = state
            .open
            .values()
            .filter(|request| request.session_id == session_id)
            .map(|request| request.id.clone())
            .collect();
        for id in ids {
            if let Some(mut request) = state.open.remove(&id) {
                notices.push(CancelNotice {
                    session_id: request.session_id.clone(),
                    id: request.id.clone(),
                    method: request.method.clone(),
                    reason: reason.to_owned(),
                });
                let locked = request.locked.clone();
                request.settle(PromptResolution::Cancelled {
                    reason: reason.to_owned(),
                    locked,
                });
            }
        }
        notices
    }

    pub fn cancel_request(&self, id: &str, reason: &str) -> Option<CancelNotice> {
        let mut state = self.lock();
        let mut request = state.open.remove(id)?;
        let notice = CancelNotice {
            session_id: request.session_id.clone(),
            id: request.id.clone(),
            method: request.method.clone(),
            reason: reason.to_owned(),
        };
        let locked = request.locked.clone();
        request.settle(PromptResolution::Cancelled {
            reason: reason.to_owned(),
            locked,
        });
        Some(notice)
    }

    pub fn cancel_peer(&self, peer_id: u64, reason: &str) -> Vec<CancelNotice> {
        let mut notices = Vec::new();
        let mut state = self.lock();
        state.answerable.remove(&peer_id);
        let ids: Vec<String> = state
            .open
            .values()
            .filter(|request| request.peer_id == peer_id)
            .map(|request| request.id.clone())
            .collect();
        for id in ids {
            if let Some(mut request) = state.open.remove(&id) {
                notices.push(CancelNotice {
                    session_id: request.session_id.clone(),
                    id: request.id.clone(),
                    method: request.method.clone(),
                    reason: reason.to_owned(),
                });
                let locked = request.locked.clone();
                request.settle(PromptResolution::Cancelled {
                    reason: reason.to_owned(),
                    locked,
                });
            }
        }
        notices
    }

    /// Settle a request by its approval payload `request_id` (equal to the frame
    /// id) from `approval.respond`. Returns whether one was found.
    pub fn resolve_approval(
        &self,
        session_id: &str,
        request_id: Option<&str>,
        result: Value,
    ) -> usize {
        let mut state = self.lock();
        let mut targets: Vec<String> = state
            .open
            .values()
            .filter(|request| {
                request.session_id == session_id
                    && request.method == "approval"
                    && request_id.is_none_or(|wanted| request.id == wanted)
            })
            .map(|request| request.id.clone())
            .collect();
        if targets.is_empty() && request_id.is_none() {
            return 0;
        }
        targets.truncate(1);
        let mut resolved = 0;
        for id in targets {
            let Some(request) = state.open.get(&id) else {
                continue;
            };
            let Some(normalized) = normalize_response(request, &result) else {
                continue;
            };
            if let Some(mut request) = state.open.remove(&id) {
                request.settle(PromptResolution::Answered(normalized));
                resolved += 1;
            }
        }
        resolved
    }
}

/// Whether `frame` is a client response (no `method`, carries `id` and
/// `result`/`error`).
pub fn is_response_frame(frame: &Value) -> bool {
    frame.as_object().is_some_and(|object| {
        !object.contains_key("method")
            && object.contains_key("id")
            && (object.contains_key("result") || object.contains_key("error"))
    })
}

fn approval_choices(params: &Value) -> Vec<String> {
    params
        .get("choices")
        .and_then(Value::as_array)
        .map(|choices| {
            choices
                .iter()
                .filter_map(Value::as_str)
                .map(|choice| choice.trim().to_ascii_lowercase())
                .filter(|choice| !choice.is_empty())
                .collect()
        })
        .filter(|choices: &Vec<String>| !choices.is_empty())
        .unwrap_or_else(|| {
            vec![
                "once".to_owned(),
                "session".to_owned(),
                "always".to_owned(),
                "deny".to_owned(),
            ]
        })
}

fn normalize_answer_map(raw: &Value) -> Option<BTreeMap<String, Option<String>>> {
    if raw.is_null() {
        return Some(BTreeMap::new());
    }
    let object = raw.as_object()?;
    let mut answers = BTreeMap::new();
    for (qid, value) in object {
        let answer = match value {
            Value::Null => None,
            Value::String(text) => Some(text.clone()),
            _ => return None,
        };
        answers.insert(qid.clone(), answer);
    }
    Some(answers)
}

/// Validate and normalize one response result for its request method. Returns
/// `None` for a malformed result (the frame is dropped and the request stays
/// open).
fn normalize_response(request: &OpenRequest, result: &Value) -> Option<Value> {
    let object = result.as_object()?;
    match request.method.as_str() {
        "approval" => {
            let raw = object.get("choice")?.as_str()?.trim().to_ascii_lowercase();
            let choices = approval_choices(&request.params);
            if !choices.iter().any(|choice| choice == &raw) {
                return None;
            }
            let mut normalized = Map::new();
            normalized.insert("choice".to_owned(), json!(raw));
            if let Some(all) = object.get("all") {
                if !all.is_boolean() && !all.is_null() {
                    return None;
                }
                if let Some(all) = all.as_bool() {
                    normalized.insert("all".to_owned(), json!(all));
                }
            }
            if let Some(reason) = object.get("reason") {
                if !reason.is_string() && !reason.is_null() {
                    return None;
                }
                if let Some(reason) = reason.as_str() {
                    normalized.insert("reason".to_owned(), json!(reason));
                }
            }
            Some(Value::Object(normalized))
        }
        "clarify" => {
            let mut merged = request.locked.clone();
            let has_answers;
            let mut outcome = None;
            if let Some(raw_answers) = object.get("answers") {
                if raw_answers.is_null() {
                    has_answers = false;
                } else {
                    let answers = normalize_answer_map(raw_answers)?;
                    has_answers = !answers.is_empty();
                    for (qid, answer) in answers {
                        merged.insert(qid, answer);
                    }
                }
            } else {
                // A response without `answers` is cancel-all (upstream).
                has_answers = false;
            }
            if let Some(raw_outcome) = object.get("outcome") {
                let text = raw_outcome.as_str()?.trim().to_ascii_lowercase();
                if !matches!(text.as_str(), "submitted" | "timed_out" | "cancelled") {
                    return None;
                }
                outcome = Some(text);
            }
            let outcome = outcome.unwrap_or_else(|| {
                if has_answers {
                    "submitted".to_owned()
                } else {
                    "cancelled".to_owned()
                }
            });
            let mut answers = Map::new();
            for (qid, answer) in merged {
                answers.insert(qid, answer.map_or(Value::Null, Value::String));
            }
            Some(json!({
                "answers": Value::Object(answers),
                "outcome": outcome,
            }))
        }
        method if SUPPORTED_SERVER_REQUESTS.contains(&method) => {
            let value = object.get("value")?.as_str()?;
            Some(json!({"value": value}))
        }
        _ => None,
    }
}

/// Convert a `clarify.lock` answer JSON value to the stored string answer
/// (upstream JSON-encodes non-strings; null means skipped).
pub fn lock_answer_value(value: Option<&Value>) -> Option<String> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(other) => Some(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_frames_require_id_and_result_or_error_without_method() {
        assert!(is_response_frame(
            &json!({"jsonrpc": "2.0", "id": "srq-1", "result": {}})
        ));
        assert!(is_response_frame(
            &json!({"jsonrpc": "2.0", "id": "srq-1", "error": {"code": -1}})
        ));
        assert!(!is_response_frame(&json!({"id": 1, "method": "ping"})));
        assert!(!is_response_frame(&json!({"id": 1})));
    }

    #[test]
    fn open_requests_snapshot_orders_oldest_first_and_keeps_locked_answers() {
        let registry = ServerRequestRegistry::default();
        let qids = vec!["q0".to_owned(), "q1".to_owned()];
        let (id, _params, _rx) = registry
            .register(
                "s1",
                "clarify",
                json!({"questions": [
                    {"qid": "q0", "question": "A"},
                    {"qid": "q1", "question": "B"}
                ]}),
                7,
                Some(qids),
            )
            .unwrap();
        assert!(matches!(
            registry.lock_answer(&id, "q0", Some("x".to_owned())),
            Ok(LockOutcome::Remaining(remaining)) if remaining == vec!["q1".to_owned()]
        ));
        let open = registry.open_requests("s1");
        assert_eq!(open.len(), 1);
        assert_eq!(open[0]["params"]["answers"]["q0"], "x");
        assert!(registry.open_requests("other").is_empty());
    }

    #[test]
    fn invalid_approval_choice_leaves_request_open() {
        let registry = ServerRequestRegistry::default();
        let (id, _params, mut rx) = registry
            .register(
                "s1",
                "approval",
                json!({"choices": ["once", "deny"]}),
                3,
                None,
            )
            .unwrap();
        assert!(!registry.resolve_response(
            Some(3),
            &json!({"jsonrpc": "2.0", "id": id, "result": {"choice": "always"}})
        ));
        assert_eq!(registry.open_count(), 1);
        assert!(registry.resolve_response(
            Some(3),
            &json!({"jsonrpc": "2.0", "id": id, "result": {"choice": "deny"}})
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(PromptResolution::Answered(value)) if value["choice"] == "deny"
        ));
    }

    #[test]
    fn cancel_wins_once_and_reports_reason() {
        let registry = ServerRequestRegistry::default();
        let (id, _params, mut rx) = registry.register("s1", "sudo", json!({}), 4, None).unwrap();
        let notices = registry.cancel_session("s1", "interrupted");
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].id, id);
        assert_eq!(notices[0].reason, "interrupted");
        assert!(matches!(
            rx.try_recv(),
            Ok(PromptResolution::Cancelled { reason, .. }) if reason == "interrupted"
        ));
        assert!(!registry.resolve_response(
            Some(4),
            &json!({"jsonrpc": "2.0", "id": id, "result": {"value": "late"}})
        ));
    }
}
