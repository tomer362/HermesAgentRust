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
use hermes_sqlite::{
    ApprovalQueueStatus, NewPendingApproval, PendingApprovalRecord, SqliteApprovalQueue,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::platform::{Platform, PlatformId, SendErrorKind, SessionSource};
use crate::prompt_hooks::{PromptHookObserver, PromptOpened, PromptSettled};
use hermes_tools::prompt_hooks::approval_choice_outcome;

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
    /// `approvals.approvers_only`: a requester (including a peer bot) is not implicitly an
    /// approver; only listed approvers/admins answer approvals, while any admitted sender may deny.
    pub approvers_only: bool,
    /// Slash-access admins for the approval's chat scope (`allow_admin_from` /
    /// `group_allow_admin_from`), resolved from the platform config.
    pub admin_ids: Vec<String>,
    /// Non-admin commands allowed by `user_allowed_commands` / `group_user_allowed_commands`.
    pub allowed_commands: Vec<String>,
    /// Whether the chat scope has a configured admin list (slash gating active).
    pub slash_gated: bool,
}

impl Default for ApprovalAuthority {
    fn default() -> Self {
        Self {
            requester_id: String::new(),
            requester_name: String::new(),
            chat_type: String::new(),
            approvers: vec!["*".to_owned()],
            approvers_only: false,
            admin_ids: Vec::new(),
            allowed_commands: Vec::new(),
            slash_gated: false,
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
            ..Self::default()
        }
    }

    fn all_admins<'a>(&'a self, admin_ids: &'a [String]) -> Vec<&'a str> {
        self.admin_ids
            .iter()
            .chain(admin_ids.iter())
            .map(String::as_str)
            .collect()
    }

    fn actor_can_run(&self, actor: &str, admin_ids: &[String], command: &str) -> bool {
        if self.slash_gated {
            if self
                .all_admins(admin_ids)
                .iter()
                .any(|admin| !admin.is_empty() && *admin == actor)
            {
                return true;
            }
            return self.allowed_commands.iter().any(|allowed| {
                let allowed = allowed.trim();
                allowed == command
                    || (command == "deny" && allowed == "approve")
                    || matches!(command, "help" | "whoami")
            });
        }
        true
    }

    /// Upstream `approval_commands(choice)`: the slash commands an answer represents.
    fn commands_for_choice(choice: Option<PromptChoice>) -> &'static [&'static str] {
        match choice {
            Some(PromptChoice::Deny) => &["deny"],
            Some(_) => &["approve"],
            None => &["approve", "deny"],
        }
    }

    fn check_commands(
        &self,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
        commands: &[&str],
    ) -> Result<(), ApprovalRefusal> {
        let actor = actor_id.trim();
        let wildcard = self.approvers.iter().any(|approver| approver == "*");
        let listed = |id: &str| {
            self.approvers
                .iter()
                .any(|approver| approver != "*" && approver == id)
        };
        let admin = |id: &str| !id.is_empty() && self.all_admins(admin_ids).contains(&id);
        let requester = self.requester_id.trim();
        if self.approvers_only && !commands.is_empty() {
            // A requester (including a peer bot) is not implicitly an approver. A wildcard is
            // not an explicit approver list. Any admitted sender may deny; an unadmitted sender
            // needs a listed approver or admin even to deny.
            if commands == ["deny"] && admitted {
                return if actor.is_empty() {
                    Err(ApprovalRefusal::admins_only_refusal())
                } else {
                    Ok(())
                };
            }
            if !actor.is_empty() && !wildcard && (listed(actor) || admin(actor)) {
                return Ok(());
            }
            return Err(ApprovalRefusal::admins_only_refusal());
        }
        if wildcard {
            if !commands.is_empty() {
                let allowed = commands
                    .iter()
                    .any(|command| self.actor_can_run(actor, admin_ids, command));
                if !allowed {
                    return Err(ApprovalRefusal::admin_only(commands[0]));
                }
            }
            if admitted {
                return Ok(());
            }
        }
        if !actor.is_empty() && (actor == requester || listed(actor) || admin(actor)) {
            return Ok(());
        }
        if !self.requester_name.trim().is_empty() {
            Err(ApprovalRefusal::requester_refusal(
                self.requester_name.trim().to_owned(),
            ))
        } else if !requester.is_empty() {
            Err(ApprovalRefusal::requester_refusal(requester.to_owned()))
        } else {
            Err(ApprovalRefusal::admins_only_refusal())
        }
    }

    /// Whether `actor_id` may answer this approval for an unknown choice (`/approve` or `/deny`);
    /// `Err` names who may answer instead.
    pub fn check(
        &self,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
    ) -> Result<(), ApprovalRefusal> {
        self.check_commands(actor_id, admin_ids, admitted, &["approve", "deny"])
    }

    /// Whether `actor_id` may answer the exact choice a button/command resolves.
    pub fn check_for_choice(
        &self,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
        choice: PromptChoice,
    ) -> Result<(), ApprovalRefusal> {
        self.check_commands(
            actor_id,
            admin_ids,
            admitted,
            Self::commands_for_choice(Some(choice)),
        )
    }

    pub fn may_answer(&self, actor_id: &str, admin_ids: &[String], admitted: bool) -> bool {
        self.check(actor_id, admin_ids, admitted).is_ok()
    }

    /// Whether `actor_id` may use a picker card opened under this authority (upstream
    /// `picker_refusal`: the opener, a listed approver, or a chat-scope admin; wildcard allows any
    /// admitted sender, and `approvers_only` does not apply because pickers run no command).
    pub fn check_picker(&self, actor_id: &str) -> Result<(), ApprovalRefusal> {
        if self.approvers.iter().any(|approver| approver == "*") {
            return Ok(());
        }
        let actor = actor_id.trim();
        let requester = self.requester_id.trim();
        let listed = |id: &str| {
            !id.is_empty()
                && self
                    .approvers
                    .iter()
                    .any(|approver| approver != "*" && approver == id)
        };
        let admin = !actor.is_empty()
            && self
                .admin_ids
                .iter()
                .any(|id| !id.is_empty() && id == actor);
        if !actor.is_empty() && (actor == requester || listed(actor) || admin) {
            return Ok(());
        }
        if !self.requester_name.trim().is_empty() {
            Err(ApprovalRefusal::requester_refusal(
                self.requester_name.trim().to_owned(),
            ))
        } else if !requester.is_empty() {
            Err(ApprovalRefusal::requester_refusal(requester.to_owned()))
        } else {
            Err(ApprovalRefusal::admins_only_refusal())
        }
    }

    /// Whether `actor_id` may resolve a pending slash confirmation under this authority; the
    /// confirmed command is checked as the slash-access floor (upstream `slash_confirm_refusal`).
    pub fn check_slash_command(
        &self,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
        command: &str,
    ) -> Result<(), ApprovalRefusal> {
        self.check_commands(actor_id, admin_ids, admitted, &[command])
    }

    /// Whether this approval was raised under `approvals.approvers_only` (adapters use it to
    /// refuse silently in peer-bot rooms).
    pub fn is_list_only(&self) -> bool {
        self.approvers_only
    }
}

/// Refusal returned when an actor may not answer a pending approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRefusal {
    requester: Option<String>,
    admins_only: bool,
    admin_only_command: Option<String>,
}

impl ApprovalRefusal {
    fn requester_refusal(name: String) -> Self {
        Self {
            requester: Some(name),
            admins_only: false,
            admin_only_command: None,
        }
    }

    fn admins_only_refusal() -> Self {
        Self {
            requester: None,
            admins_only: true,
            admin_only_command: None,
        }
    }

    fn admin_only(command: &str) -> Self {
        Self {
            requester: None,
            admins_only: false,
            admin_only_command: Some(command.to_owned()),
        }
    }

    pub fn requester(&self) -> Option<&str> {
        self.requester.as_deref()
    }

    pub fn admins_only(&self) -> bool {
        self.admins_only
    }

    pub fn admin_only_command(&self) -> Option<&str> {
        self.admin_only_command.as_deref()
    }

    pub fn text(&self) -> String {
        if let Some(command) = &self.admin_only_command {
            // Upstream `gateway.unauthorized.admin_only` with an empty suffix.
            return format!("⛔ /{command} is admin-only here.");
        }
        match &self.requester {
            Some(name) => format!("{NOT_REQUESTER_PREFIX}{name}{NOT_REQUESTER_SUFFIX}"),
            None => ADMINS_ONLY_REFUSAL.to_owned(),
        }
    }
}

/// Authority for a messaging turn from the profile's `approvals.approvers`,
/// `approvals.approvers_only` and the platform's slash-access admin policy.
pub fn authority_for_source(profile_root: &Path, source: &SessionSource) -> ApprovalAuthority {
    let authority = crate::clarify::authority_for_source(profile_root, source);
    let mut resolved = ApprovalAuthority {
        requester_id: authority.requester_id,
        requester_name: authority.requester_name,
        chat_type: authority.chat_type,
        approvers: authority.approvers,
        ..ApprovalAuthority::default()
    };
    if let Some(config) = hermes_config::profile_config::read_config(profile_root)
        .ok()
        .and_then(|raw| hermes_config::document::merged_config(&raw).ok())
        && let Ok(Some(value)) =
            hermes_config::document::get_path(&config, "approvals.approvers_only")
    {
        resolved.approvers_only = match value {
            Value::Bool(flag) => *flag,
            Value::String(text) => matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "on"
            ),
            Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
            _ => false,
        };
    }
    if let Ok(settings) = crate::settings::GatewaySettings::load(profile_root, &|_| None)
        && let Some(platform) = settings.platform(source.platform.as_str())
    {
        let dm = source.chat_type == crate::platform::ChatType::Dm;
        let id_key = if dm {
            "allow_admin_from"
        } else {
            "group_allow_admin_from"
        };
        let cmd_key = if dm {
            "user_allowed_commands"
        } else {
            "group_user_allowed_commands"
        };
        resolved.admin_ids = parse_id_list(platform.extra.get(id_key));
        let mut commands = parse_command_list(platform.extra.get(cmd_key));
        if dm && commands.is_empty() {
            commands = parse_command_list(platform.extra.get("group_user_allowed_commands"));
        }
        resolved.slash_gated = !resolved.admin_ids.is_empty();
        if commands.iter().any(|command| command == "approve")
            && !commands.iter().any(|command| command == "deny")
        {
            commands.push("deny".to_owned());
        }
        resolved.allowed_commands = commands;
    }
    resolved
}

fn parse_id_list(value: Option<&Value>) -> Vec<String> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.trim().to_owned()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .filter(|item| !item.is_empty())
            .collect(),
        Some(Value::String(text)) => text
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(Value::Number(number)) => vec![number.to_string()],
        Some(_) => Vec::new(),
    }
}

fn parse_command_list(value: Option<&Value>) -> Vec<String> {
    let normalize = |raw: &str| {
        let command = raw.trim().trim_start_matches('/').to_ascii_lowercase();
        let command = command.replace('_', "-");
        match command.as_str() {
            "subgoal" => "goal-add".to_owned(),
            "codex-runtime" => "model-runtime".to_owned(),
            "egress" => "status-egress".to_owned(),
            "commands" => "help-pages".to_owned(),
            "topup" => "billing".to_owned(),
            _ => command,
        }
    };
    let list: Vec<String> = match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(normalize)
            .collect(),
        Some(Value::String(text)) => text.split(',').map(normalize).collect(),
        _ => Vec::new(),
    };
    list.into_iter()
        .filter(|item| !item.is_empty())
        .fold(Vec::new(), |mut acc, item| {
            if !acc.contains(&item) {
                acc.push(item);
            }
            acc
        })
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
    let display_command = hermes_tools::redact::redact_approval_display(command, true, false);
    let display_description = description
        .filter(|text| !text.trim().is_empty())
        .map(|text| hermes_tools::redact::redact_approval_display(text, true, false));
    let mut text = format!("⚠️ Approval required\n\n```\n{display_command}\n```\n");
    if let Some(description) = display_description {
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
    /// Live session id for `on_session_prompt`/`on_human_input_*` observers when known.
    pub session_id: String,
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

    pub fn check_actor_for_choice(
        &self,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
        choice: PromptChoice,
    ) -> Result<(), ApprovalRefusal> {
        self.authority
            .clone()
            .unwrap_or_default()
            .check_for_choice(actor_id, admin_ids, admitted, choice)
    }

    pub fn refusal(
        &self,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
    ) -> Option<ApprovalRefusal> {
        self.check_actor(actor_id, admin_ids, admitted).err()
    }

    pub fn refusal_for_choice(
        &self,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
        choice: PromptChoice,
    ) -> Option<ApprovalRefusal> {
        self.check_actor_for_choice(actor_id, admin_ids, admitted, choice)
            .err()
    }

    pub fn is_approvers_only(&self) -> bool {
        self.authority
            .as_ref()
            .is_some_and(ApprovalAuthority::is_list_only)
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

/// Result of registering a messaging approval with identical-request coalescing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingRegistration {
    Leader(String),
    Follower { leader_id: String },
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
    /// Optional durable projection (`sessions.sqlite3`); live waits remain process-local.
    queue: Option<Arc<SqliteApprovalQueue>>,
    /// Optional observer for `on_human_input_*` / `on_session_prompt*` hooks.
    observer: Option<Arc<dyn PromptHookObserver>>,
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn choice_name(choice: PromptChoice) -> &'static str {
    match choice {
        PromptChoice::Once => "once",
        PromptChoice::Session => "session",
        PromptChoice::Always => "always",
        PromptChoice::Deny => "deny",
        PromptChoice::TimedOut => "timeout",
        PromptChoice::Unavailable => "unavailable",
    }
}

fn authority_json(authority: Option<&ApprovalAuthority>) -> String {
    let authority = authority.cloned().unwrap_or_default();
    serde_json::json!({
        "requester_id": authority.requester_id,
        "requester_name": authority.requester_name,
        "chat_type": authority.chat_type,
        "approvers": authority.approvers,
        "approvers_only": authority.approvers_only,
        "admin_ids": authority.admin_ids,
        "allowed_commands": authority.allowed_commands,
        "slash_gated": authority.slash_gated,
    })
    .to_string()
}

fn pending_identity_matches(a: &PendingApproval, b: &PendingApproval) -> bool {
    a.session_key == b.session_key
        && a.run_id.is_none()
        && b.run_id.is_none()
        && a.tool_name == b.tool_name
        && a.command == b.command
        && a.description == b.description
        && a.allow_once == b.allow_once
        && a.allow_session == b.allow_session
        && a.allow_permanent == b.allow_permanent
        && a.smart_denied == b.smart_denied
        && a.authority == b.authority
}

impl ApprovalRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach the durable pending-approval projection in `sessions.sqlite3`.
    pub fn with_queue(queue: Arc<SqliteApprovalQueue>) -> Self {
        Self {
            queue: Some(queue),
            ..Self::default()
        }
    }

    /// Attach the prompt observer that fires `on_human_input_*` and `on_session_prompt*`.
    #[must_use]
    pub fn with_prompt_observer(mut self, observer: Arc<dyn PromptHookObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    fn approval_params(snapshot: &PendingApproval) -> Value {
        serde_json::json!({
            "event": "approval.request",
            "type": "approval.request",
            "request_id": snapshot.request_id,
            "prompt_id": snapshot.request_id,
            "session_key": snapshot.session_key,
            "run_id": snapshot.run_id,
            "tool_name": snapshot.tool_name,
            "command": snapshot.command,
            "description": snapshot.description,
            "pattern_keys": [snapshot.tool_name],
            "allow_once": snapshot.allow_once,
            "allow_session": snapshot.allow_session,
            "allow_permanent": snapshot.allow_permanent,
            "smart_denied": snapshot.smart_denied,
        })
    }

    fn observer_platform(snapshot: &PendingApproval) -> String {
        snapshot
            .platform
            .as_ref()
            .map_or_else(|| "gateway".to_owned(), ToString::to_string)
    }

    fn notify_opened(&self, snapshot: &PendingApproval) {
        let Some(observer) = self.observer.as_ref() else {
            return;
        };
        observer.opened(PromptOpened {
            kind: "approval",
            prompt_id: snapshot.request_id.clone(),
            session_id: snapshot.session_id.clone(),
            session_key: snapshot.session_key.clone(),
            platform: Self::observer_platform(snapshot),
            prompt: snapshot.command.clone(),
            params: Self::approval_params(snapshot),
        });
    }

    fn notify_settled(&self, snapshot: &PendingApproval, outcome: &'static str) {
        let Some(observer) = self.observer.as_ref() else {
            return;
        };
        observer.settled(PromptSettled {
            kind: "approval",
            prompt_id: snapshot.request_id.clone(),
            session_id: snapshot.session_id.clone(),
            session_key: snapshot.session_key.clone(),
            platform: Self::observer_platform(snapshot),
            prompt: snapshot.command.clone(),
            outcome,
            reason: "settled",
        });
    }

    pub fn queue(&self) -> Option<&Arc<SqliteApprovalQueue>> {
        self.queue.as_ref()
    }

    /// Read projected pending rows for a session (diagnostics/restart surfaces).
    pub fn projected_pending_for_session(&self, session_key: &str) -> Vec<PendingApprovalRecord> {
        self.queue
            .as_ref()
            .and_then(|queue| queue.pending_for_session(session_key).ok())
            .unwrap_or_default()
    }

    fn persist_pending(&self, snapshot: &PendingApproval) {
        let Some(queue) = self.queue.as_ref() else {
            return;
        };
        let approval = NewPendingApproval {
            request_id: snapshot.request_id.clone(),
            session_key: snapshot.session_key.clone(),
            run_id: snapshot.run_id.clone(),
            tool_name: snapshot.tool_name.clone(),
            command: snapshot.command.clone(),
            description: snapshot.description.clone(),
            allow_once: snapshot.allow_once,
            allow_session: snapshot.allow_session,
            allow_permanent: snapshot.allow_permanent,
            smart_denied: snapshot.smart_denied,
            authority_json: authority_json(snapshot.authority.as_ref()),
            platform: snapshot.platform.as_ref().map(ToString::to_string),
            chat_id: snapshot.chat_id.clone(),
            thread_id: snapshot.thread_id.clone(),
            sequence: i64::try_from(snapshot.sequence).unwrap_or(i64::MAX),
        };
        if let Err(error) = queue.record_pending(&approval, now_secs()) {
            eprintln!("[approval] durable projection failed: {error}");
        }
    }

    fn persist_settled(
        &self,
        snapshot: &PendingApproval,
        status: ApprovalQueueStatus,
        resolution: Option<&str>,
    ) {
        let Some(queue) = self.queue.as_ref() else {
            return;
        };
        if let Err(error) = queue.settle(&snapshot.request_id, status, resolution, now_secs()) {
            eprintln!("[approval] durable settlement failed: {error}");
        }
    }

    fn persist_scope(
        &self,
        session_key: Option<&str>,
        run_id: Option<&str>,
        status: ApprovalQueueStatus,
    ) {
        let Some(queue) = self.queue.as_ref() else {
            return;
        };
        if let Err(error) = queue.settle_scope(session_key, run_id, status, now_secs()) {
            eprintln!("[approval] durable scope settlement failed: {error}");
        }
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
                        let snapshot = entry.snapshot.clone();
                        drop(state);
                        self.notify_settled(&snapshot, "cancelled");
                        state = self.lock();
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
        drop(state);
        self.persist_scope(None, Some(run_id), ApprovalQueueStatus::Cancelled);
        for snapshot in &retired {
            self.notify_settled(snapshot, "cancelled");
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
        self.begin_run_request_with_session(run_id, "", request, authority)
    }

    /// Register one pending request for an active API run with the live session id for prompt
    /// observers (`on_session_prompt` / `on_human_input_*`).
    pub fn begin_run_request_with_session(
        &self,
        run_id: &str,
        session_id: &str,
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
            session_id: session_id.to_owned(),
        };
        let entry = Arc::new(Entry {
            snapshot: snapshot.clone(),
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
        drop(state);
        self.persist_pending(&snapshot);
        self.notify_opened(&snapshot);
        Some(request_id)
    }

    fn build_snapshot(
        &self,
        state: &mut RegistryState,
        approval: &NewApproval<'_>,
    ) -> PendingApproval {
        let sequence = state.next_sequence;
        state.next_sequence = state.next_sequence.saturating_add(1);
        let request_id = self.generate_id(approval.session_key, sequence);
        PendingApproval {
            request_id,
            session_key: approval.session_key.to_owned(),
            run_id: None,
            tool_name: approval.tool_name.to_owned(),
            command: approval.description.to_owned(),
            description: approval.description.to_owned(),
            allow_once: approval.allow_once,
            allow_session: approval.allow_session,
            allow_permanent: approval.allow_permanent,
            smart_denied: approval.smart_denied,
            authority: Some(approval.authority.clone()),
            platform: approval.source.map(|source| source.platform.clone()),
            chat_id: approval.source.map(|source| source.chat_id.clone()),
            thread_id: approval.source.and_then(|source| source.thread_id.clone()),
            sequence,
            session_id: String::new(),
        }
    }

    fn insert_snapshot(&self, state: &mut RegistryState, snapshot: PendingApproval) -> String {
        let request_id = snapshot.request_id.clone();
        let entry = Arc::new(Entry {
            snapshot,
            state: Mutex::new(EntryState { settlement: None }),
            notify: Notify::new(),
        });
        state.entries.insert(request_id.clone(), entry);
        if let Some(session_key) = state
            .entries
            .get(&request_id)
            .map(|entry| entry.snapshot.session_key.clone())
        {
            state
                .session_index
                .entry(session_key)
                .or_default()
                .push(request_id.clone());
        }
        self.trim_entries(state);
        request_id
    }

    /// Register one pending messaging approval and return its request id.
    pub fn register_pending(&self, approval: NewApproval<'_>) -> String {
        let mut state = self.lock();
        let snapshot = self.build_snapshot(&mut state, &approval);
        let request_id = self.insert_snapshot(&mut state, snapshot.clone());
        drop(state);
        self.persist_pending(&snapshot);
        self.notify_opened(&snapshot);
        request_id
    }

    /// Register a messaging approval or, when an identical request with the same answerers is
    /// already pending, return the existing leader to coalesce behind (upstream
    /// `approval/gateway_wait.py` `_await_gateway_waiter` identity rules).
    pub fn register_pending_coalesced(&self, approval: NewApproval<'_>) -> PendingRegistration {
        let mut state = self.lock();
        let prospective = PendingApproval {
            request_id: String::new(),
            session_key: approval.session_key.to_owned(),
            run_id: None,
            tool_name: approval.tool_name.to_owned(),
            command: approval.description.to_owned(),
            description: approval.description.to_owned(),
            allow_once: approval.allow_once,
            allow_session: approval.allow_session,
            allow_permanent: approval.allow_permanent,
            smart_denied: approval.smart_denied,
            authority: Some(approval.authority.clone()),
            platform: approval.source.map(|source| source.platform.clone()),
            chat_id: approval.source.map(|source| source.chat_id.clone()),
            thread_id: approval.source.and_then(|source| source.thread_id.clone()),
            sequence: 0,
            session_id: String::new(),
        };
        let leader = state
            .session_index
            .get(approval.session_key)
            .into_iter()
            .flatten()
            .filter_map(|id| state.entries.get(id).cloned())
            .filter(|entry| !entry.is_settled())
            .find(|entry| pending_identity_matches(&entry.snapshot, &prospective))
            .map(|entry| entry.snapshot.request_id.clone());
        if let Some(leader_id) = leader {
            return PendingRegistration::Follower { leader_id };
        }
        let snapshot = self.build_snapshot(&mut state, &approval);
        let request_id = self.insert_snapshot(&mut state, snapshot.clone());
        drop(state);
        self.persist_pending(&snapshot);
        self.notify_opened(&snapshot);
        PendingRegistration::Leader(request_id)
    }

    /// Wait on a coalesced leader without withdrawing or consuming its prompt when this
    /// follower's own deadline/stop fires; a `once` leader result is reported so the caller
    /// can issue its own fresh prompt.
    pub async fn wait_for_coalesced_leader(
        &self,
        leader_id: &str,
        timeout: Option<Duration>,
        cancel: Option<&CancellationToken>,
    ) -> ApprovalWait {
        let Some(entry) = self.lock().entries.get(leader_id).cloned() else {
            return ApprovalWait::Cancelled;
        };
        let deadline = timeout.map(|limit| tokio::time::Instant::now() + limit);
        loop {
            if let Some(result) = entry.wait_result() {
                return result;
            }
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return ApprovalWait::Cancelled;
            }
            let notified = entry.notify.notified();
            tokio::pin!(notified);
            if let Some(deadline) = deadline {
                tokio::select! {
                    () = &mut notified => {}
                    () = tokio::time::sleep_until(deadline) => {
                        return entry.wait_result().unwrap_or(ApprovalWait::TimedOut);
                    }
                    () = wait_cancelled(cancel) => {
                        return entry.wait_result().unwrap_or(ApprovalWait::Cancelled);
                    }
                }
            } else if let Some(cancel) = cancel {
                tokio::select! {
                    () = &mut notified => {}
                    () = cancel.cancelled() => {
                        return entry.wait_result().unwrap_or(ApprovalWait::Cancelled);
                    }
                }
            } else {
                notified.await;
            }
        }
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
        let mut settled = Vec::new();
        for id in targets {
            let Some(entry) = state.entries.get(&id).cloned() else {
                continue;
            };
            state.remove_from_run_index(run_id, &id);
            if entry.settle(ApprovalSettlement::Resolved(choice)) {
                wake(&entry);
                settled.push(entry.snapshot.clone());
                resolved += 1;
            }
        }
        drop(state);
        for snapshot in &settled {
            self.persist_settled(
                snapshot,
                ApprovalQueueStatus::Resolved,
                Some(choice_name(choice)),
            );
            self.notify_settled(snapshot, approval_choice_outcome(choice));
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
            entry
                .snapshot
                .check_actor_for_choice(actor_id, admin_ids, admitted, choice)?;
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
        drop(state);
        for snapshot in &resolved {
            self.persist_settled(
                snapshot,
                ApprovalQueueStatus::Resolved,
                Some(choice_name(choice)),
            );
            self.notify_settled(snapshot, approval_choice_outcome(choice));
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
        entry
            .snapshot
            .check_actor_for_choice(actor_id, admin_ids, admitted, choice)?;
        let snapshot = entry.snapshot.clone();
        state.remove_from_indexes(&snapshot);
        if entry.settle(ApprovalSettlement::Resolved(choice)) {
            wake(&entry);
            drop(state);
            self.persist_settled(
                &snapshot,
                ApprovalQueueStatus::Resolved,
                Some(choice_name(choice)),
            );
            self.notify_settled(&snapshot, approval_choice_outcome(choice));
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
        let settled = if entry.settle(ApprovalSettlement::TimedOut) {
            wake(&entry);
            true
        } else {
            false
        };
        drop(state);
        if settled {
            self.persist_settled(&snapshot, ApprovalQueueStatus::TimedOut, None);
            self.notify_settled(&snapshot, "timeout");
        }
        settled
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
            drop(state);
            self.persist_settled(&snapshot, ApprovalQueueStatus::Cancelled, None);
            self.notify_settled(&snapshot, "cancelled");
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
        drop(state);
        self.persist_scope(Some(session_key), None, ApprovalQueueStatus::Cancelled);
        for snapshot in &retired {
            self.notify_settled(snapshot, "cancelled");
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
        drop(state);
        self.persist_scope(None, None, ApprovalQueueStatus::Cancelled);
        for snapshot in &retired {
            self.notify_settled(snapshot, "cancelled");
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
        let withdrawn = if !entry.is_settled() {
            entry.settle(ApprovalSettlement::Cancelled("withdrawn".to_owned()))
        } else {
            false
        };
        let snapshot = snapshot.clone();
        drop(state);
        if withdrawn {
            self.persist_settled(&snapshot, ApprovalQueueStatus::Cancelled, None);
            self.notify_settled(&snapshot, "cancelled");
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
        let request_id = loop {
            let slot = self.registry.register_pending_coalesced(NewApproval {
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
            match slot {
                PendingRegistration::Leader(request_id) => break request_id,
                PendingRegistration::Follower { leader_id } => {
                    let outcome = self
                        .registry
                        .wait_for_coalesced_leader(
                            &leader_id,
                            Some(self.timeout),
                            Some(&self.cancel),
                        )
                        .await;
                    match outcome {
                        // Single-use consent covers only the leader, so the follower issues ONE
                        // fresh prompt (which coalesces with any later identical followers).
                        ApprovalWait::Resolved(PromptChoice::Once) => continue,
                        ApprovalWait::Resolved(choice) => return choice,
                        ApprovalWait::TimedOut => return PromptChoice::TimedOut,
                        ApprovalWait::Cancelled => {
                            return if self.cancel.is_cancelled() {
                                PromptChoice::Deny
                            } else {
                                PromptChoice::Unavailable
                            };
                        }
                    }
                }
            }
        };
        let display_command =
            hermes_tools::redact::redact_approval_display(request.description, true, false);
        let card = ApprovalCard {
            request_id: request_id.clone(),
            session_key: self.session_key.clone(),
            command: display_command.clone(),
            description: Some(display_command),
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
            ..ApprovalAuthority::default()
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
            ..ApprovalAuthority::default()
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

    #[test]
    fn approvers_only_and_slash_admin_policy_authorize_like_upstream() {
        let mut list_only = authority("1", &["*"]);
        list_only.approvers_only = true;
        // Requester is not implicitly an approver in approvers-only rooms.
        assert!(!list_only.may_answer("1", &[], true));
        // Wildcard does not act as an explicit approver list.
        assert!(!list_only.may_answer("9", &[], true));
        // Any admitted sender may deny; an unadmitted sender may not.
        assert!(
            list_only
                .check_for_choice("9", &[], true, PromptChoice::Deny)
                .is_ok()
        );
        assert!(
            list_only
                .check_for_choice("9", &[], false, PromptChoice::Deny)
                .is_err()
        );
        list_only.approvers = vec!["2".to_owned()];
        assert!(
            list_only
                .check_for_choice("2", &[], false, PromptChoice::Once)
                .is_ok()
        );
        assert!(
            list_only
                .check_for_choice("3", &["3".to_owned()], true, PromptChoice::Once)
                .is_ok()
        );
        assert!(list_only.is_list_only());

        let mut gated = authority("1", &["*"]);
        gated.slash_gated = true;
        gated.admin_ids = vec!["admin".to_owned()];
        gated.allowed_commands = vec!["approve".to_owned()];
        // Gated scope: allowed user may approve (and deny via approve), others are refused.
        assert!(
            gated
                .check_for_choice("admin", &[], false, PromptChoice::Once)
                .is_ok()
        );
        assert!(
            gated
                .check_for_choice("user", &[], true, PromptChoice::Deny)
                .is_ok()
        );
        // Narrowing the command allowlist to something else refuses approve for non-admins.
        gated.allowed_commands = vec!["status".to_owned()];
        let refusal = gated
            .check_for_choice("9", &[], true, PromptChoice::Once)
            .unwrap_err();
        assert_eq!(refusal.admin_only_command(), Some("approve"));
        assert_eq!(refusal.text(), "⛔ /approve is admin-only here.");
        // Requester can still answer under narrowed approvers once the slash floor allows.
        gated.approvers = vec!["2".to_owned()];
        gated.allowed_commands.clear();
        assert!(
            gated
                .check_for_choice("1", &[], false, PromptChoice::Once)
                .is_ok()
        );
    }

    #[test]
    fn authority_for_source_reads_approvers_only_and_platform_admin_lists() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "approvals:\n  approvers: [\"2\"]\n  approvers_only: true\nplatforms:\n  telegram:\n    group_allow_admin_from: [\"admin\"]\n    group_user_allowed_commands: [\"/approve\", \"help\"]\n",
        )
        .unwrap();
        let mut group = source();
        group.chat_type = crate::platform::ChatType::Group;
        let resolved = authority_for_source(dir.path(), &group);
        assert!(resolved.approvers_only);
        assert_eq!(resolved.admin_ids, vec!["admin".to_owned()]);
        assert!(resolved.slash_gated);
        assert_eq!(
            resolved.allowed_commands,
            vec!["approve".to_owned(), "help".to_owned(), "deny".to_owned()]
        );
        assert!(
            resolved
                .check_for_choice("admin", &[], false, PromptChoice::Once)
                .is_ok()
        );
        assert!(
            resolved
                .check_for_choice("2", &[], false, PromptChoice::Once)
                .is_ok()
        );
        assert!(
            resolved
                .check_for_choice("1", &[], true, PromptChoice::Once)
                .is_err()
        );
        assert!(
            resolved
                .check_for_choice("1", &[], true, PromptChoice::Deny)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn durable_projection_records_pending_and_settles_with_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Arc::new(SqliteApprovalQueue::open(dir.path()));
        let registry = ApprovalRegistry::with_queue(Arc::clone(&queue));
        let mut list_only = authority("1", &["2"]);
        list_only.approvers_only = true;
        let request_id = registry.register_pending(NewApproval {
            session_key: "sk",
            tool_name: "terminal",
            description: "Run a flagged command",
            allow_once: true,
            allow_session: true,
            allow_permanent: true,
            smart_denied: false,
            authority: list_only,
            source: Some(&source()),
        });
        let projected = registry.projected_pending_for_session("sk");
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].request_id, request_id);
        assert_eq!(
            projected[0].status,
            hermes_sqlite::ApprovalQueueStatus::Pending
        );
        assert!(
            projected[0]
                .authority_json
                .contains("\"approvers_only\":true")
        );
        let resolved = registry
            .resolve_request_for_actor(&request_id, PromptChoice::Session, "2", &[], true)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.request_id, request_id);
        let stored = queue.get(&request_id).unwrap().unwrap();
        assert_eq!(stored.status, hermes_sqlite::ApprovalQueueStatus::Resolved);
        assert_eq!(stored.resolution.as_deref(), Some("session"));
        assert!(registry.projected_pending_for_session("sk").is_empty());

        let second = registry.register_pending(NewApproval {
            session_key: "sk",
            tool_name: "terminal",
            description: "Second",
            allow_once: true,
            allow_session: false,
            allow_permanent: false,
            smart_denied: false,
            authority: authority("1", &["*"]),
            source: None,
        });
        registry.clear_session("sk", "turn ended");
        let stored = queue.get(&second).unwrap().unwrap();
        assert_eq!(stored.status, hermes_sqlite::ApprovalQueueStatus::Cancelled);
    }

    #[tokio::test]
    async fn identical_concurrent_prompts_coalesce_and_once_re_prompts() {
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
        let first = {
            let prompt = Arc::clone(&prompt);
            let session = session.clone();
            tokio::spawn(async move {
                prompt
                    .ask(&session, &request(ApprovalScope::Session("rule")))
                    .await
            })
        };
        platform.card_sent.notified().await;
        let second = {
            let prompt = Arc::clone(&prompt);
            let session = session.clone();
            tokio::spawn(async move {
                prompt
                    .ask(&session, &request(ApprovalScope::Session("rule")))
                    .await
            })
        };
        let pending = loop {
            if let Some(pending) = registry.pending_for_session("sk").pop() {
                break pending;
            }
            tokio::task::yield_now().await;
        };
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(platform.cards.lock().unwrap().len(), 1);
        registry
            .resolve_request_for_actor(&pending.request_id, PromptChoice::Session, "1", &[], true)
            .unwrap();
        assert_eq!(first.await.unwrap(), PromptChoice::Session);
        assert_eq!(second.await.unwrap(), PromptChoice::Session);
        assert_eq!(platform.cards.lock().unwrap().len(), 1);

        // A `once` leader covers only itself; the follower issues one fresh prompt.
        let third = {
            let prompt = Arc::clone(&prompt);
            let session = session.clone();
            tokio::spawn(async move { prompt.ask(&session, &request(ApprovalScope::Once)).await })
        };
        platform.card_sent.notified().await;
        let fourth = {
            let prompt = Arc::clone(&prompt);
            let session = session.clone();
            tokio::spawn(async move { prompt.ask(&session, &request(ApprovalScope::Once)).await })
        };
        let leader = loop {
            if let Some(pending) = registry.pending_for_session("sk").pop() {
                break pending;
            }
            tokio::task::yield_now().await;
        };
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(platform.cards.lock().unwrap().len(), 2);
        registry
            .resolve_request_for_actor(&leader.request_id, PromptChoice::Once, "1", &[], true)
            .unwrap();
        assert_eq!(third.await.unwrap(), PromptChoice::Once);
        // The follower now has its own leader card pending.
        platform.card_sent.notified().await;
        let follower = loop {
            if let Some(pending) = registry.pending_for_session("sk").pop() {
                break pending;
            }
            tokio::task::yield_now().await;
        };
        assert_ne!(follower.request_id, leader.request_id);
        assert_eq!(platform.cards.lock().unwrap().len(), 3);
        registry
            .resolve_request_for_actor(&follower.request_id, PromptChoice::Deny, "1", &[], true)
            .unwrap();
        assert_eq!(fourth.await.unwrap(), PromptChoice::Deny);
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

    fn approval() -> NewApproval<'static> {
        NewApproval {
            session_key: "agent:main:telegram:dm:1",
            tool_name: "terminal",
            description: "rm -rf /tmp/x",
            allow_once: true,
            allow_session: true,
            allow_permanent: false,
            smart_denied: false,
            authority: ApprovalAuthority::default(),
            source: None,
        }
    }

    #[tokio::test]
    async fn approval_registry_reports_prompt_open_and_settle_once() {
        let observer = Arc::new(RecordingObserver::default());
        let registry = ApprovalRegistry::default().with_prompt_observer(Arc::clone(&observer) as _);
        let id = registry.register_pending(approval());
        {
            let opened = observer.opened.lock().unwrap();
            assert_eq!(opened.len(), 1);
            assert_eq!(opened[0].kind, "approval");
            assert_eq!(opened[0].prompt_id, id);
            assert_eq!(opened[0].session_key, "agent:main:telegram:dm:1");
            assert_eq!(opened[0].platform, "gateway");
            assert_eq!(opened[0].prompt, "rm -rf /tmp/x");
            assert_eq!(opened[0].params["event"], "approval.request");
            assert_eq!(opened[0].params["request_id"], id);
            assert_eq!(opened[0].params["command"], "rm -rf /tmp/x");
        }
        // A coalesced follower shares the leader prompt and does not open a second one.
        let follower = registry.register_pending_coalesced(approval());
        assert!(matches!(follower, PendingRegistration::Follower { leader_id } if leader_id == id));
        assert_eq!(observer.opened.lock().unwrap().len(), 1);
        let resolved = registry
            .resolve_request_for_actor(&id, PromptChoice::Session, "1", &[], true)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.request_id, id);
        {
            let settled = observer.settled.lock().unwrap();
            assert_eq!(settled.len(), 1);
            assert_eq!(settled[0].prompt_id, id);
            assert_eq!(settled[0].outcome, "session");
            assert_eq!(settled[0].reason, "settled");
            assert_eq!(settled[0].prompt, "rm -rf /tmp/x");
        }
        let second = registry.register_pending(NewApproval {
            session_key: "sk",
            ..approval()
        });
        assert_eq!(observer.opened.lock().unwrap().len(), 2);
        assert!(registry.settle_timeout(&second));
        assert_eq!(observer.settled.lock().unwrap()[1].outcome, "timeout");
        let third = registry.register_pending(NewApproval {
            session_key: "sk",
            ..approval()
        });
        registry.clear_session("sk", "turn ended");
        assert_eq!(observer.opened.lock().unwrap().len(), 3);
        let settled = observer.settled.lock().unwrap();
        assert_eq!(settled.len(), 3);
        assert_eq!(settled[2].prompt_id, third);
        assert_eq!(settled[2].outcome, "cancelled");
    }

    #[tokio::test]
    async fn api_run_request_observer_keeps_session_id() {
        let observer = Arc::new(RecordingObserver::default());
        let registry = ApprovalRegistry::default().with_prompt_observer(Arc::clone(&observer) as _);
        registry.register("run-1", &Arc::<str>::from("owner"));
        let request = ApprovalRequest {
            tool_name: "terminal",
            description: "danger",
            scope: ApprovalScope::Once,
        };
        let id = registry
            .begin_run_request_with_session("run-1", "sess-1", &request, None)
            .unwrap();
        {
            let opened = observer.opened.lock().unwrap();
            assert_eq!(opened[0].session_id, "sess-1");
            assert_eq!(opened[0].session_key, "run-1");
            assert_eq!(opened[0].platform, "gateway");
        }
        let _ = registry.resolve("run-1", "owner", Some(&id), false, PromptChoice::Deny);
        let settled = observer.settled.lock().unwrap();
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].session_id, "sess-1");
        assert_eq!(settled[0].outcome, "deny");
    }
}
