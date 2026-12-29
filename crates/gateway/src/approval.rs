//! Gateway approval queue, authority and live transport binding.
//!
//! Mirrors the bounded gateway subset of upstream `approval/gate.py`,
//! `approval/gateway_wait.py`, `gateway/approval_actor.py` and
//! `gateway/run_turn_runner_approval_*.py`: pending approvals are shared between
//! API streamed runs and messaging turns, an adapter button or typed
//! `/approve`/`/deny` resolves the live waiter with actor authorization, and
//! persistent cards are edited/retired when the request settles by answer,
//! timeout, cancellation or interrupt.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::SessionId;
use hermes_runtime::approval::{ApprovalPrompt, ApprovalRequest, ApprovalScope, PromptChoice};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::platform::{Platform, PlatformId, SendErrorKind, SessionSource};

/// Finished API runs kept so a late answer reports `approval_not_active`.
const RETAINED_RUNS: usize = 256;
/// Settled entries retained only until their waiter cleans up; bound the map for tests/hosts
/// that resolve entries directly without awaiting.
const RETAINED_ENTRIES: usize = 2048;
/// Upstream `gateway.exec_approval.not_requester`.
const NOT_REQUESTER_PREFIX: &str = "Only ";
const NOT_REQUESTER_SUFFIX: &str = " can answer this approval.";
/// Upstream `gateway.exec_approval.not_requester_admins_only`.
pub const ADMINS_ONLY_REFUSAL: &str =
    "Only an admin or a listed approver can answer this approval.";
/// Card notice used when a pending request is withdrawn by stop/reset/interrupt/shutdown.
pub const APPROVAL_CANCELLED_NOTICE: &str = "[approval cancelled]";
/// Card notice used when another surface answered the pending request.
pub const APPROVAL_ANSWERED_NOTICE: &str = "[approval answered]";

/// Who may answer a gateway approval from a chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalAuthority {
    pub requester_id: String,
    pub requester_name: String,
    pub chat_type: String,
    /// `["*"]` (the upstream default) lets any admitted chat member answer; an explicit list
    /// narrows it to the requester, listed ids and admins.
    pub approvers: Vec<String>,
}

impl Default for ApprovalAuthority {
    fn default() -> Self {
        Self {
            requester_id: String::new(),
            requester_name: String::new(),
            chat_type: String::new(),
            approvers: vec!["*".to_owned()],
        }
    }
}

impl ApprovalAuthority {
    /// Authority for the turn's requester with the default open approver list.
    pub fn requester(source: &SessionSource) -> Self {
        Self {
            requester_id: source.user_id.clone().unwrap_or_default(),
            requester_name: source.user_name.clone().unwrap_or_default(),
            chat_type: source.chat_type.as_str().to_owned(),
            approvers: vec!["*".to_owned()],
        }
    }

    /// Whether `actor_id` may answer this approval; `Err` names who may answer instead.
    pub fn check(
        &self,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
    ) -> Result<(), ApprovalRefusal> {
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
            return Err(ApprovalRefusal {
                requester: None,
                admins_only: true,
            });
        };
        Err(ApprovalRefusal {
            requester: Some(name),
            admins_only: false,
        })
    }

    pub fn may_answer(&self, actor_id: &str, admin_ids: &[String], admitted: bool) -> bool {
        self.check(actor_id, admin_ids, admitted).is_ok()
    }
}

/// Refusal returned when an actor may not answer a pending approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRefusal {
    requester: Option<String>,
    admins_only: bool,
}

impl ApprovalRefusal {
    pub fn requester(&self) -> Option<&str> {
        self.requester.as_deref()
    }

    pub fn admins_only(&self) -> bool {
        self.admins_only
    }

    pub fn text(&self) -> String {
        match &self.requester {
            Some(name) => format!("{NOT_REQUESTER_PREFIX}{name}{NOT_REQUESTER_SUFFIX}"),
            None => ADMINS_ONLY_REFUSAL.to_owned(),
        }
    }
}

/// Authority for a messaging turn from the profile's `approvals.approvers` setting.
pub fn authority_for_source(profile_root: &Path, source: &SessionSource) -> ApprovalAuthority {
    let authority = crate::clarify::authority_for_source(profile_root, source);
    ApprovalAuthority {
        requester_id: authority.requester_id,
        requester_name: authority.requester_name,
        chat_type: authority.chat_type,
        approvers: authority.approvers,
    }
}

/// The `approvals.timeout` of the profile, with upstream's 300s default when unreadable.
pub fn approval_timeout_for_profile(profile_root: &Path) -> Duration {
    let seconds = hermes_config::profile_config::read_config(profile_root)
        .ok()
        .and_then(|source| hermes_config::approval::ApprovalPolicy::parse(&source).ok())
        .map_or(300, |policy| policy.timeout);
    Duration::from_secs(seconds)
}

/// Human wording for an approval window (`300` -> `"5 minutes"`).
pub fn format_approval_window(timeout: Duration) -> String {
    let seconds = timeout.as_secs();
    if seconds >= 60 && seconds.is_multiple_of(60) {
        let minutes = seconds / 60;
        if minutes == 1 {
            "1 minute".to_owned()
        } else {
            format!("{minutes} minutes")
        }
    } else if seconds == 1 {
        "1 second".to_owned()
    } else {
        format!("{seconds} seconds")
    }
}

/// Deadline line rendered by native approval cards (upstream `gateway.exec_approval.deadline`).
pub fn format_approval_deadline(timeout: Duration) -> String {
    format!(
        "If you don't answer within {} it will NOT run.",
        format_approval_window(timeout)
    )
}

/// Upstream `APPROVAL_TIMED_OUT_NOTICE`.
pub fn approval_timeout_notice(timeout: Duration) -> String {
    format!(
        "⌛ Approval timed out after {} — the command was NOT run. Ask me to try again if you still want it, or raise approvals.timeout in config.yaml.",
        format_approval_window(timeout)
    )
}

/// Text fallback used by adapters without native approval buttons.
pub fn format_approval_prompt(
    command: &str,
    description: Option<&str>,
    allow_once: bool,
    allow_session: bool,
    allow_permanent: bool,
    smart_denied: bool,
    timeout: Duration,
) -> String {
    let mut choices = Vec::new();
    if allow_once {
        choices.push("`/approve` to run it once".to_owned());
    }
    if allow_session && !smart_denied {
        choices.push(
            "`/approve session` to allow this pattern for the rest of this session".to_owned(),
        );
    }
    if allow_permanent && allow_session && !smart_denied {
        choices.push("`/approve always` to allow it permanently".to_owned());
    }
    choices.push("`/deny` to cancel".to_owned());
    let instruction = if choices.len() == 1 {
        format!("{}.\n", choices[0])
    } else {
        format!(
            "{}, or {}.\n",
            choices[..choices.len() - 1].join(", "),
            choices
                .last()
                .map(String::as_str)
                .unwrap_or("`/deny` to cancel")
        )
    };
    let mut text = format!("⚠️ Approval required\n\n```\n{command}\n```\n");
    if let Some(description) = description.filter(|text| !text.trim().is_empty()) {
        text.push_str(&format!("\nReason: {description}\n"));
    }
    if smart_denied {
        text.push_str("\nThis approval covers one operation only.\n");
    }
    text.push('\n');
    text.push_str(&instruction);
    text.push_str(&format!(
        "If you don't answer within {} it will NOT run.",
        format_approval_window(timeout)
    ));
    text
}

/// One approval card request handed to an adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalCard {
    pub request_id: String,
    pub session_key: String,
    pub command: String,
    pub description: Option<String>,
    pub allow_once: bool,
    pub allow_session: bool,
    pub allow_permanent: bool,
    pub smart_denied: bool,
    pub timeout: Duration,
}

impl ApprovalCard {
    /// Shared deadline sentence for card bodies (empty timeout renders no deadline).
    pub fn deadline_line(&self) -> Option<String> {
        (self.timeout > Duration::ZERO).then(|| format_approval_deadline(self.timeout))
    }
}

/// Parameters for registering a messaging approval waiter.
pub struct NewApproval<'a> {
    pub session_key: &'a str,
    pub tool_name: &'a str,
    pub description: &'a str,
    pub allow_once: bool,
    pub allow_session: bool,
    pub allow_permanent: bool,
    pub smart_denied: bool,
    pub authority: ApprovalAuthority,
    pub source: Option<&'a SessionSource>,
}

/// Read-only snapshot of a pending approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApproval {
    pub request_id: String,
    pub session_key: String,
    pub run_id: Option<String>,
    pub tool_name: String,
    pub command: String,
    pub description: String,
    pub allow_once: bool,
    pub allow_session: bool,
    pub allow_permanent: bool,
    pub smart_denied: bool,
    pub authority: Option<ApprovalAuthority>,
    pub platform: Option<PlatformId>,
    pub chat_id: Option<String>,
    pub thread_id: Option<String>,
    pub sequence: u64,
}

impl PendingApproval {
    pub fn check_actor(
        &self,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
    ) -> Result<(), ApprovalRefusal> {
        self.authority
            .clone()
            .unwrap_or_default()
            .check(actor_id, admin_ids, admitted)
    }

    pub fn refusal(
        &self,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
    ) -> Option<ApprovalRefusal> {
        self.check_actor(actor_id, admin_ids, admitted).err()
    }
}

/// Result of resolving an API run approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    NotFound,
    NotActive,
    NotPending,
    Resolved(usize),
}

/// Outcome of awaiting one pending approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalWait {
    Resolved(PromptChoice),
    TimedOut,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ApprovalSettlement {
    Resolved(PromptChoice),
    TimedOut,
    Cancelled(String),
}

struct EntryState {
    settlement: Option<ApprovalSettlement>,
}

struct Entry {
    snapshot: PendingApproval,
    state: Mutex<EntryState>,
    notify: Notify,
}

impl Entry {
    fn lock(&self) -> MutexGuard<'_, EntryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_settled(&self) -> bool {
        self.lock().settlement.is_some()
    }

    fn wait_result(&self) -> Option<ApprovalWait> {
        match self.lock().settlement.as_ref()? {
            ApprovalSettlement::Resolved(choice) => Some(ApprovalWait::Resolved(*choice)),
            ApprovalSettlement::TimedOut => Some(ApprovalWait::TimedOut),
            ApprovalSettlement::Cancelled(_) => Some(ApprovalWait::Cancelled),
        }
    }

    fn settle(&self, settlement: ApprovalSettlement) -> bool {
        let mut state = self.lock();
        if state.settlement.is_some() {
            return false;
        }
        state.settlement = Some(settlement);
        true
    }
}

struct Run {
    owner: Arc<str>,
    active: bool,
}

#[derive(Default)]
struct RegistryState {
    runs: HashMap<String, Run>,
    run_order: VecDeque<String>,
    entries: HashMap<String, Arc<Entry>>,
    run_index: HashMap<String, Vec<String>>,
    session_index: HashMap<String, Vec<String>>,
    next_sequence: u64,
}

impl RegistryState {
    fn remove_from_run_index(&mut self, run_id: &str, request_id: &str) {
        if let Some(ids) = self.run_index.get_mut(run_id) {
            ids.retain(|id| id != request_id);
            if ids.is_empty() {
                self.run_index.remove(run_id);
            }
        }
    }

    fn remove_from_session_index(&mut self, session_key: &str, request_id: &str) {
        if let Some(ids) = self.session_index.get_mut(session_key) {
            ids.retain(|id| id != request_id);
            if ids.is_empty() {
                self.session_index.remove(session_key);
            }
        }
    }

    fn remove_from_indexes(&mut self, snapshot: &PendingApproval) {
        if let Some(run_id) = snapshot.run_id.as_deref() {
            self.remove_from_run_index(run_id, &snapshot.request_id);
        }
        if snapshot.run_id.is_none() {
            self.remove_from_session_index(&snapshot.session_key, &snapshot.request_id);
        }
    }
}

/// Pending approvals shared by API streamed runs, chat adapters and the router.
#[derive(Default)]
pub struct ApprovalRegistry {
    state: Mutex<RegistryState>,
    counter: AtomicU64,
}

impl ApprovalRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn generate_id(&self, seed: &str, sequence: u64) -> String {
        let count = self.counter.fetch_add(1, Ordering::Relaxed);
        let digest = Sha256::digest(format!("{seed}:{sequence}:{count}"));
        digest
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn trim_entries(&self, state: &mut RegistryState) {
        while state.entries.len() > RETAINED_ENTRIES {
            let removable = state
                .entries
                .values()
                .find(|entry| entry.is_settled())
                .map(|entry| entry.snapshot.request_id.clone());
            let Some(id) = removable else {
                break;
            };
            state.entries.remove(&id);
        }
    }

    /// Register an API streamed run with its owning auth scope.
    pub fn register(&self, run_id: &str, owner: &Arc<str>) {
        let mut state = self.lock();
        if let Some(previous) = state.runs.insert(
            run_id.to_owned(),
            Run {
                owner: Arc::clone(owner),
                active: true,
            },
        ) {
            let _ = previous;
            if let Some(ids) = state.run_index.remove(run_id) {
                for id in ids {
                    if let Some(entry) = state.entries.get(&id).cloned()
                        && entry.settle(ApprovalSettlement::Cancelled("run restarted".to_owned()))
                    {
                        wake(&entry);
                    }
                }
            }
        }
        state.run_order.push_back(run_id.to_owned());
        while state.run_order.len() > RETAINED_RUNS {
            let Some(oldest) = state.run_order.front().cloned() else {
                break;
            };
            if state.runs.get(&oldest).is_some_and(|run| run.active) {
                break;
            }
            state.run_order.pop_front();
            state.runs.remove(&oldest);
        }
    }

    /// The run ended: its approvals are no longer answerable.
    pub fn finish(&self, run_id: &str) -> Vec<PendingApproval> {
        let mut state = self.lock();
        if let Some(run) = state.runs.get_mut(run_id) {
            run.active = false;
        } else {
            return Vec::new();
        }
        let ids = state.run_index.remove(run_id).unwrap_or_default();
        let mut retired = Vec::new();
        for id in ids {
            if let Some(entry) = state.entries.get(&id).cloned() {
                let snapshot = entry.snapshot.clone();
                if entry.settle(ApprovalSettlement::Cancelled("turn ended".to_owned())) {
                    wake(&entry);
                    retired.push(snapshot);
                }
            }
        }
        retired
    }

    pub fn owns(&self, run_id: &str, owner: &str) -> bool {
        self.lock()
            .runs
            .get(run_id)
            .is_some_and(|run| run.owner.as_ref() == owner)
    }

    /// Register one pending request for an active API run and return its request id.
    pub fn begin_run_request(
        &self,
        run_id: &str,
        request: &ApprovalRequest<'_>,
        authority: Option<ApprovalAuthority>,
    ) -> Option<String> {
        let mut state = self.lock();
        if !state.runs.get(run_id).is_some_and(|run| run.active) {
            return None;
        }
        let sequence = state.next_sequence;
        state.next_sequence = state.next_sequence.saturating_add(1);
        let request_id = self.generate_id(run_id, sequence);
        let (allow_once, allow_session, allow_permanent) = scope_flags(request.scope);
        let snapshot = PendingApproval {
            request_id: request_id.clone(),
            session_key: run_id.to_owned(),
            run_id: Some(run_id.to_owned()),
            tool_name: request.tool_name.to_owned(),
            command: request.description.to_owned(),
            description: request.description.to_owned(),
            allow_once,
            allow_session,
            allow_permanent,
            smart_denied: false,
            authority,
            platform: None,
            chat_id: None,
            thread_id: None,
            sequence,
        };
        let entry = Arc::new(Entry {
            snapshot,
            state: Mutex::new(EntryState { settlement: None }),
            notify: Notify::new(),
        });
        state.entries.insert(request_id.clone(), entry);
        state
            .run_index
            .entry(run_id.to_owned())
            .or_default()
            .push(request_id.clone());
        self.trim_entries(&mut state);
        Some(request_id)
    }

    /// Register one pending messaging approval and return its request id.
    pub fn register_pending(&self, approval: NewApproval<'_>) -> String {
        let mut state = self.lock();
        let sequence = state.next_sequence;
        state.next_sequence = state.next_sequence.saturating_add(1);
        let request_id = self.generate_id(approval.session_key, sequence);
        let snapshot = PendingApproval {
            request_id: request_id.clone(),
            session_key: approval.session_key.to_owned(),
            run_id: None,
            tool_name: approval.tool_name.to_owned(),
            command: approval.description.to_owned(),
            description: approval.description.to_owned(),
            allow_once: approval.allow_once,
            allow_session: approval.allow_session,
            allow_permanent: approval.allow_permanent,
            smart_denied: approval.smart_denied,
            authority: Some(approval.authority),
            platform: approval.source.map(|source| source.platform.clone()),
            chat_id: approval.source.map(|source| source.chat_id.clone()),
            thread_id: approval.source.and_then(|source| source.thread_id.clone()),
            sequence,
        };
        let entry = Arc::new(Entry {
            snapshot,
            state: Mutex::new(EntryState { settlement: None }),
            notify: Notify::new(),
        });
        state.entries.insert(request_id.clone(), entry);
        state
            .session_index
            .entry(approval.session_key.to_owned())
            .or_default()
            .push(request_id.clone());
        self.trim_entries(&mut state);
        request_id
    }

    /// Resolve pending approvals of an API run, gated by the run's owning auth scope.
    pub fn resolve(
        &self,
        run_id: &str,
        owner: &str,
        request_id: Option<&str>,
        resolve_all: bool,
        choice: PromptChoice,
    ) -> Resolution {
        let mut state = self.lock();
        let Some(run) = state
            .runs
            .get(run_id)
            .filter(|run| run.owner.as_ref() == owner)
        else {
            return Resolution::NotFound;
        };
        if !run.active {
            return Resolution::NotActive;
        }
        let pending = state
            .run_index
            .get(run_id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|id| {
                state
                    .entries
                    .get(id)
                    .is_some_and(|entry| !entry.is_settled())
            })
            .collect::<Vec<_>>();
        let targets: Vec<String> = if let Some(requested) = request_id {
            if !pending.iter().any(|id| id == requested) {
                return Resolution::NotPending;
            }
            vec![requested.to_owned()]
        } else if resolve_all {
            pending
        } else {
            pending.into_iter().take(1).collect()
        };
        if targets.is_empty() {
            return Resolution::NotPending;
        }
        let mut resolved = 0;
        for id in targets {
            let Some(entry) = state.entries.get(&id).cloned() else {
                continue;
            };
            state.remove_from_run_index(run_id, &id);
            if entry.settle(ApprovalSettlement::Resolved(choice)) {
                wake(&entry);
                resolved += 1;
            }
        }
        if resolved == 0 {
            Resolution::NotPending
        } else {
            Resolution::Resolved(resolved)
        }
    }

    /// Resolve the pending approvals a messaging answer selects after authorizing the actor.
    ///
    /// Only the selected entries are checked; any refusal leaves every entry pending.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_for_actor(
        &self,
        session_key: &str,
        request_id: Option<&str>,
        resolve_all: bool,
        choice: PromptChoice,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
    ) -> Result<Vec<PendingApproval>, ApprovalRefusal> {
        let mut state = self.lock();
        let pending = state
            .session_index
            .get(session_key)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|id| {
                state
                    .entries
                    .get(id)
                    .is_some_and(|entry| !entry.is_settled())
            })
            .collect::<Vec<_>>();
        let selected: Vec<String> = if let Some(requested) = request_id {
            pending.into_iter().filter(|id| id == requested).collect()
        } else if resolve_all {
            pending
        } else {
            pending.into_iter().take(1).collect()
        };
        if selected.is_empty() {
            return Ok(Vec::new());
        }
        for id in &selected {
            let Some(entry) = state.entries.get(id).cloned() else {
                continue;
            };
            entry.snapshot.check_actor(actor_id, admin_ids, admitted)?;
        }
        let mut resolved = Vec::new();
        for id in selected {
            let Some(entry) = state.entries.get(&id).cloned() else {
                continue;
            };
            let snapshot = entry.snapshot.clone();
            state.remove_from_session_index(session_key, &id);
            if entry.settle(ApprovalSettlement::Resolved(choice)) {
                wake(&entry);
                resolved.push(snapshot);
            }
        }
        Ok(resolved)
    }

    /// Resolve one exact pending approval from an adapter button after authorizing the actor.
    ///
    /// `Ok(None)` means the request is unknown, expired or already resolved; `Err` is an
    /// authorization refusal that leaves the request pending.
    pub fn resolve_request_for_actor(
        &self,
        request_id: &str,
        choice: PromptChoice,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
    ) -> Result<Option<PendingApproval>, ApprovalRefusal> {
        let mut state = self.lock();
        let Some(entry) = state.entries.get(request_id).cloned() else {
            return Ok(None);
        };
        if entry.is_settled() {
            return Ok(None);
        }
        entry.snapshot.check_actor(actor_id, admin_ids, admitted)?;
        let snapshot = entry.snapshot.clone();
        state.remove_from_indexes(&snapshot);
        if entry.settle(ApprovalSettlement::Resolved(choice)) {
            wake(&entry);
            Ok(Some(snapshot))
        } else {
            Ok(None)
        }
    }

    /// Snapshot one pending messaging approval.
    pub fn get_pending(&self, request_id: &str) -> Option<PendingApproval> {
        let state = self.lock();
        let entry = state.entries.get(request_id)?;
        (!entry.is_settled()).then(|| entry.snapshot.clone())
    }

    /// Every pending approval for a session, oldest first.
    pub fn pending_for_session(&self, session_key: &str) -> Vec<PendingApproval> {
        let state = self.lock();
        let mut entries: Vec<Arc<Entry>> = state
            .session_index
            .get(session_key)
            .into_iter()
            .flatten()
            .filter_map(|id| state.entries.get(id).cloned())
            .collect();
        entries.retain(|entry| !entry.is_settled());
        entries.sort_by_key(|entry| entry.snapshot.sequence);
        entries.iter().map(|entry| entry.snapshot.clone()).collect()
    }

    /// Every pending approval registered under a run, oldest first.
    pub fn pending_for_run(&self, run_id: &str) -> Vec<PendingApproval> {
        let state = self.lock();
        state
            .run_index
            .get(run_id)
            .into_iter()
            .flatten()
            .filter_map(|id| state.entries.get(id))
            .filter(|entry| !entry.is_settled())
            .map(|entry| entry.snapshot.clone())
            .collect()
    }

    pub fn has_pending(&self, session_key: &str) -> bool {
        !self.pending_for_session(session_key).is_empty()
    }

    pub fn pending_count(&self) -> usize {
        let state = self.lock();
        state
            .entries
            .values()
            .filter(|entry| !entry.is_settled())
            .count()
    }

    /// Mark one pending approval as timed out and wake its waiter.
    pub fn settle_timeout(&self, request_id: &str) -> bool {
        let mut state = self.lock();
        let Some(entry) = state.entries.get(request_id).cloned() else {
            return false;
        };
        if entry.is_settled() {
            return false;
        }
        let snapshot = entry.snapshot.clone();
        state.remove_from_indexes(&snapshot);
        if entry.settle(ApprovalSettlement::TimedOut) {
            wake(&entry);
            true
        } else {
            false
        }
    }

    /// Withdraw one pending approval (send failure, dropped waiter, interrupt).
    pub fn withdraw_request(&self, request_id: &str, reason: &str) -> Option<PendingApproval> {
        let mut state = self.lock();
        let entry = state.entries.get(request_id).cloned()?;
        if entry.is_settled() {
            return None;
        }
        let snapshot = entry.snapshot.clone();
        state.remove_from_indexes(&snapshot);
        if entry.settle(ApprovalSettlement::Cancelled(reason.to_owned())) {
            wake(&entry);
            Some(snapshot)
        } else {
            None
        }
    }

    /// Cancel every pending approval of a session (stop/reset/interrupt/turn end).
    pub fn clear_session(&self, session_key: &str, reason: &str) -> Vec<PendingApproval> {
        let mut state = self.lock();
        let ids = state.session_index.remove(session_key).unwrap_or_default();
        let mut retired = Vec::new();
        for id in ids {
            if let Some(entry) = state.entries.get(&id).cloned() {
                let snapshot = entry.snapshot.clone();
                if entry.settle(ApprovalSettlement::Cancelled(reason.to_owned())) {
                    wake(&entry);
                    retired.push(snapshot);
                }
            }
        }
        retired
    }

    /// Cancel every pending approval across sessions/runs (gateway shutdown).
    pub fn clear_all(&self, reason: &str) -> Vec<PendingApproval> {
        let mut state = self.lock();
        let entries: Vec<Arc<Entry>> = state.entries.values().cloned().collect();
        state.session_index.clear();
        state.run_index.clear();
        let mut retired = Vec::new();
        for entry in entries {
            if !entry.is_settled() && entry.settle(ApprovalSettlement::Cancelled(reason.to_owned()))
            {
                wake(&entry);
                retired.push(entry.snapshot.clone());
            }
        }
        retired
    }

    /// Wait for one pending approval to resolve, time out or be cancelled.
    ///
    /// Dropping this future withdraws the entry fail-closed and clears it from the queue.
    pub async fn wait_for_request(
        &self,
        request_id: &str,
        timeout: Option<Duration>,
        cancel: Option<&CancellationToken>,
    ) -> ApprovalWait {
        let Some(entry) = self.lock().entries.get(request_id).cloned() else {
            return ApprovalWait::Cancelled;
        };
        let _cleanup = WaitCleanup {
            registry: self,
            request_id,
        };
        let deadline = timeout.map(|limit| tokio::time::Instant::now() + limit);
        loop {
            if let Some(result) = entry.wait_result() {
                return result;
            }
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                self.withdraw_request(request_id, "cancelled");
                return ApprovalWait::Cancelled;
            }
            let notified = entry.notify.notified();
            tokio::pin!(notified);
            if let Some(deadline) = deadline {
                tokio::select! {
                    () = &mut notified => {}
                    () = tokio::time::sleep_until(deadline) => {
                        if let Some(result) = entry.wait_result() {
                            return result;
                        }
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            self.withdraw_request(request_id, "cancelled");
                            return ApprovalWait::Cancelled;
                        }
                        self.settle_timeout(request_id);
                        return ApprovalWait::TimedOut;
                    }
                    () = wait_cancelled(cancel) => {
                        if let Some(result) = entry.wait_result() {
                            return result;
                        }
                        self.withdraw_request(request_id, "cancelled");
                        return ApprovalWait::Cancelled;
                    }
                }
            } else if let Some(cancel) = cancel {
                tokio::select! {
                    () = &mut notified => {}
                    () = cancel.cancelled() => {
                        if let Some(result) = entry.wait_result() {
                            return result;
                        }
                        self.withdraw_request(request_id, "cancelled");
                        return ApprovalWait::Cancelled;
                    }
                }
            } else {
                notified.await;
            }
        }
    }

    fn cleanup_request(&self, request_id: &str) {
        let mut state = self.lock();
        let Some(entry) = state.entries.remove(request_id) else {
            return;
        };
        let snapshot = &entry.snapshot;
        state.remove_from_indexes(snapshot);
        if !entry.is_settled() {
            entry.settle(ApprovalSettlement::Cancelled("withdrawn".to_owned()));
        }
    }
}

fn scope_flags(scope: ApprovalScope<'_>) -> (bool, bool, bool) {
    match scope {
        ApprovalScope::Once => (true, false, false),
        ApprovalScope::Session(_) => (true, true, false),
        ApprovalScope::Permanent(_) => (true, true, true),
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
    registry: &'a ApprovalRegistry,
    request_id: &'a str,
}

impl Drop for WaitCleanup<'_> {
    fn drop(&mut self) {
        self.registry.cleanup_request(self.request_id);
    }
}

/// Releases a run's approvals when its stream ends or the client disconnects.
pub struct RunGuard {
    pub registry: Arc<ApprovalRegistry>,
    pub run_id: String,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let _ = self.registry.finish(&self.run_id);
    }
}

/// Maps an adapter button choice (`once|session|always|deny`) to the runtime choice.
pub fn prompt_choice(raw: &str) -> Option<(&'static str, PromptChoice)> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "once" | "approve" | "approved" | "allow" => Some(("once", PromptChoice::Once)),
        "session" => Some(("session", PromptChoice::Session)),
        "always" => Some(("always", PromptChoice::Always)),
        "deny" => Some(("deny", PromptChoice::Deny)),
        _ => None,
    }
}

/// `ApprovalPrompt` adapter that delivers a messaging approval card (or numbered text prompt)
/// and binds it to a live [`ApprovalRegistry`] waiter.
pub struct MessagingApprovalPrompt {
    pub registry: Arc<ApprovalRegistry>,
    pub platform: Arc<dyn Platform>,
    pub session_key: String,
    pub source: SessionSource,
    pub authority: ApprovalAuthority,
    pub timeout: Duration,
    pub cancel: CancellationToken,
}

impl MessagingApprovalPrompt {
    fn metadata(&self) -> Option<Value> {
        self.source
            .thread_id
            .as_ref()
            .map(|thread| serde_json::json!({"thread_id": thread}))
    }
}

struct PendingGuard {
    registry: Arc<ApprovalRegistry>,
    request_id: String,
    platform: Arc<dyn Platform>,
    card_delivered: bool,
    completed: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let _ = self
            .registry
            .withdraw_request(&self.request_id, "interrupted");
        if self.card_delivered {
            let platform = Arc::clone(&self.platform);
            let request_id = self.request_id.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    platform
                        .retire_approval_card(&request_id, APPROVAL_CANCELLED_NOTICE)
                        .await;
                });
            }
        }
    }
}

#[async_trait]
impl ApprovalPrompt for MessagingApprovalPrompt {
    fn manages_timeout(&self) -> bool {
        true
    }

    async fn ask(&self, _session: &SessionId, request: &ApprovalRequest<'_>) -> PromptChoice {
        if self.cancel.is_cancelled() {
            return PromptChoice::Deny;
        }
        let (allow_once, allow_session, allow_permanent) = scope_flags(request.scope);
        let request_id = self.registry.register_pending(NewApproval {
            session_key: &self.session_key,
            tool_name: request.tool_name,
            description: request.description,
            allow_once,
            allow_session,
            allow_permanent,
            smart_denied: false,
            authority: self.authority.clone(),
            source: Some(&self.source),
        });
        let card = ApprovalCard {
            request_id: request_id.clone(),
            session_key: self.session_key.clone(),
            command: request.description.to_owned(),
            description: Some(request.description.to_owned()),
            allow_once,
            allow_session,
            allow_permanent,
            smart_denied: false,
            timeout: self.timeout,
        };
        let metadata = self.metadata();
        let mut guard = PendingGuard {
            registry: Arc::clone(&self.registry),
            request_id: request_id.clone(),
            platform: Arc::clone(&self.platform),
            card_delivered: false,
            completed: false,
        };
        let mut card_mode = self.platform.renders_approval_buttons();
        let mut result = self
            .platform
            .send_approval(&self.source.chat_id, &card, metadata.as_ref())
            .await;
        if !result.success && card_mode && result.error_kind != Some(SendErrorKind::Forbidden) {
            // A native card that failed definitively falls back once to the typed text prompt;
            // a refused destination is never re-sent as text.
            card_mode = false;
            let text = format_approval_prompt(
                &card.command,
                card.description.as_deref(),
                allow_once,
                allow_session,
                allow_permanent,
                card.smart_denied,
                self.timeout,
            );
            result = self
                .platform
                .send(&self.source.chat_id, &text, None, metadata.as_ref())
                .await;
        }
        if !result.success {
            return PromptChoice::Unavailable;
        }
        guard.card_delivered = card_mode;
        match self
            .registry
            .wait_for_request(&request_id, Some(self.timeout), Some(&self.cancel))
            .await
        {
            ApprovalWait::Resolved(choice) => {
                guard.completed = true;
                choice
            }
            ApprovalWait::TimedOut => {
                guard.completed = true;
                let notice = approval_timeout_notice(self.timeout);
                if card_mode {
                    self.platform
                        .retire_approval_card(&request_id, &notice)
                        .await;
                } else {
                    let _ = self
                        .platform
                        .send(&self.source.chat_id, &notice, None, metadata.as_ref())
                        .await;
                }
                PromptChoice::TimedOut
            }
            ApprovalWait::Cancelled => {
                guard.completed = true;
                if card_mode {
                    self.platform
                        .retire_approval_card(&request_id, APPROVAL_CANCELLED_NOTICE)
                        .await;
                }
                PromptChoice::Deny
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{PlatformCapabilities, SendResult};
    use hermes_runtime::approval::SessionApprovals;
    use std::sync::Mutex as StdMutex;

    fn authority(requester: &str, approvers: &[&str]) -> ApprovalAuthority {
        ApprovalAuthority {
            requester_id: requester.to_owned(),
            requester_name: format!("user-{requester}"),
            chat_type: "group".to_owned(),
            approvers: approvers.iter().map(|value| (*value).to_owned()).collect(),
        }
    }

    fn source() -> SessionSource {
        let mut source = SessionSource::new(PlatformId::new("telegram"), "42");
        source.user_id = Some("1".to_owned());
        source.user_name = Some("owner".to_owned());
        source.thread_id = Some("topic-7".to_owned());
        source
    }

    fn request(scope: ApprovalScope<'_>) -> ApprovalRequest<'_> {
        ApprovalRequest {
            tool_name: "terminal",
            description: "Run a flagged command",
            scope,
        }
    }

    struct FakePlatform {
        buttons: bool,
        cards: StdMutex<Vec<ApprovalCard>>,
        sent: StdMutex<Vec<String>>,
        retired: StdMutex<Vec<(String, String)>>,
        card_sent: Notify,
        retired_notify: Notify,
    }

    impl FakePlatform {
        fn new(buttons: bool) -> Self {
            Self {
                buttons,
                cards: StdMutex::default(),
                sent: StdMutex::default(),
                retired: StdMutex::default(),
                card_sent: Notify::new(),
                retired_notify: Notify::new(),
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
        fn renders_approval_buttons(&self) -> bool {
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
            self.sent.lock().unwrap().push(content.to_owned());
            SendResult::ok(Some("m-1".into()))
        }
        async fn send_approval(
            &self,
            _chat_id: &str,
            card: &ApprovalCard,
            _metadata: Option<&Value>,
        ) -> SendResult {
            self.cards.lock().unwrap().push(card.clone());
            self.card_sent.notify_one();
            SendResult::ok(Some("m-1".into()))
        }
        async fn retire_approval_card(&self, request_id: &str, notice: &str) {
            self.retired
                .lock()
                .unwrap()
                .push((request_id.to_owned(), notice.to_owned()));
            self.retired_notify.notify_one();
        }
    }

    struct EagerPlatform {
        sent: StdMutex<Vec<String>>,
    }

    #[async_trait]
    impl Platform for EagerPlatform {
        fn id(&self) -> PlatformId {
            PlatformId::new("telegram")
        }
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities::default()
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
            self.sent.lock().unwrap().push(content.to_owned());
            SendResult::ok(Some("m-2".into()))
        }
    }

    #[test]
    fn authority_allows_wildcard_requester_approver_and_admin() {
        let open = authority("1", &["*"]);
        assert!(open.may_answer("9", &[], true));
        assert!(!open.may_answer("9", &[], false));
        assert!(open.may_answer("1", &[], false));

        let narrowed = authority("1", &["2"]);
        assert!(narrowed.may_answer("1", &[], true));
        assert!(narrowed.may_answer("2", &[], true));
        assert!(narrowed.may_answer("3", &["3".to_owned()], true));
        let refusal = narrowed.check("9", &[], true).unwrap_err();
        assert_eq!(refusal.requester(), Some("user-1"));
        assert_eq!(refusal.text(), "Only user-1 can answer this approval.");

        let empty = ApprovalAuthority {
            requester_id: String::new(),
            requester_name: String::new(),
            chat_type: "group".to_owned(),
            approvers: vec![],
        };
        assert!(!empty.may_answer("2", &[], true));
        let refusal = empty.check("2", &[], true).unwrap_err();
        assert!(refusal.admins_only());
        assert_eq!(refusal.text(), ADMINS_ONLY_REFUSAL);
        assert!(!ApprovalAuthority::default().may_answer("1", &[], false));
    }

    #[test]
    fn authority_for_source_reads_profile_approvers_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "approvals:\n  approvers: [\"2\", \"3\"]\n  timeout: 45\n",
        )
        .unwrap();
        let resolved = authority_for_source(dir.path(), &source());
        assert_eq!(resolved.requester_id, "1");
        assert_eq!(resolved.requester_name, "owner");
        assert_eq!(resolved.approvers, vec!["2".to_owned(), "3".to_owned()]);
        assert!(resolved.may_answer("2", &[], true));
        assert!(!resolved.may_answer("9", &[], true));
        assert_eq!(
            approval_timeout_for_profile(dir.path()),
            Duration::from_secs(45)
        );
        let other = tempfile::tempdir().unwrap();
        assert_eq!(
            authority_for_source(other.path(), &source()).approvers,
            vec!["*".to_owned()]
        );
        assert_eq!(
            approval_timeout_for_profile(other.path()),
            Duration::from_secs(300)
        );
    }

    #[test]
    fn format_window_and_fallback_prompt_match_upstream_wording() {
        assert_eq!(
            format_approval_window(Duration::from_secs(300)),
            "5 minutes"
        );
        assert_eq!(format_approval_window(Duration::from_secs(60)), "1 minute");
        assert_eq!(
            format_approval_window(Duration::from_secs(15)),
            "15 seconds"
        );
        assert!(approval_timeout_notice(Duration::from_secs(300)).contains("5 minutes"));
        assert!(approval_timeout_notice(Duration::from_secs(300)).contains("NOT run"));
        let text = format_approval_prompt(
            "rm -rf build",
            Some("recursive delete"),
            true,
            true,
            true,
            false,
            Duration::from_secs(120),
        );
        assert!(text.contains("rm -rf build"));
        assert!(text.contains("recursive delete"));
        assert!(text.contains("/approve session"));
        assert!(text.contains("/approve always"));
        assert!(text.contains("/deny"));
        assert!(text.contains("2 minutes"));
    }

    #[test]
    fn registry_resolves_selected_pending_with_authority_and_first_writer() {
        let registry = ApprovalRegistry::default();
        let first = registry.register_pending(NewApproval {
            session_key: "sk",
            tool_name: "terminal",
            description: "one",
            allow_once: true,
            allow_session: true,
            allow_permanent: true,
            smart_denied: false,
            authority: authority("1", &["2"]),
            source: Some(&source()),
        });
        let second = registry.register_pending(NewApproval {
            session_key: "sk",
            tool_name: "terminal",
            description: "two",
            allow_once: true,
            allow_session: false,
            allow_permanent: false,
            smart_denied: false,
            authority: authority("1", &["2"]),
            source: Some(&source()),
        });
        assert_eq!(registry.pending_for_session("sk").len(), 2);

        // Another chat member is refused and every selected entry stays pending.
        let refusal = registry
            .resolve_for_actor("sk", None, false, PromptChoice::Once, "9", &[], true)
            .unwrap_err();
        assert_eq!(refusal.text(), "Only user-1 can answer this approval.");
        assert_eq!(registry.pending_for_session("sk").len(), 2);

        // Named approver resolves only the requested entry.
        let resolved = registry
            .resolve_for_actor(
                "sk",
                Some(&second),
                true,
                PromptChoice::Session,
                "2",
                &[],
                true,
            )
            .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].request_id, second);
        assert!(registry.get_pending(&second).is_none());
        assert!(registry.get_pending(&first).is_some());
        // Late duplicate answer resolves nothing.
        assert!(
            registry
                .resolve_request_for_actor(&second, PromptChoice::Deny, "1", &[], true)
                .unwrap()
                .is_none()
        );
        // Refused button click leaves the entry pending.
        assert!(
            registry
                .resolve_request_for_actor(&first, PromptChoice::Once, "9", &[], true)
                .is_err()
        );
        assert!(registry.get_pending(&first).is_some());
        let resolved = registry
            .resolve_request_for_actor(&first, PromptChoice::Always, "1", &[], true)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.request_id, first);
        assert!(!registry.has_pending("sk"));
    }

    #[test]
    fn registry_resolve_all_and_clear_session_cancel_in_fifo_order() {
        let registry = ApprovalRegistry::default();
        let mut ids = Vec::new();
        for (index, text) in ["one", "two", "three"].into_iter().enumerate() {
            ids.push(registry.register_pending(NewApproval {
                session_key: "sk",
                tool_name: "terminal",
                description: text,
                allow_once: true,
                allow_session: true,
                allow_permanent: true,
                smart_denied: false,
                authority: authority("1", &["*"]),
                source: Some(&source()),
            }));
            let _ = index;
        }
        let resolved = registry
            .resolve_for_actor("sk", None, true, PromptChoice::Once, "9", &[], true)
            .unwrap();
        assert_eq!(resolved.len(), 3);
        assert_eq!(
            resolved
                .iter()
                .map(|entry| entry.request_id.clone())
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(registry.pending_count(), 0);

        let fresh = registry.register_pending(NewApproval {
            session_key: "sk",
            tool_name: "terminal",
            description: "fresh",
            allow_once: true,
            allow_session: true,
            allow_permanent: true,
            smart_denied: false,
            authority: authority("1", &["*"]),
            source: Some(&source()),
        });
        let cancelled = registry.clear_session("sk", "stopped");
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].request_id, fresh);
        assert!(registry.pending_for_session("sk").is_empty());
    }

    #[tokio::test]
    async fn wait_resolves_and_timeout_is_deterministic_with_fake_clock() {
        let registry = Arc::new(ApprovalRegistry::default());
        let request_id = registry.register_pending(NewApproval {
            session_key: "sk",
            tool_name: "terminal",
            description: "run",
            allow_once: true,
            allow_session: true,
            allow_permanent: true,
            smart_denied: false,
            authority: authority("1", &["*"]),
            source: Some(&source()),
        });
        let waiter = {
            let registry = Arc::clone(&registry);
            let request_id = request_id.clone();
            tokio::spawn(async move {
                registry
                    .wait_for_request(&request_id, Some(Duration::from_secs(90)), None)
                    .await
            })
        };
        tokio::task::yield_now().await;
        assert!(
            registry
                .resolve_request_for_actor(&request_id, PromptChoice::Once, "1", &[], true)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            waiter.await.unwrap(),
            ApprovalWait::Resolved(PromptChoice::Once)
        );
        assert!(registry.get_pending(&request_id).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn wait_timeout_and_cancel_with_fake_clock() {
        let registry = Arc::new(ApprovalRegistry::default());
        let request_id = registry.register_pending(NewApproval {
            session_key: "sk",
            tool_name: "terminal",
            description: "run",
            allow_once: true,
            allow_session: false,
            allow_permanent: false,
            smart_denied: false,
            authority: authority("1", &["*"]),
            source: Some(&source()),
        });
        let waiter = {
            let registry = Arc::clone(&registry);
            let request_id = request_id.clone();
            tokio::spawn(async move {
                registry
                    .wait_for_request(&request_id, Some(Duration::from_secs(30)), None)
                    .await
            })
        };
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(29)).await;
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(waiter.await.unwrap(), ApprovalWait::TimedOut);
        assert!(registry.get_pending(&request_id).is_none());

        let request_id = registry.register_pending(NewApproval {
            session_key: "sk",
            tool_name: "terminal",
            description: "cancel",
            allow_once: true,
            allow_session: false,
            allow_permanent: false,
            smart_denied: false,
            authority: authority("1", &["*"]),
            source: Some(&source()),
        });
        let cancel = CancellationToken::new();
        let waiter = {
            let registry = Arc::clone(&registry);
            let request_id = request_id.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                registry
                    .wait_for_request(&request_id, Some(Duration::from_secs(30)), Some(&cancel))
                    .await
            })
        };
        tokio::task::yield_now().await;
        cancel.cancel();
        assert_eq!(waiter.await.unwrap(), ApprovalWait::Cancelled);
        assert!(registry.get_pending(&request_id).is_none());
    }

    #[tokio::test]
    async fn messaging_prompt_delivers_card_and_resolves_with_actor_authority() {
        let registry = Arc::new(ApprovalRegistry::default());
        let platform = Arc::new(FakePlatform::new(true));
        let platform_dyn: Arc<dyn Platform> = platform.clone();
        let prompt = Arc::new(MessagingApprovalPrompt {
            registry: Arc::clone(&registry),
            platform: platform_dyn,
            session_key: "sk".into(),
            source: source(),
            authority: authority("1", &["2"]),
            timeout: Duration::from_secs(90),
            cancel: CancellationToken::new(),
        });
        let task = {
            let prompt = Arc::clone(&prompt);
            tokio::spawn(async move {
                prompt
                    .ask(
                        &SessionId::new_interactive(),
                        &request(ApprovalScope::Permanent("recursive delete")),
                    )
                    .await
            })
        };
        platform.card_sent.notified().await;
        let pending = registry.pending_for_session("sk").pop().unwrap();
        assert_eq!(
            pending.request_id,
            platform.cards.lock().unwrap()[0].request_id
        );
        assert!(pending.allow_session && pending.allow_permanent);
        // Wrong actor cannot resolve; prompt stays live.
        assert!(
            registry
                .resolve_request_for_actor(&pending.request_id, PromptChoice::Once, "9", &[], true)
                .is_err()
        );
        assert!(
            registry
                .resolve_request_for_actor(
                    &pending.request_id,
                    PromptChoice::Session,
                    "2",
                    &[],
                    true
                )
                .unwrap()
                .is_some()
        );
        assert_eq!(task.await.unwrap(), PromptChoice::Session);
        assert!(platform.retired.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn messaging_prompt_timeout_retires_card() {
        let registry = Arc::new(ApprovalRegistry::default());
        let platform = Arc::new(FakePlatform::new(true));
        let platform_dyn: Arc<dyn Platform> = platform.clone();
        let prompt = Arc::new(MessagingApprovalPrompt {
            registry: Arc::clone(&registry),
            platform: platform_dyn,
            session_key: "sk".into(),
            source: source(),
            authority: authority("1", &["*"]),
            timeout: Duration::from_secs(300),
            cancel: CancellationToken::new(),
        });
        let task = {
            let prompt = Arc::clone(&prompt);
            tokio::spawn(async move {
                prompt
                    .ask(
                        &SessionId::new_interactive(),
                        &request(ApprovalScope::Permanent("rule")),
                    )
                    .await
            })
        };
        platform.card_sent.notified().await;
        tokio::time::advance(Duration::from_secs(300)).await;
        assert_eq!(task.await.unwrap(), PromptChoice::TimedOut);
        let retired = platform.retired.lock().unwrap().clone();
        assert_eq!(retired.len(), 1);
        assert!(retired[0].1.contains("5 minutes"));
        assert!(retired[0].1.contains("NOT run"));
        assert!(registry.pending_for_session("sk").is_empty());
    }

    #[tokio::test]
    async fn messaging_prompt_cancel_retires_card_and_text_fallback_works() {
        let registry = Arc::new(ApprovalRegistry::default());
        let platform = Arc::new(FakePlatform::new(true));
        let platform_dyn: Arc<dyn Platform> = platform.clone();
        let cancel = CancellationToken::new();
        let prompt = Arc::new(MessagingApprovalPrompt {
            registry: Arc::clone(&registry),
            platform: platform_dyn,
            session_key: "sk".into(),
            source: source(),
            authority: authority("1", &["*"]),
            timeout: Duration::from_secs(90),
            cancel: cancel.clone(),
        });
        let task = {
            let prompt = Arc::clone(&prompt);
            tokio::spawn(async move {
                prompt
                    .ask(
                        &SessionId::new_interactive(),
                        &request(ApprovalScope::Session("rule")),
                    )
                    .await
            })
        };
        platform.card_sent.notified().await;
        cancel.cancel();
        assert_eq!(task.await.unwrap(), PromptChoice::Deny);
        let retired = platform.retired.lock().unwrap().clone();
        assert_eq!(retired.len(), 1);
        assert_eq!(retired[0].1, APPROVAL_CANCELLED_NOTICE);

        // A platform without approval buttons uses the typed text fallback and resolves via text.
        let text_registry = Arc::new(ApprovalRegistry::default());
        let text_platform = Arc::new(EagerPlatform {
            sent: StdMutex::default(),
        });
        let text_platform_dyn: Arc<dyn Platform> = text_platform.clone();
        let text_prompt = Arc::new(MessagingApprovalPrompt {
            registry: Arc::clone(&text_registry),
            platform: text_platform_dyn,
            session_key: "sk2".into(),
            source: source(),
            authority: authority("1", &["*"]),
            timeout: Duration::from_secs(90),
            cancel: CancellationToken::new(),
        });
        let task = {
            let prompt = Arc::clone(&text_prompt);
            tokio::spawn(async move {
                prompt
                    .ask(
                        &SessionId::new_interactive(),
                        &request(ApprovalScope::Session("rule")),
                    )
                    .await
            })
        };
        let pending = loop {
            if let Some(pending) = text_registry.pending_for_session("sk2").pop() {
                break pending;
            }
            tokio::task::yield_now().await;
        };
        assert!(text_platform.sent.lock().unwrap()[0].contains("/approve session"));
        text_registry
            .resolve_request_for_actor(&pending.request_id, PromptChoice::Once, "1", &[], true)
            .unwrap();
        assert_eq!(task.await.unwrap(), PromptChoice::Once);
    }

    #[tokio::test]
    async fn messaging_prompt_fails_closed_when_delivery_is_refused() {
        let registry = Arc::new(ApprovalRegistry::default());
        struct RefusedPlatform;
        #[async_trait]
        impl Platform for RefusedPlatform {
            fn id(&self) -> PlatformId {
                PlatformId::new("fake")
            }
            fn capabilities(&self) -> PlatformCapabilities {
                PlatformCapabilities::default()
            }
            fn renders_approval_buttons(&self) -> bool {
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
                SendResult::ok(Some("fallback".into()))
            }
            async fn send_approval(
                &self,
                _: &str,
                _: &ApprovalCard,
                _: Option<&Value>,
            ) -> SendResult {
                SendResult::failed("forbidden", SendErrorKind::Forbidden)
            }
        }
        let prompt = Arc::new(MessagingApprovalPrompt {
            registry: Arc::clone(&registry),
            platform: Arc::new(RefusedPlatform),
            session_key: "sk".into(),
            source: source(),
            authority: authority("1", &["*"]),
            timeout: Duration::from_secs(90),
            cancel: CancellationToken::new(),
        });
        assert_eq!(
            prompt
                .ask(&SessionId::new_interactive(), &request(ApprovalScope::Once))
                .await,
            PromptChoice::Unavailable
        );
        assert!(registry.pending_for_session("sk").is_empty());
    }

    #[tokio::test]
    async fn session_approvals_binds_messaging_prompt_and_grants_answers() {
        let registry = Arc::new(ApprovalRegistry::default());
        let platform = Arc::new(FakePlatform::new(true));
        let platform_dyn: Arc<dyn Platform> = platform.clone();
        let prompt = Arc::new(MessagingApprovalPrompt {
            registry: Arc::clone(&registry),
            platform: platform_dyn,
            session_key: "sk".into(),
            source: source(),
            authority: authority("1", &["*"]),
            timeout: Duration::from_secs(90),
            cancel: CancellationToken::new(),
        });
        let session = SessionId::new_interactive();
        let approvals = SessionApprovals::new(session.clone(), Duration::from_secs(1));
        let task = {
            let approvals = Arc::new(approvals);
            let prompt = Arc::clone(&prompt);
            let session = session.clone();
            tokio::spawn(async move {
                approvals
                    .decide(
                        &session,
                        &ApprovalRequest {
                            tool_name: "terminal",
                            description: "Run a flagged command",
                            scope: ApprovalScope::Permanent("rule"),
                        },
                        Some(prompt.as_ref()),
                    )
                    .await
            })
        };
        platform.card_sent.notified().await;
        let pending = loop {
            if let Some(pending) = registry.pending_for_session("sk").pop() {
                break pending;
            }
            tokio::task::yield_now().await;
        };
        registry
            .resolve_request_for_actor(&pending.request_id, PromptChoice::Session, "1", &[], true)
            .unwrap();
        assert_eq!(
            task.await.unwrap(),
            hermes_runtime::ApprovalDecision::Approved
        );
    }
}
