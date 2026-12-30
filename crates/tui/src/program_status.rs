//! OSC 7501 Program Status Protocol (`lib/programStatus.ts`), the terminal
//! twin of the CLI's `program_status_sequence` notifications.
//!
//! Terminals that track OSC 7501 can show whether the Hermes pane is working,
//! waiting on the user, finished or failed. The encoding is deliberately
//! fail-closed: control characters are stripped, whitespace is collapsed, the
//! message is byte-capped to 2048 bytes on a UTF-8 boundary, and the exit
//! clear only fires after a record was actually written.

use crate::app::{ClarifyUi, PendingPrompt, PromptKind};
use crate::clipboard::{base64_decode, base64_encode};

pub const PROGRAM_STATUS_CLEAR: &str = "\x1b]7501;state=clear\x1b\\";
pub const MSG_LIMIT_BYTES: usize = 2048;
/// Upstream `useProgramStatus` delays writes briefly so a submit's
/// busy→message.start flag drop does not flash `working → idle → working`.
pub const PROGRAM_STATUS_SETTLE_MS: u64 = 150;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramState {
    Blocked,
    Done,
    Error,
    Idle,
    Working,
}

impl ProgramState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Error => "error",
            Self::Idle => "idle",
            Self::Working => "working",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockedKind {
    Auth,
    Permission,
    Question,
}

impl BlockedKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Permission => "permission",
            Self::Question => "question",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramStatusReport {
    pub state: ProgramState,
    pub kind: Option<BlockedKind>,
    pub msg: String,
}

impl ProgramStatusReport {
    pub fn blocked(kind: BlockedKind, msg: impl Into<String>) -> Self {
        Self {
            state: ProgramState::Blocked,
            kind: Some(kind),
            msg: msg.into(),
        }
    }

    pub fn working() -> Self {
        Self {
            state: ProgramState::Working,
            kind: None,
            msg: String::new(),
        }
    }

    pub fn idle() -> Self {
        Self {
            state: ProgramState::Idle,
            kind: None,
            msg: String::new(),
        }
    }

    pub fn encode(&self) -> String {
        encode_program_status(self.state, self.kind, &self.msg)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnOutcome {
    pub state: ProgramState,
    pub msg: Option<String>,
}

/// How a turn ended, matching upstream `completionOutcome`: cancelled or
/// interrupted turns report idle, a reply-less error carries its reason (never
/// the reply text), and a turn that produced a partial answer reports done.
pub fn completion_outcome(
    interrupted: bool,
    status: &str,
    error: Option<&str>,
    text: &str,
    partial: bool,
) -> TurnOutcome {
    if interrupted || status == "interrupted" {
        return TurnOutcome {
            state: ProgramState::Idle,
            msg: None,
        };
    }
    if status == "error" && !partial {
        let reason = error
            .filter(|reason| !reason.trim().is_empty())
            .or_else(|| (!text.trim().is_empty()).then_some(text));
        return error_outcome(reason);
    }
    TurnOutcome {
        state: ProgramState::Done,
        msg: None,
    }
}

pub fn error_outcome(reason: Option<&str>) -> TurnOutcome {
    let msg = reason
        .filter(|reason| !reason.trim().is_empty())
        .map(str::to_owned);
    TurnOutcome {
        state: ProgramState::Error,
        msg,
    }
}

/// Strip every C0, DEL and C1 control scalar (upstream rejects a whole report
/// carrying them; the encoder replaces them with spaces instead), collapse
/// whitespace, then byte-cap at 2048 bytes without splitting a code point.
pub fn sanitize_program_status_message(msg: &str) -> String {
    let cleaned: String = msg
        .chars()
        .map(|ch| {
            if ch.is_control() || ('\u{80}'..='\u{9f}').contains(&ch) {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() <= MSG_LIMIT_BYTES {
        return collapsed;
    }
    let mut end = MSG_LIMIT_BYTES;
    while !collapsed.is_char_boundary(end) {
        end -= 1;
    }
    collapsed[..end].to_owned()
}

/// Encode an OSC 7501 frame exactly like upstream `encodeProgramStatus`.
pub fn encode_program_status(state: ProgramState, kind: Option<BlockedKind>, msg: &str) -> String {
    let mut pairs = vec![format!("state={}", state.as_str()), "app=hermes".to_owned()];
    if state == ProgramState::Blocked
        && let Some(kind) = kind
    {
        pairs.push(format!("kind={}", kind.as_str()));
    }
    let line = sanitize_program_status_message(msg);
    if !line.is_empty() {
        pairs.push(format!("msg={}", base64_encode(line.as_bytes())));
    }
    format!("\x1b]7501;{}\x1b\\", pairs.join(":"))
}

/// Derive the program status from the visible prompt/busy/outcome state.
/// Prompts outrank busy, busy outranks the last turn outcome.
pub fn derive_program_status(
    busy: bool,
    blocking: Option<ProgramStatusReport>,
    outcome: Option<&TurnOutcome>,
) -> ProgramStatusReport {
    if let Some(blocked) = blocking {
        return blocked;
    }
    if busy {
        return ProgramStatusReport::working();
    }
    match outcome {
        Some(outcome) => ProgramStatusReport {
            state: outcome.state,
            kind: None,
            msg: outcome.msg.clone().unwrap_or_default(),
        },
        None => ProgramStatusReport::idle(),
    }
}

/// Map the visible pending prompt to its blocking program status. Approval
/// cards ask permission (with the command), clarify asks the first unanswered
/// question, sudo/secret/vault value prompts and `vault.save_login` ask auth,
/// and MCP host cards ask a question.
pub fn blocking_status_for_prompt(prompt: &PendingPrompt) -> ProgramStatusReport {
    match &prompt.kind {
        PromptKind::Approval(approval) => {
            let command = approval.prompt.command.trim();
            ProgramStatusReport::blocked(
                BlockedKind::Permission,
                if command.is_empty() {
                    String::new()
                } else {
                    approval.prompt.command.clone()
                },
            )
        }
        PromptKind::Clarify(clarify) => clarify_blocking_status(clarify),
        PromptKind::Value(value) => {
            let kind = match value.prompt.method.as_str() {
                "sudo" | "secret" | "vault.unlock_prompt" | "vault.code" | "vault.save_login" => {
                    BlockedKind::Auth
                }
                _ => BlockedKind::Question,
            };
            ProgramStatusReport::blocked(kind, String::new())
        }
        PromptKind::McpInteractive(ui) => ProgramStatusReport::blocked(
            BlockedKind::Question,
            ui.message().unwrap_or_else(|| ui.title()),
        ),
    }
}

fn clarify_blocking_status(clarify: &ClarifyUi) -> ProgramStatusReport {
    let question = clarify
        .prompt
        .questions
        .iter()
        .find(|question| !clarify.answers.contains_key(&question.qid))
        .map(|question| question.question.clone())
        .unwrap_or_default();
    ProgramStatusReport::blocked(BlockedKind::Question, question)
}

/// Decode the base64 `msg=` payload from an encoded OSC 7501 frame (test and
/// parity helper mirroring upstream's test decoder).
pub fn decode_program_status_message(frame: &str) -> Option<String> {
    let marker = ":msg=";
    let start = frame.find(marker)? + marker.len();
    let rest = &frame[start..];
    let end = rest.find('\x1b').unwrap_or(rest.len());
    let decoded = base64_decode(&rest[..end])?;
    String::from_utf8(decoded).ok()
}

/// Debounced, deduplicated OSC 7501 writer state with an injectable clock.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgramStatusTracker {
    settle_ms: u64,
    last_observed: Option<String>,
    pending: Option<(String, u64)>,
    last_written: String,
    reported: bool,
}

impl ProgramStatusTracker {
    pub fn new(settle_ms: u64) -> Self {
        Self {
            settle_ms,
            ..Self::default()
        }
    }

    /// Observe the latest derived frame. Repeated identical frames leave any
    /// pending deadline untouched; a changed frame resets the settle timer.
    pub fn observe(&mut self, seq: String, now_ms: u64) {
        if self.last_observed.as_deref() == Some(seq.as_str()) {
            return;
        }
        self.last_observed = Some(seq.clone());
        if seq == self.last_written {
            self.pending = None;
        } else {
            self.pending = Some((seq, now_ms.saturating_add(self.settle_ms)));
        }
    }

    /// Flush the pending frame once its settle window has elapsed. Returns the
    /// sequence to write, at most once per distinct frame.
    pub fn poll(&mut self, now_ms: u64) -> Option<String> {
        let (_, due) = self.pending.as_ref()?;
        if now_ms < *due {
            return None;
        }
        let (seq, _) = self.pending.take()?;
        if seq == self.last_written {
            return None;
        }
        self.last_written = seq.clone();
        self.reported = true;
        Some(seq)
    }

    /// Clear the terminal's record on exit, only when a record was written
    /// and only once.
    pub fn clear_sequence(&mut self) -> Option<String> {
        if !self.reported {
            return None;
        }
        self.reported = false;
        Some(PROGRAM_STATUS_CLEAR.to_owned())
    }

    pub fn reported(&self) -> bool {
        self.reported
    }

    pub fn last_written(&self) -> &str {
        &self.last_written
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ApprovalPrompt, ClarifyPrompt, ClarifyQuestion, ValuePrompt};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn approval_prompt(command: &str) -> PendingPrompt {
        PendingPrompt {
            id: json!(1),
            session_id: None,
            kind: PromptKind::Approval(crate::app::ApprovalUi {
                prompt: ApprovalPrompt {
                    request_id: json!(1),
                    session_id: None,
                    command: command.to_owned(),
                    description: String::new(),
                    kind: "command".to_owned(),
                    path: None,
                    host: None,
                    risk: None,
                    tool_name: None,
                    choices: vec!["once".to_owned(), "deny".to_owned()],
                    allow_permanent: false,
                    smart_denied: false,
                },
                selected: 0,
                page: 0,
                telling: false,
                instruction: String::new(),
                tell_in_flight: false,
            }),
        }
    }

    fn value_prompt(method: &str) -> PendingPrompt {
        PendingPrompt {
            id: json!(2),
            session_id: None,
            kind: PromptKind::Value(crate::app::ValueUi {
                prompt: ValuePrompt {
                    request_id: json!(2),
                    session_id: None,
                    method: method.to_owned(),
                    label: "password".to_owned(),
                    detail: None,
                    env_var: None,
                    masked: true,
                    save_login: false,
                },
                buffer: String::new(),
                stage: crate::app::ValueStage::Single,
            }),
        }
    }

    #[test]
    fn encoder_matches_upstream_copy_and_strips_controls() {
        let seq = encode_program_status(
            ProgramState::Blocked,
            Some(BlockedKind::Permission),
            "Allow\ncommand?\u{85} x",
        );
        assert!(seq.starts_with("\x1b]7501;state=blocked:app=hermes:kind=permission:msg="));
        assert!(seq.ends_with("\x1b\\"));
        assert_eq!(
            decode_program_status_message(&seq).as_deref(),
            Some("Allow command? x")
        );
        assert_eq!(
            encode_program_status(ProgramState::Working, Some(BlockedKind::Permission), ""),
            "\x1b]7501;state=working:app=hermes\x1b\\"
        );
        // C1 controls are replaced with spaces too.
        assert_eq!(sanitize_program_status_message("a\u{9f}b\u{7f}c"), "a b c");
    }

    #[test]
    fn encoder_caps_messages_on_a_utf8_boundary() {
        let long = format!("{}é", "a".repeat(MSG_LIMIT_BYTES - 1));
        let capped = sanitize_program_status_message(&long);
        assert!(capped.len() <= MSG_LIMIT_BYTES);
        assert!(capped.is_char_boundary(capped.len()));
        let seq = encode_program_status(ProgramState::Error, None, &long);
        let decoded = decode_program_status_message(&seq).expect("decoded");
        assert_eq!(decoded.len(), MSG_LIMIT_BYTES - 1);
    }

    #[test]
    fn derive_prefers_prompt_then_busy_then_outcome() {
        let blocked = blocking_status_for_prompt(&approval_prompt("rm -rf build"));
        assert_eq!(blocked.state, ProgramState::Blocked);
        assert_eq!(blocked.kind, Some(BlockedKind::Permission));
        assert_eq!(blocked.msg, "rm -rf build");
        let report = derive_program_status(true, Some(blocked), None);
        assert_eq!(report.state, ProgramState::Blocked);
        assert_eq!(
            derive_program_status(true, None, None),
            ProgramStatusReport::working()
        );

        let error = TurnOutcome {
            state: ProgramState::Error,
            msg: Some("HTTP 401".to_owned()),
        };
        let report = derive_program_status(false, None, Some(&error));
        assert_eq!(report.state, ProgramState::Error);
        assert_eq!(report.msg, "HTTP 401");
        assert_eq!(
            derive_program_status(false, None, None),
            ProgramStatusReport::idle()
        );
    }

    #[test]
    fn completion_outcome_follows_upstream_rules() {
        assert_eq!(
            completion_outcome(true, "complete", None, "hi", false),
            TurnOutcome {
                state: ProgramState::Idle,
                msg: None
            }
        );
        assert_eq!(
            completion_outcome(false, "interrupted", None, "", false).state,
            ProgramState::Idle
        );
        assert_eq!(
            completion_outcome(false, "error", Some("HTTP 429"), "", false),
            TurnOutcome {
                state: ProgramState::Error,
                msg: Some("HTTP 429".to_owned())
            }
        );
        assert_eq!(
            completion_outcome(false, "error", None, "HTTP 401: bad key", false),
            TurnOutcome {
                state: ProgramState::Error,
                msg: Some("HTTP 401: bad key".to_owned())
            }
        );
        assert_eq!(
            completion_outcome(false, "error", Some("HTTP 429"), "partial", true),
            TurnOutcome {
                state: ProgramState::Done,
                msg: None
            }
        );
        assert_eq!(
            completion_outcome(false, "complete", None, "reply", false).state,
            ProgramState::Done
        );
    }

    #[test]
    fn clarify_and_value_prompts_map_to_blocked_kinds() {
        let clarify = PendingPrompt {
            id: json!(3),
            session_id: None,
            kind: PromptKind::Clarify(ClarifyUi {
                prompt: ClarifyPrompt {
                    request_id: json!(3),
                    session_id: None,
                    questions: vec![
                        ClarifyQuestion {
                            qid: "a".to_owned(),
                            question: "Deploy?".to_owned(),
                            choices: vec![],
                            multi_select: false,
                        },
                        ClarifyQuestion {
                            qid: "b".to_owned(),
                            question: "Which region?".to_owned(),
                            choices: vec![],
                            multi_select: false,
                        },
                    ],
                    prefilled_answers: BTreeMap::new(),
                },
                active: 0,
                selected: 0,
                typing: false,
                custom: String::new(),
                picked: Vec::new(),
                answers: BTreeMap::new(),
                last_lock: None,
                lock_in_flight: false,
            }),
        };
        let mut prompt = clarify;
        if let PromptKind::Clarify(ui) = &mut prompt.kind {
            ui.answers.insert("a".to_owned(), "yes".to_owned());
        }
        let status = blocking_status_for_prompt(&prompt);
        assert_eq!(status.kind, Some(BlockedKind::Question));
        assert_eq!(status.msg, "Which region?");

        for method in [
            "sudo",
            "secret",
            "vault.unlock_prompt",
            "vault.code",
            "vault.save_login",
        ] {
            let status = blocking_status_for_prompt(&value_prompt(method));
            assert_eq!(status.state, ProgramState::Blocked);
            assert_eq!(status.kind, Some(BlockedKind::Auth), "{method}");
        }
    }

    #[test]
    fn tracker_settles_dedupes_and_clears_once() {
        let mut tracker = ProgramStatusTracker::new(PROGRAM_STATUS_SETTLE_MS);
        let working = encode_program_status(ProgramState::Working, None, "");
        tracker.observe(working.clone(), 1_000);
        assert_eq!(tracker.poll(1_149), None);
        assert_eq!(tracker.poll(1_150), Some(working.clone()));
        assert!(tracker.reported());
        assert_eq!(tracker.poll(2_000), None);
        // Re-observing the already written frame is a no-op.
        tracker.observe(working.clone(), 2_000);
        assert_eq!(tracker.poll(2_500), None);

        // A change schedules a new frame; returning to the written frame
        // cancels the pending flash.
        let idle = encode_program_status(ProgramState::Idle, None, "");
        tracker.observe(idle, 3_000);
        assert_eq!(tracker.poll(3_100), None);
        tracker.observe(working, 3_050);
        assert_eq!(tracker.poll(3_500), None);

        assert_eq!(
            tracker.clear_sequence().as_deref(),
            Some(PROGRAM_STATUS_CLEAR)
        );
        assert_eq!(tracker.clear_sequence(), None);
        assert!(!tracker.reported());
    }
}
