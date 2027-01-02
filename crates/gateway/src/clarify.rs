//! Gateway-side clarify queue and messaging prompt bridge.
//!
//! Mirrors upstream `approval/clarify_gateway.py` and the messaging half of
//! `gateway/run_turn_runner.py`: a clarify question is registered before the prompt is sent,
//! an adapter button callback or the router's text intercept resolves it, and the waiting turn
//! unblocks on submission, timeout, cancellation or shutdown. Authority (who may answer a prompt
//! raised by another chat member) follows `gateway/approval_actor.py` for the subset this port
//! models (`requester`, `approvers`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use hermes_tools::clarify::{ClarifyPrompt, ClarifyQuestion, ClarifyReply};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::platform::{Platform, SendErrorKind, SessionSource};
use crate::prompt_hooks::{PromptHookObserver, PromptOpened, PromptSettled};

/// Decorative suffix on the first choice, stripped before matching/answering.
pub const RECOMMENDED_LABEL: &str = "(Recommended)";
/// Typed word that skips one question (upstream `SKIP_WORD`).
pub const SKIP_WORD: &str = "skip";
/// Response sentinel for a skipped question (upstream `SKIPPED`).
pub const SKIPPED: &str = "\0skipped";
/// Response sentinel for a cancelled/withdrawn prompt (upstream `CANCELLED`).
pub const CANCELLED: &str = "\0cancelled";

/// Upstream `UNDELIVERED` notice.
pub const UNDELIVERED: &str = "[clarify prompt could not be delivered]";
/// Upstream `UNDELIVERED_DECLINED` notice.
pub const UNDELIVERED_DECLINED: &str =
    "[clarify prompt could not be delivered: destination refused]";

/// Result of feeding typed text to a pending clarify (upstream `TEXT_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextOutcome {
    Resolved,
    RejectedProse,
    RejectedSelection,
    NoPending,
}

impl TextOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::RejectedProse => "rejected_prose",
            Self::RejectedSelection => "rejected_selection",
            Self::NoPending => "no_pending",
        }
    }
}

/// Why a typed reply was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextRejection {
    InvalidSelection,
    Prose,
}

/// Who may answer a prompt raised in a chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClarifyAuthority {
    pub requester_id: String,
    pub requester_name: String,
    pub chat_type: String,
    /// `["*"]` (the upstream default) lets any admitted chat member answer; an explicit list
    /// narrows it to the requester, listed ids and admins.
    pub approvers: Vec<String>,
}

impl Default for ClarifyAuthority {
    fn default() -> Self {
        Self {
            requester_id: String::new(),
            requester_name: String::new(),
            chat_type: String::new(),
            approvers: vec!["*".to_owned()],
        }
    }
}

impl ClarifyAuthority {
    /// Authority for the turn's requester with the default open approver list.
    pub fn requester(source: &SessionSource) -> Self {
        Self {
            requester_id: source.user_id.clone().unwrap_or_default(),
            requester_name: source.user_name.clone().unwrap_or_default(),
            chat_type: source.chat_type.as_str().to_owned(),
            approvers: vec!["*".to_owned()],
        }
    }

    /// Whether `actor_id` may answer this prompt; `Err` names who may answer instead.
    pub fn check(
        &self,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
    ) -> Result<(), ClarifyRefusal> {
        let actor = actor_id.trim();
        let wildcard = self.approvers.iter().any(|approver| approver == "*");
        let listed = |id: &str| {
            self.approvers
                .iter()
                .any(|approver| approver != "*" && approver == id)
        };
        let admin = |id: &str| admin_ids.iter().any(|admin| admin == id);
        let requester = self.requester_id.trim();
        if wildcard {
            if admitted {
                return Ok(());
            }
            if !actor.is_empty() && (actor == requester || listed(actor) || admin(actor)) {
                return Ok(());
            }
        } else if !actor.is_empty() && (actor == requester || listed(actor) || admin(actor)) {
            return Ok(());
        }
        let name = if !self.requester_name.trim().is_empty() {
            self.requester_name.trim().to_owned()
        } else if !requester.is_empty() {
            requester.to_owned()
        } else {
            return Err(ClarifyRefusal {
                requester: None,
                admins_only: true,
            });
        };
        Err(ClarifyRefusal {
            requester: Some(name),
            admins_only: false,
        })
    }

    pub fn may_answer(&self, actor_id: &str, admin_ids: &[String], admitted: bool) -> bool {
        self.check(actor_id, admin_ids, admitted).is_ok()
    }
}

/// Refusal returned when an actor may not answer a pending prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClarifyRefusal {
    requester: Option<String>,
    admins_only: bool,
}

impl ClarifyRefusal {
    pub fn requester(&self) -> Option<&str> {
        self.requester.as_deref()
    }

    pub fn text(&self) -> String {
        match &self.requester {
            Some(name) => format!("Only {name} can answer this question."),
            None => "Only an admin or listed approver can answer this question.".to_owned(),
        }
    }
}

/// Read-only snapshot of a pending clarify entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingClarify {
    pub clarify_id: String,
    pub session_key: String,
    pub question: String,
    pub choices: Option<Vec<String>>,
    pub choices_offered: Option<Vec<String>>,
    pub multi_select: bool,
    pub awaiting_text: bool,
    pub authority: ClarifyAuthority,
    pub sequence: u64,
}

impl PendingClarify {
    /// Check whether `actor_id` may answer this prompt.
    pub fn check_actor(
        &self,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
    ) -> Result<(), ClarifyRefusal> {
        self.authority.check(actor_id, admin_ids, admitted)
    }

    pub fn refusal(
        &self,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
    ) -> Option<ClarifyRefusal> {
        self.authority.check(actor_id, admin_ids, admitted).err()
    }
}

struct EntryState {
    response: Option<String>,
    resolved: bool,
    awaiting_text: bool,
}

struct Entry {
    clarify_id: String,
    session_key: String,
    question: String,
    choices: Option<Vec<String>>,
    choices_offered: Option<Vec<String>>,
    multi_select: bool,
    authority: ClarifyAuthority,
    sequence: u64,
    state: Mutex<EntryState>,
    notify: Notify,
}

impl Entry {
    fn lock(&self) -> MutexGuard<'_, EntryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn resolve_with(&self, response: Option<String>) -> bool {
        let mut state = self.lock();
        if state.resolved {
            return false;
        }
        state.response = response;
        state.resolved = true;
        true
    }

    fn params(&self) -> Value {
        json!({
            "event": "clarify.request",
            "type": "clarify.request",
            "request_id": self.clarify_id,
            "prompt_id": self.clarify_id,
            "session_key": self.session_key,
            "question": self.question,
            "choices": self.choices,
            "multi_select": self.multi_select,
        })
    }

    fn snapshot(&self) -> PendingClarify {
        let state = self.lock();
        PendingClarify {
            clarify_id: self.clarify_id.clone(),
            session_key: self.session_key.clone(),
            question: self.question.clone(),
            choices: self.choices.clone(),
            choices_offered: self.choices_offered.clone(),
            multi_select: self.multi_select,
            awaiting_text: state.awaiting_text,
            authority: self.authority.clone(),
            sequence: self.sequence,
        }
    }

    fn is_resolved(&self) -> bool {
        self.lock().resolved
    }

    fn response(&self) -> Option<String> {
        let state = self.lock();
        state
            .resolved
            .then(|| state.response.clone().unwrap_or_default())
    }
}

#[derive(Default)]
struct RegistryState {
    entries: HashMap<String, Arc<Entry>>,
    session_index: HashMap<String, Vec<String>>,
    next_sequence: u64,
}

impl RegistryState {
    fn remove_locked(&mut self, clarify_id: &str) -> Option<Arc<Entry>> {
        let entry = self.entries.remove(clarify_id)?;
        if let Some(ids) = self.session_index.get_mut(&entry.session_key) {
            ids.retain(|id| id != clarify_id);
            if ids.is_empty() {
                self.session_index.remove(&entry.session_key);
            }
        }
        Some(entry)
    }
}

/// Pending clarify queue shared by the gateway router, chat adapters and the API server.
#[derive(Default)]
pub struct ClarifyRegistry {
    state: Mutex<RegistryState>,
    observer: Option<Arc<dyn PromptHookObserver>>,
}

impl ClarifyRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach the prompt observer that fires `on_human_input_*` and `on_session_prompt*`.
    #[must_use]
    pub fn with_prompt_observer(mut self, observer: Arc<dyn PromptHookObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    fn notify_opened(&self, entry: &Entry) {
        let Some(observer) = self.observer.as_ref() else {
            return;
        };
        observer.opened(PromptOpened {
            kind: "clarify",
            prompt_id: entry.clarify_id.clone(),
            session_id: String::new(),
            session_key: entry.session_key.clone(),
            platform: "gateway".to_owned(),
            prompt: entry.question.clone(),
            params: entry.params(),
        });
    }

    fn notify_settled(&self, entry: &Entry, outcome: &'static str) {
        let Some(observer) = self.observer.as_ref() else {
            return;
        };
        observer.settled(PromptSettled {
            kind: "clarify",
            prompt_id: entry.clarify_id.clone(),
            session_id: String::new(),
            session_key: entry.session_key.clone(),
            platform: "gateway".to_owned(),
            prompt: entry.question.clone(),
            outcome,
            reason: "settled",
        });
    }

    fn lock(&self) -> MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Register one pending question. `choices` carries display labels (possibly decorated with
    /// `(Recommended)`); `multi_select` is dropped when no choices exist. Returns its snapshot.
    pub fn register(
        &self,
        clarify_id: &str,
        session_key: &str,
        question: &str,
        choices: Option<Vec<String>>,
        multi_select: bool,
        authority: Option<ClarifyAuthority>,
    ) -> PendingClarify {
        let offered = choices.clone();
        self.register_with_display(
            clarify_id,
            session_key,
            question,
            choices,
            offered,
            multi_select,
            authority,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register_with_display(
        &self,
        clarify_id: &str,
        session_key: &str,
        question: &str,
        choices: Option<Vec<String>>,
        choices_offered: Option<Vec<String>>,
        multi_select: bool,
        authority: Option<ClarifyAuthority>,
    ) -> PendingClarify {
        let has_choices = choices.as_ref().is_some_and(|choices| !choices.is_empty());
        let mut state = self.lock();
        let sequence = state.next_sequence;
        state.next_sequence = state.next_sequence.saturating_add(1);
        let entry = Arc::new(Entry {
            clarify_id: clarify_id.to_owned(),
            session_key: session_key.to_owned(),
            question: question.to_owned(),
            choices: choices.filter(|choices| !choices.is_empty()),
            choices_offered: choices_offered.filter(|choices| !choices.is_empty()),
            multi_select: multi_select && has_choices,
            authority: authority.unwrap_or_default(),
            sequence,
            state: Mutex::new(EntryState {
                response: None,
                resolved: false,
                awaiting_text: !has_choices,
            }),
            notify: Notify::new(),
        });
        let snapshot = entry.snapshot();
        state
            .entries
            .insert(clarify_id.to_owned(), Arc::clone(&entry));
        state
            .session_index
            .entry(session_key.to_owned())
            .or_default()
            .push(clarify_id.to_owned());
        drop(state);
        self.notify_opened(&entry);
        snapshot
    }

    fn pending_entry(&self, clarify_id: &str) -> Option<Arc<Entry>> {
        let entry = self.lock().entries.get(clarify_id).cloned()?;
        (!entry.is_resolved()).then_some(entry)
    }

    /// The entry while it is still awaiting an answer (unknown/resolved/timed-out ids read None).
    pub fn get_pending(&self, clarify_id: &str) -> Option<PendingClarify> {
        self.pending_entry(clarify_id).map(|entry| entry.snapshot())
    }

    /// Oldest pending entry for `session_key`: awaiting free text, or any kind when
    /// `include_choice_prompts` is true.
    pub fn get_pending_for_session(
        &self,
        session_key: &str,
        include_choice_prompts: bool,
    ) -> Option<PendingClarify> {
        let state = self.lock();
        for clarify_id in state.session_index.get(session_key)? {
            let Some(entry) = state.entries.get(clarify_id) else {
                continue;
            };
            let resolved = entry.is_resolved();
            if resolved {
                continue;
            }
            if include_choice_prompts || entry.lock().awaiting_text {
                return Some(entry.snapshot());
            }
        }
        None
    }

    /// Every pending entry for `session_key`, oldest first.
    pub fn pending_for_session(&self, session_key: &str) -> Vec<PendingClarify> {
        let state = self.lock();
        let mut entries: Vec<Arc<Entry>> = state
            .session_index
            .get(session_key)
            .into_iter()
            .flatten()
            .filter_map(|id| state.entries.get(id).cloned())
            .collect();
        entries.retain(|entry| !entry.is_resolved());
        entries.sort_by_key(|entry| entry.sequence);
        entries.iter().map(|entry| entry.snapshot()).collect()
    }

    /// Whether the session has any unresolved pending clearify entry.
    pub fn has_pending(&self, session_key: &str) -> bool {
        !self.pending_for_session(session_key).is_empty()
    }

    pub fn pending_count(&self) -> usize {
        let state = self.lock();
        state
            .entries
            .values()
            .filter(|entry| !entry.is_resolved())
            .count()
    }

    /// Flip an entry into text-capture mode (user picked "Other" or the surface rendered text).
    pub fn mark_awaiting_text(&self, clarify_id: &str) -> bool {
        let Some(entry) = self.pending_entry(clarify_id) else {
            return false;
        };
        entry.lock().awaiting_text = true;
        true
    }

    /// Resolve a pending entry; first writer wins. False when already resolved/expired/unknown.
    pub fn resolve_gateway_clarify(&self, clarify_id: &str, response: &str) -> bool {
        let Some(entry) = self.lock().entries.get(clarify_id).cloned() else {
            return false;
        };
        if !entry.resolve_with(Some(response.to_owned())) {
            return false;
        }
        wake(&entry);
        let outcome = if response == CANCELLED {
            "cancelled"
        } else {
            "submitted"
        };
        self.notify_settled(&entry, outcome);
        true
    }

    /// Resolve only if `actor_id` may answer the pending prompt.
    pub fn resolve_from_actor(
        &self,
        clarify_id: &str,
        response: &str,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
    ) -> Result<bool, ClarifyRefusal> {
        if let Some(pending) = self.get_pending(clarify_id) {
            pending.check_actor(actor_id, admin_ids, admitted)?;
        }
        Ok(self.resolve_gateway_clarify(clarify_id, response))
    }

    pub fn mark_awaiting_text_from_actor(
        &self,
        clarify_id: &str,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
    ) -> Result<bool, ClarifyRefusal> {
        if let Some(pending) = self.get_pending(clarify_id) {
            pending.check_actor(actor_id, admin_ids, admitted)?;
        }
        Ok(self.mark_awaiting_text(clarify_id))
    }

    /// Try to resolve an entry from typed text. Selection-shaped invalid replies keep the entry
    /// armed (`RejectedSelection`); free prose on a native choice prompt is rejected
    /// (`RejectedProse`) so the router can withdraw it and route the message normally.
    pub fn attempt_text_response(&self, clarify_id: &str, response: &str) -> TextOutcome {
        let Some(entry) = self.pending_entry(clarify_id) else {
            return TextOutcome::NoPending;
        };
        let awaiting_text = entry.lock().awaiting_text;
        let pending = entry.snapshot();
        match coerce_text_response(&pending, awaiting_text, response) {
            Ok(value) => {
                if self.resolve_gateway_clarify(clarify_id, &value) {
                    TextOutcome::Resolved
                } else {
                    TextOutcome::NoPending
                }
            }
            Err(TextRejection::InvalidSelection) => TextOutcome::RejectedSelection,
            Err(TextRejection::Prose) => TextOutcome::RejectedProse,
        }
    }

    /// Cancel every pending prompt for a session (reset, stop, shutdown). First-writer-wins: an
    /// answer that already settled keeps its response and is not counted as cancelled.
    pub fn clear_session(&self, session_key: &str) -> usize {
        let mut state = self.lock();
        let ids = state.session_index.remove(session_key).unwrap_or_default();
        let mut cancelled = 0;
        let mut settled_entries = Vec::new();
        for id in ids {
            if let Some(entry) = state.entries.remove(&id)
                && entry.resolve_with(Some(CANCELLED.to_owned()))
            {
                wake(&entry);
                cancelled += 1;
                settled_entries.push(entry);
            }
        }
        drop(state);
        for entry in &settled_entries {
            self.notify_settled(entry, "cancelled");
        }
        cancelled
    }

    /// Withdraw every pending prompt across sessions (gateway shutdown).
    pub fn clear_all(&self) -> usize {
        let sessions: Vec<String> = self.lock().session_index.keys().cloned().collect();
        sessions
            .iter()
            .map(|session| self.clear_session(session))
            .sum()
    }

    /// Wait for one registered entry. Returns the stored response (including [`SKIPPED`] and
    /// [`CANCELLED`] sentinels) or `None` on timeout/unknown id. `timeout = None` waits without a
    /// limit. Dropping the wait future withdraws the entry fail-closed.
    pub async fn wait_for_response(
        &self,
        clarify_id: &str,
        timeout: Option<Duration>,
        cancel: Option<&CancellationToken>,
    ) -> Option<String> {
        let entry = self.lock().entries.get(clarify_id).cloned()?;
        let _cleanup = WaitCleanup {
            registry: self,
            clarify_id,
        };
        let deadline = timeout
            .filter(|limit| !limit.is_zero())
            .map(|limit| tokio::time::Instant::now() + limit);
        loop {
            if let Some(response) = entry.response() {
                return Some(response);
            }
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return self.withdraw_for_cancel(&entry);
            }
            let notified = entry.notify.notified();
            tokio::pin!(notified);
            if let Some(deadline) = deadline {
                tokio::select! {
                    () = &mut notified => {}
                    () = tokio::time::sleep_until(deadline) => {
                        if let Some(response) = entry.response() {
                            return Some(response);
                        }
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            return self.withdraw_for_cancel(&entry);
                        }
                        // Mark resolved with no response so adapters see a timeout, then retire.
                        if entry.resolve_with(None) {
                            self.notify_settled(&entry, "timed_out");
                        }
                        return None;
                    }
                    () = wait_cancelled(cancel) => {
                        if let Some(response) = entry.response() {
                            return Some(response);
                        }
                        return self.withdraw_for_cancel(&entry);
                    }
                }
            } else if let Some(cancel) = cancel {
                tokio::select! {
                    () = &mut notified => {}
                    () = cancel.cancelled() => {
                        if let Some(response) = entry.response() {
                            return Some(response);
                        }
                        return self.withdraw_for_cancel(&entry);
                    }
                }
            } else {
                notified.await;
            }
        }
    }

    fn withdraw_for_cancel(&self, entry: &Arc<Entry>) -> Option<String> {
        if !entry.resolve_with(Some(CANCELLED.to_owned())) {
            let state = entry.lock();
            return Some(state.response.clone().unwrap_or_default());
        }
        wake(entry);
        self.notify_settled(entry, "cancelled");
        Some(CANCELLED.to_owned())
    }
}

async fn wait_cancelled(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(cancel) => cancel.cancelled().await,
        None => std::future::pending().await,
    }
}

fn wake(entry: &Entry) {
    entry.notify.notify_waiters();
    entry.notify.notify_one();
}

struct WaitCleanup<'a> {
    registry: &'a ClarifyRegistry,
    clarify_id: &'a str,
}

impl Drop for WaitCleanup<'_> {
    fn drop(&mut self) {
        // A dropped waiter (cancelled turn, path reset) must not leave an answerable ghost.
        let Some(entry) = self.registry.lock().remove_locked(self.clarify_id) else {
            return;
        };
        if entry.resolve_with(Some(CANCELLED.to_owned())) {
            wake(&entry);
            self.registry.notify_settled(&entry, "cancelled");
        }
    }
}

/// Strip the presentation `(Recommended)` suffix.
pub fn strip_recommended(text: &str) -> String {
    let stripped = text.trim();
    if stripped
        .to_lowercase()
        .ends_with(&RECOMMENDED_LABEL.to_lowercase())
    {
        return stripped[..stripped.len() - RECOMMENDED_LABEL.len()]
            .trim()
            .to_owned();
    }
    stripped.to_owned()
}

fn match_label(text: &str, choices: &[String]) -> Option<String> {
    let wanted = strip_recommended(text).to_lowercase();
    choices.iter().find_map(|choice| {
        (strip_recommended(choice).to_lowercase() == wanted).then(|| choice.trim().to_owned())
    })
}

fn is_int(text: &str) -> bool {
    text.trim().parse::<i64>().is_ok()
}

fn split_tokens(text: &str) -> Option<Vec<&str>> {
    if text.contains(',') {
        let tokens: Vec<&str> = text
            .split(',')
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .collect();
        return Some(tokens);
    }
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() > 1 && parts.iter().all(|part| part.parse::<i64>().is_ok()) {
        Some(parts)
    } else {
        None
    }
}

fn selection_attempt_tokens<'a>(
    text: &'a str,
    choices: Option<&Vec<String>>,
) -> Option<Vec<&'a str>> {
    let stripped = text.trim();
    if stripped.is_empty() {
        return None;
    }
    let tokens = split_tokens(stripped);
    let Some(tokens) = tokens else {
        let digits = stripped.strip_prefix('-').unwrap_or(stripped);
        return (digits.chars().all(|ch| ch.is_numeric()) || is_int(stripped))
            .then(|| vec![stripped]);
    };
    if !stripped.contains(',') || tokens.is_empty() {
        return (!tokens.is_empty()).then_some(tokens);
    }
    let max_words = choices
        .map(|choices| {
            choices
                .iter()
                .map(|choice| choice.split_whitespace().count())
                .max()
                .unwrap_or(1)
                .max(1)
        })
        .unwrap_or(1);
    tokens
        .iter()
        .all(|token| is_int(token) || token.split_whitespace().count() <= max_words)
        .then_some(tokens)
}

fn coerce_multi_select_text(pending: &PendingClarify, text: &str) -> Option<String> {
    let choices = pending.choices.as_deref().unwrap_or(&[]);
    if text.is_empty() {
        return None;
    }
    let tokens = split_tokens(text);
    let iter: Vec<&str> = tokens
        .unwrap_or_else(|| vec![text])
        .into_iter()
        .filter(|token| !token.is_empty())
        .collect();
    if iter.is_empty() {
        return None;
    }
    let mut selected: Vec<String> = Vec::new();
    for token in iter {
        let label = if let Ok(index) = token.parse::<usize>() {
            index
                .checked_sub(1)
                .and_then(|index| choices.get(index))
                .map(|choice| choice.trim().to_owned())
        } else {
            match_label(token, choices)
        }?;
        if !selected.iter().any(|existing| existing == &label) {
            selected.push(label);
        }
    }
    (!selected.is_empty()).then(|| serde_json::to_string(&selected).expect("array serializes"))
}

/// Map a typed reply to the stored answer (or skip sentinel) or a rejection reason.
fn coerce_text_response(
    pending: &PendingClarify,
    awaiting_text: bool,
    response: &str,
) -> Result<String, TextRejection> {
    let text = response.trim();
    let skip = text.to_lowercase() == SKIP_WORD;
    let Some(choices) = pending
        .choices
        .as_deref()
        .filter(|choices| !choices.is_empty())
    else {
        return Ok(if skip {
            SKIPPED.to_owned()
        } else {
            text.to_owned()
        });
    };
    let mut selection_shaped = false;
    let coerced = if pending.multi_select {
        let value = coerce_multi_select_text(pending, text);
        selection_shaped =
            selection_attempt_tokens(text, Some(&pending.choices.clone().unwrap_or_default()))
                .is_some();
        value
    } else if is_int(text) {
        selection_shaped = true;
        let index = text.parse::<isize>().unwrap_or(0) - 1;
        if index >= 0 && (index as usize) < choices.len() {
            Some(choices[index as usize].clone())
        } else {
            match_label(text, choices)
        }
    } else {
        match_label(text, choices)
    };
    if let Some(value) = coerced {
        return Ok(value);
    }
    if skip {
        return Ok(SKIPPED.to_owned());
    }
    if awaiting_text {
        return Ok(text.to_owned());
    }
    Err(if selection_shaped {
        TextRejection::InvalidSelection
    } else {
        TextRejection::Prose
    })
}

/// Resolve the clarify timeout from a config value (upstream `resolve_clarify_timeout`):
/// legacy `clarify.timeout` when explicitly present, else `agent.clarify_timeout`, else 90.
/// Values `<= 0` are preserved as the unlimited sentinel.
pub fn resolve_clarify_timeout(config: &Value) -> i64 {
    let explicit = |path: &str| -> Option<i64> {
        let value = hermes_config::document::get_path(config, path)
            .ok()
            .flatten()?;
        match value {
            Value::Number(number) => number.as_i64(),
            Value::String(text) => text.trim().parse::<i64>().ok(),
            _ => None,
        }
    };
    explicit("clarify.timeout")
        .or_else(|| explicit("agent.clarify_timeout"))
        .unwrap_or(90)
}

/// Clarify wait timeout for a profile: `None` means unlimited (configured `<= 0`).
pub fn clarify_timeout_for_profile(profile_root: &Path) -> Option<Duration> {
    let timeout = hermes_config::profile_config::read_config(profile_root)
        .ok()
        .and_then(|raw| hermes_config::document::merged_config(&raw).ok())
        .map(|config| resolve_clarify_timeout(&config))
        .unwrap_or(90);
    (timeout > 0).then(|| Duration::from_secs(timeout as u64))
}

/// Authority for a messaging turn from the profile's `approvals.approvers`.
pub fn authority_for_source(profile_root: &Path, source: &SessionSource) -> ClarifyAuthority {
    let mut authority = ClarifyAuthority::requester(source);
    let Ok(raw) = hermes_config::profile_config::read_config(profile_root) else {
        return authority;
    };
    let Ok(config) = hermes_config::document::merged_config(&raw) else {
        return authority;
    };
    if let Ok(Some(Value::Array(items))) =
        hermes_config::document::get_path(&config, "approvals.approvers")
    {
        let approvers: Vec<String> = items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect();
        // An explicit empty approvers list is valid (requesters/admin only).
        if !approvers.is_empty() || items.is_empty() {
            authority.approvers = approvers;
        }
    }
    authority
}

/// `ClarifyPrompt` adapter that delivers each question through a live gateway platform and
/// waits for a button callback or typed reply through [`ClarifyRegistry`].
pub struct MessagingClarifyPrompt {
    pub registry: Arc<ClarifyRegistry>,
    pub platform: Arc<dyn Platform>,
    pub session_key: String,
    pub source: SessionSource,
    pub authority: ClarifyAuthority,
    pub timeout: Option<Duration>,
    pub cancel: CancellationToken,
}

impl MessagingClarifyPrompt {
    fn metadata(&self) -> Option<Value> {
        self.source
            .thread_id
            .as_ref()
            .map(|thread| json!({"thread_id": thread}))
    }

    async fn retire(&self, clarify_id: &str, notice: &str) {
        self.platform.retire_clarify_card(clarify_id, notice).await;
    }
}

#[async_trait]
impl ClarifyPrompt for MessagingClarifyPrompt {
    async fn ask(&self, questions: &[ClarifyQuestion]) -> ClarifyReply {
        let mut answers = HashMap::new();
        let metadata = self.metadata();
        for question in questions {
            if self.cancel.is_cancelled() {
                return ClarifyReply {
                    answers,
                    outcome: "cancelled".to_owned(),
                    notice: None,
                };
            }
            let clarify_id = format!("cl_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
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
                &self.session_key,
                &question.question,
                choices.clone(),
                offered,
                question.multi_select,
                Some(self.authority.clone()),
            );
            let has_choices = choices.is_some();
            // Multi-select has no portable button grid yet: always use the numbered text
            // fallback so comma/space replies work identically on every adapter.
            let text_mode =
                !self.platform.renders_clarify_buttons() || question.multi_select || !has_choices;
            if text_mode && has_choices {
                self.registry.mark_awaiting_text(&clarify_id);
            }
            let mut result = if !text_mode {
                self.platform
                    .send_clarify(
                        &self.source.chat_id,
                        &question.question,
                        choices.as_deref().unwrap_or(&[]),
                        question.multi_select,
                        &clarify_id,
                        &self.session_key,
                        metadata.as_ref(),
                    )
                    .await
            } else {
                let text = crate::platform::format_clarify_prompt(
                    &question.question,
                    choices.as_deref().unwrap_or(&[]),
                    question.multi_select,
                );
                self.platform
                    .send(&self.source.chat_id, &text, None, metadata.as_ref())
                    .await
            };
            if !result.success && !text_mode && result.error_kind != Some(SendErrorKind::Forbidden)
            {
                // A native card that failed definitively is retried once as the numbered text
                // prompt; a refused destination is never re-sent as text.
                if has_choices {
                    self.registry.mark_awaiting_text(&clarify_id);
                }
                let text = crate::platform::format_clarify_prompt(
                    &question.question,
                    choices.as_deref().unwrap_or(&[]),
                    question.multi_select,
                );
                result = self
                    .platform
                    .send(&self.source.chat_id, &text, None, metadata.as_ref())
                    .await;
            }
            if !result.success {
                let declined = result.error_kind == Some(SendErrorKind::Forbidden);
                let notice = if declined {
                    UNDELIVERED_DECLINED
                } else {
                    UNDELIVERED
                };
                self.registry.clear_session(&self.session_key);
                return ClarifyReply {
                    answers,
                    outcome: "undelivered".to_owned(),
                    notice: Some(notice.to_owned()),
                };
            }
            let response = self
                .registry
                .wait_for_response(&clarify_id, self.timeout, Some(&self.cancel))
                .await;
            match response {
                Some(value) if value == CANCELLED => {
                    self.retire(&clarify_id, "[clarify cancelled]").await;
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
                    if self.cancel.is_cancelled() {
                        self.retire(&clarify_id, "[clarify cancelled]").await;
                        return ClarifyReply {
                            answers,
                            outcome: "cancelled".to_owned(),
                            notice: None,
                        };
                    }
                    let minutes = self
                        .timeout
                        .map(|timeout| timeout.as_secs() / 60)
                        .unwrap_or(0);
                    let notice = format!("[user did not respond within {minutes}m]");
                    self.retire(&clarify_id, &notice).await;
                    return ClarifyReply {
                        answers,
                        outcome: "timed_out".to_owned(),
                        notice: Some(notice),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{PlatformCapabilities, PlatformId, SendResult};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn authority(requester: &str, approvers: &[&str]) -> ClarifyAuthority {
        ClarifyAuthority {
            requester_id: requester.to_owned(),
            requester_name: format!("user-{requester}"),
            chat_type: "group".to_owned(),
            approvers: approvers.iter().map(|value| (*value).to_owned()).collect(),
        }
    }

    #[test]
    fn authority_allows_wildcard_requester_approver_and_admin() {
        let open = authority("1", &["*"]);
        assert!(open.may_answer("9", &[], true));
        assert!(!open.may_answer("9", &[], false));

        let narrowed = authority("1", &["2"]);
        assert!(narrowed.may_answer("1", &[], true));
        assert!(narrowed.may_answer("2", &[], true));
        assert!(narrowed.may_answer("3", &["3".to_owned()], true));
        let refusal = narrowed.check("9", &[], true).unwrap_err();
        assert_eq!(refusal.requester(), Some("user-1"));
        assert!(refusal.text().contains("user-1"));

        let empty = ClarifyAuthority {
            approvers: vec![],
            ..authority("1", &[])
        };
        assert!(empty.may_answer("1", &[], true));
        assert!(!empty.may_answer("2", &[], true));
        assert!(empty.may_answer("3", &["3".to_owned()], true));
        assert!(!ClarifyAuthority::default().may_answer("1", &[], false));
    }

    #[test]
    fn registry_tracks_lifecycle_sessions_and_first_writer() {
        let registry = ClarifyRegistry::new();
        registry.register(
            "id1",
            "sk1",
            "Pick one",
            Some(vec!["A".into(), "B".into()]),
            false,
            None,
        );
        assert!(registry.get_pending("id1").is_some());
        assert_eq!(
            registry
                .get_pending_for_session("sk1", true)
                .unwrap()
                .clarify_id,
            "id1"
        );
        // Choice prompts are hidden from the text-awaiting lookup until flipped.
        assert!(registry.get_pending_for_session("sk1", false).is_none());
        assert!(registry.mark_awaiting_text("id1"));
        assert!(registry.get_pending_for_session("sk1", false).is_some());
        assert!(registry.resolve_gateway_clarify("id1", "A"));
        assert!(!registry.resolve_gateway_clarify("id1", "late"));
        assert!(registry.get_pending("id1").is_none());
        assert!(registry.get_pending_for_session("sk1", true).is_none());

        registry.register("open", "sk2", "Free?", None, true, None);
        let open = registry.get_pending("open").unwrap();
        assert!(open.awaiting_text);
        assert!(!open.multi_select);
    }

    #[test]
    fn clear_session_cancels_pending_but_preserves_resolved_answers() {
        let registry = Arc::new(ClarifyRegistry::new());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        registry.register("answered", "sk", "Q?", Some(vec!["A".into()]), false, None);
        let waiter = {
            let registry = Arc::clone(&registry);
            rt.spawn(async move { registry.wait_for_response("answered", None, None).await })
        };
        rt.block_on(tokio::task::yield_now());
        assert!(registry.resolve_gateway_clarify("answered", "A"));
        registry.register("pending", "sk", "Q2?", Some(vec!["A".into()]), false, None);
        assert_eq!(registry.clear_session("sk"), 1);
        assert!(registry.get_pending("pending").is_none());
        let response = rt.block_on(waiter).unwrap();
        assert_eq!(response.as_deref(), Some("A"));
    }

    #[tokio::test]
    async fn resolve_unblocks_waiter_and_clear_withdraws_it() {
        let registry = Arc::new(ClarifyRegistry::new());
        registry.register(
            "id",
            "sk",
            "Q?",
            Some(vec!["A".into(), "B".into()]),
            false,
            None,
        );
        let waiter = {
            let registry = Arc::clone(&registry);
            tokio::spawn(async move { registry.wait_for_response("id", None, None).await })
        };
        tokio::task::yield_now().await;
        assert!(registry.resolve_gateway_clarify("id", "B"));
        assert_eq!(waiter.await.unwrap().as_deref(), Some("B"));

        registry.register("id2", "sk2", "Q?", Some(vec!["A".into()]), false, None);
        let waiter = {
            let registry = Arc::clone(&registry);
            tokio::spawn(async move { registry.wait_for_response("id2", None, None).await })
        };
        tokio::task::yield_now().await;
        assert_eq!(registry.clear_session("sk2"), 1);
        assert_eq!(waiter.await.unwrap().as_deref(), Some(CANCELLED));
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_is_deterministic_with_fake_clock() {
        let registry = Arc::new(ClarifyRegistry::new());
        registry.register("id", "sk", "Q?", None, false, None);
        let waiter = {
            let registry = Arc::clone(&registry);
            tokio::spawn(async move {
                registry
                    .wait_for_response("id", Some(Duration::from_secs(90)), None)
                    .await
            })
        };
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(89)).await;
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(waiter.await.unwrap(), None);
        assert!(registry.get_pending("id").is_none());
        assert!(!registry.resolve_gateway_clarify("id", "late"));
    }

    #[tokio::test]
    async fn interrupt_cancels_the_wait_even_without_timeout() {
        let registry = Arc::new(ClarifyRegistry::new());
        registry.register("id", "sk", "Q?", Some(vec!["A".into()]), false, None);
        let cancel = CancellationToken::new();
        let waiter = {
            let registry = Arc::clone(&registry);
            let cancel = cancel.clone();
            tokio::spawn(async move { registry.wait_for_response("id", None, Some(&cancel)).await })
        };
        tokio::task::yield_now().await;
        cancel.cancel();
        assert_eq!(waiter.await.unwrap().as_deref(), Some(CANCELLED));
        assert!(!registry.resolve_gateway_clarify("id", "late"));
    }

    #[test]
    fn text_parser_handles_selection_prose_skip_multi_and_cancel_sentinel() {
        let registry = ClarifyRegistry::new();
        registry.register(
            "single",
            "sk",
            "Pick",
            Some(vec!["Rebase (Recommended)".into(), "Merge".into()]),
            false,
            None,
        );
        assert_eq!(
            registry.attempt_text_response("single", "2"),
            TextOutcome::Resolved
        );
        assert!(!registry.resolve_gateway_clarify("single", "again"));

        registry.register(
            "single",
            "sk",
            "Pick",
            Some(vec!["Rebase (Recommended)".into(), "Merge".into()]),
            false,
            None,
        );
        assert_eq!(
            registry.attempt_text_response("single", "merge"),
            TextOutcome::Resolved
        );

        registry.register(
            "single",
            "sk",
            "Pick",
            Some(vec!["A".into(), "B".into()]),
            false,
            None,
        );
        assert_eq!(
            registry.attempt_text_response("single", "9"),
            TextOutcome::RejectedSelection
        );
        assert!(registry.get_pending("single").is_some());
        assert_eq!(
            registry.attempt_text_response("single", "skip"),
            TextOutcome::Resolved
        );

        registry.register(
            "prose",
            "sk",
            "Pick",
            Some(vec!["A".into(), "B".into()]),
            false,
            None,
        );
        assert_eq!(
            registry.attempt_text_response("prose", "one more unrelated thought"),
            TextOutcome::RejectedProse
        );
        assert!(registry.get_pending("prose").is_some());

        registry.register("open", "sk", "Free?", None, false, None);
        assert_eq!(
            registry.attempt_text_response("open", "anything"),
            TextOutcome::Resolved
        );

        registry.register(
            "multi",
            "sk",
            "Pick some",
            Some(vec!["A".into(), "B".into(), "C".into()]),
            true,
            None,
        );
        assert_eq!(
            registry.attempt_text_response("multi", "1, 1, 3"),
            TextOutcome::Resolved
        );

        registry.register(
            "multi2",
            "sk",
            "Pick some",
            Some(vec!["A".into(), "B".into(), "C".into()]),
            true,
            None,
        );
        assert_eq!(
            registry.attempt_text_response("multi2", "99"),
            TextOutcome::RejectedSelection
        );
        assert!(registry.get_pending("multi2").is_some());
        assert_eq!(
            registry.attempt_text_response("multi2", "nope,nope"),
            TextOutcome::RejectedSelection
        );
        assert_eq!(
            registry.attempt_text_response("multi2", "just checking the visual UI"),
            TextOutcome::RejectedProse
        );

        registry.register("cancelled", "sk", "Q?", None, false, None);
        assert!(registry.resolve_gateway_clarify("cancelled", CANCELLED));
        assert_eq!(
            registry.attempt_text_response("cancelled", "late"),
            TextOutcome::NoPending
        );
    }

    #[test]
    fn authority_for_source_reads_profile_approvals() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "approvals:\n  approvers: [\"2\", \"3\"]\n",
        )
        .unwrap();
        let authority = authority_for_source(dir.path(), &source());
        assert_eq!(authority.requester_id, "1");
        assert_eq!(authority.requester_name, "owner");
        assert_eq!(authority.chat_type, "dm");
        assert_eq!(authority.approvers, vec!["2".to_owned(), "3".to_owned()]);
        assert!(authority.may_answer("2", &[], true));
        assert!(!authority.may_answer("9", &[], true));
        // Default merged config keeps the open wildcard list.
        let other = tempfile::tempdir().unwrap();
        let default = authority_for_source(other.path(), &source());
        assert_eq!(default.approvers, vec!["*".to_owned()]);
    }

    #[test]
    fn timeout_resolver_prefers_legacy_explicit_and_preserves_unlimited() {
        assert_eq!(resolve_clarify_timeout(&json!({})), 90);
        assert_eq!(
            resolve_clarify_timeout(&json!({"agent": {"clarify_timeout": 900}})),
            900
        );
        assert_eq!(
            resolve_clarify_timeout(
                &json!({"clarify": {"timeout": 120}, "agent": {"clarify_timeout": 900}})
            ),
            120
        );
        assert_eq!(
            resolve_clarify_timeout(&json!({"agent": {"clarify_timeout": 0}})),
            0
        );
        assert_eq!(
            resolve_clarify_timeout(&json!({"clarify": {"timeout": -1}})),
            -1
        );
        assert_eq!(
            resolve_clarify_timeout(&json!({"agent": {"clarify_timeout": "soon"}})),
            90
        );
    }

    struct FakePlatform {
        sent: Mutex<Vec<String>>,
        sent_notify: Notify,
        fail: Option<SendErrorKind>,
        buttons: bool,
        retired: Mutex<Vec<String>>,
        sent_count: AtomicUsize,
    }

    impl FakePlatform {
        fn new(buttons: bool) -> Self {
            Self {
                sent: Mutex::default(),
                sent_notify: Notify::new(),
                fail: None,
                buttons,
                retired: Mutex::default(),
                sent_count: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl Platform for FakePlatform {
        fn id(&self) -> PlatformId {
            PlatformId::new("fake")
        }
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities::default()
        }
        fn renders_clarify_buttons(&self) -> bool {
            self.buttons
        }
        async fn connect(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn disconnect(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send(
            &self,
            _chat_id: &str,
            content: &str,
            _reply_to: Option<&str>,
            _metadata: Option<&Value>,
        ) -> SendResult {
            self.sent_count.fetch_add(1, Ordering::Relaxed);
            if let Some(kind) = self.fail {
                return SendResult::failed("refused", kind);
            }
            self.sent.lock().unwrap().push(content.to_owned());
            self.sent_notify.notify_one();
            SendResult::ok(Some("m-1".into()))
        }
        async fn send_clarify(
            &self,
            chat_id: &str,
            question: &str,
            choices: &[String],
            multi_select: bool,
            _clarify_id: &str,
            _session_key: &str,
            metadata: Option<&Value>,
        ) -> SendResult {
            let text = crate::platform::format_clarify_prompt(question, choices, multi_select);
            self.send(chat_id, &text, None, metadata).await
        }
        async fn retire_clarify_card(&self, clarify_id: &str, notice: &str) {
            self.retired
                .lock()
                .unwrap()
                .push(format!("{clarify_id}:{notice}"));
        }
    }

    fn source() -> SessionSource {
        SessionSource {
            platform: PlatformId::new("telegram"),
            chat_id: "42".into(),
            chat_name: None,
            chat_type: crate::platform::ChatType::Dm,
            user_id: Some("1".into()),
            user_name: Some("owner".into()),
            thread_id: Some("topic-7".into()),
            parent_chat_id: None,
            scope_id: None,
            message_id: None,
            is_bot: false,
            profile: None,
        }
    }

    #[tokio::test]
    async fn messaging_prompt_delivers_plain_text_and_accepts_text_reply() {
        let registry = Arc::new(ClarifyRegistry::new());
        let platform = Arc::new(FakePlatform::new(false));
        let prompt = MessagingClarifyPrompt {
            registry: Arc::clone(&registry),
            platform: platform.clone(),
            session_key: "sk".into(),
            source: source(),
            authority: authority_for_source(Path::new("/nonexistent"), &source()),
            timeout: Some(Duration::from_secs(90)),
            cancel: CancellationToken::new(),
        };
        let questions = hermes_tools::clarify::normalize_questions(Some(&json!([
            {"question": "Pick", "choices": ["first", "second"]}
        ])))
        .unwrap();
        let task = {
            let prompt = Arc::new(prompt);
            tokio::spawn(async move { prompt.ask(&questions).await })
        };
        platform.sent_notify.notified().await;
        let pending = registry.get_pending_for_session("sk", true).unwrap();
        assert!(pending.awaiting_text);
        assert_eq!(
            registry.attempt_text_response(&pending.clarify_id, "2"),
            TextOutcome::Resolved
        );
        let reply = task.await.unwrap();
        assert_eq!(reply.outcome, "submitted");
        assert_eq!(
            reply.answers.get("q0").cloned().flatten().as_deref(),
            Some("second")
        );
        let sent = platform.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("1. first"));
        assert!(sent[0].contains("2. second"));
    }

    #[tokio::test]
    async fn messaging_prompt_uses_buttons_for_single_select_and_falls_back_on_failure() {
        let registry = Arc::new(ClarifyRegistry::new());
        let platform = Arc::new(FakePlatform::new(true));
        let prompt = MessagingClarifyPrompt {
            registry: Arc::clone(&registry),
            platform: platform.clone(),
            session_key: "sk".into(),
            source: source(),
            authority: ClarifyAuthority::requester(&source()),
            timeout: Some(Duration::from_secs(90)),
            cancel: CancellationToken::new(),
        };
        let questions = hermes_tools::clarify::normalize_questions(Some(&json!([
            {"question": "Pick", "choices": ["first", "second"]}
        ])))
        .unwrap();
        let multi_questions = hermes_tools::clarify::normalize_questions(Some(&json!([
            {"question": "Pick some", "choices": ["first", "second"], "multi_select": true}
        ])))
        .unwrap();
        let prompt = Arc::new(prompt);
        let task = {
            let prompt = Arc::clone(&prompt);
            let questions = questions.clone();
            tokio::spawn(async move { prompt.ask(&questions).await })
        };
        platform.sent_notify.notified().await;
        let pending = registry.get_pending_for_session("sk", true).unwrap();
        assert!(!pending.awaiting_text);
        assert_eq!(
            registry.attempt_text_response(&pending.clarify_id, "some prose"),
            TextOutcome::RejectedProse
        );
        assert_eq!(
            registry.attempt_text_response(&pending.clarify_id, "1"),
            TextOutcome::Resolved
        );
        let reply = task.await.unwrap();
        assert_eq!(reply.outcome, "submitted");

        // Multi-select always uses text mode even on a button adapter.
        let task = {
            let prompt = Arc::clone(&prompt);
            let questions = multi_questions.clone();
            tokio::spawn(async move { prompt.ask(&questions).await })
        };
        platform.sent_notify.notified().await;
        let pending = registry.get_pending_for_session("sk", true).unwrap();
        assert!(pending.awaiting_text);
        assert_eq!(
            registry.attempt_text_response(&pending.clarify_id, "1, 2"),
            TextOutcome::Resolved
        );
        let reply = task.await.unwrap();
        assert_eq!(reply.outcome, "submitted");
        assert_eq!(
            reply.answers.get("q0").cloned().flatten().as_deref(),
            Some("[\"first (Recommended)\",\"second\"]")
        );

        // A refusing destination reports undelivered and withdraws the entry.
        struct Refusing;
        #[async_trait]
        impl Platform for Refusing {
            fn id(&self) -> PlatformId {
                PlatformId::new("fake")
            }
            fn capabilities(&self) -> PlatformCapabilities {
                PlatformCapabilities::default()
            }
            fn renders_clarify_buttons(&self) -> bool {
                true
            }
            async fn connect(&self) -> anyhow::Result<bool> {
                Ok(true)
            }
            async fn disconnect(&self) -> anyhow::Result<()> {
                Ok(())
            }
            async fn send(
                &self,
                _: &str,
                _: &str,
                _: Option<&str>,
                _: Option<&Value>,
            ) -> SendResult {
                SendResult::failed("refused", SendErrorKind::Forbidden)
            }
            async fn send_clarify(
                &self,
                _: &str,
                _: &str,
                _: &[String],
                _: bool,
                _: &str,
                _: &str,
                _: Option<&Value>,
            ) -> SendResult {
                SendResult::failed("refused", SendErrorKind::Forbidden)
            }
        }
        let refusing = Arc::new(Refusing);
        let prompt = MessagingClarifyPrompt {
            registry: Arc::clone(&registry),
            platform: refusing,
            session_key: "refused".into(),
            source: source(),
            authority: ClarifyAuthority::requester(&source()),
            timeout: Some(Duration::from_secs(90)),
            cancel: CancellationToken::new(),
        };
        let reply = prompt.ask(&questions).await;
        assert_eq!(reply.outcome, "undelivered");
        assert_eq!(reply.notice.as_deref(), Some(UNDELIVERED_DECLINED));
        assert!(!registry.has_pending("refused"));
    }
}

#[cfg(test)]
mod prompt_observer_tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct RecordingObserver {
        opened: StdMutex<Vec<PromptOpened>>,
        settled: StdMutex<Vec<PromptSettled>>,
    }

    impl PromptHookObserver for RecordingObserver {
        fn opened(&self, event: PromptOpened) {
            self.opened.lock().unwrap().push(event);
        }
        fn settled(&self, event: PromptSettled) {
            self.settled.lock().unwrap().push(event);
        }
    }

    #[test]
    fn clarify_registry_reports_open_resolve_timeout_and_cancel() {
        let observer = Arc::new(RecordingObserver::default());
        let registry = ClarifyRegistry::new().with_prompt_observer(Arc::clone(&observer) as _);
        registry.register(
            "cl_1",
            "agent:main:telegram:dm:1",
            "Pick one",
            Some(vec!["A".to_owned(), "B".to_owned()]),
            false,
            Some(ClarifyAuthority::default()),
        );
        {
            let opened = observer.opened.lock().unwrap();
            assert_eq!(opened.len(), 1);
            assert_eq!(opened[0].kind, "clarify");
            assert_eq!(opened[0].prompt_id, "cl_1");
            assert_eq!(opened[0].prompt, "Pick one");
            assert_eq!(opened[0].params["event"], "clarify.request");
            assert_eq!(opened[0].params["question"], "Pick one");
        }
        assert!(registry.resolve_gateway_clarify("cl_1", "A"));
        assert!(!registry.resolve_gateway_clarify("cl_1", "late"));
        {
            let settled = observer.settled.lock().unwrap();
            assert_eq!(settled.len(), 1);
            assert_eq!(settled[0].outcome, "submitted");
            assert_eq!(settled[0].reason, "settled");
        }
        registry.register(
            "cl_2",
            "sk",
            "Second?",
            None,
            false,
            Some(ClarifyAuthority::default()),
        );
        assert_eq!(registry.clear_session("sk"), 1);
        let settled = observer.settled.lock().unwrap();
        assert_eq!(settled.len(), 2);
        assert_eq!(settled[1].prompt_id, "cl_2");
        assert_eq!(settled[1].outcome, "cancelled");
    }
}
