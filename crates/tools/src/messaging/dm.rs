//! Bot Mode DM coordination: attribution, target resolution, fan-out, cancel, expects-reply,
//! delivery receipts/status, completion notices and pollable delivery state.
//!
//! Ports the bounded `bots/dm_delivery.py`, `bots/dm_coordination.py`, `bots/outcome.py`,
//! `bots/delivery_status.py` and `bots/live_delivery.py` semantics. Local turn execution is
//! represented by the injectable [`LocalDeliveryTransport`] (the default queues a durable receipt
//! in the target profile's `runtime/bot_live_delivery/` mailbox); peer delivery goes through
//! [`PeerTransport`] and Desktop-relay delivery through the file outbox in [`super::relay`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use hermes_runtime::clock::{Clock, SystemClock};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::author::{TurnAuthor, bot_author_id, local_origin};
use super::chain::{BotChain, BotChainSettings, ChainAdmission};
use super::failure;
use super::peer::{
    PeerDeliveryOutcome, PeerDeliveryRequest, PeerError, PeerTarget, PeerTransport,
    peer_error_reason, resolve_peer_api_key,
};
use super::relay::{RelayStore, RemoteTargetMatch, matching_target_forms, read_remote_roster};
use super::roster::{BOT_CHAT_TITLE, BotRoster, NO_REPLY_MARKER, RosterSource, is_bot_chat_title};

pub const DELIVERY_DIR_NAME: &str = "bot_live_delivery";
pub const FAILED_VISIBLE_SECONDS: f64 = 24.0 * 3600.0;
pub const PREVIEW_CHARS: usize = 140;
pub const NOTIFY_ONLY_DETAIL: &str =
    "Sent as notify-only: no reply comes back and nothing will wake you. Do not resend.";
pub const BLOCKED_APPROVAL_DETAIL: &str =
    "is waiting for its user to approve a command in its own Bot Chat";
pub const BLOCKED_CLARIFY_DETAIL: &str =
    "is waiting for its user to answer a question in its own Bot Chat";
pub const BLOCKED_PAUSED_DETAIL: &str =
    "is not starting new turns right now (its gateway is restarting or updating)";

const TERMINAL_DELIVERY_STATUSES: &[&str] = &["settled", "failed", "cancelled", "ambiguous"];
const PENDING_RECEIPT_STATUSES: &[&str] = &["queued", "claimed", "canonical"];
const FAILED_RECEIPT_STATUSES: &[&str] = &["failed", "cancelled", "ambiguous"];

fn hex_id_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{32,64}$").expect("delivery id regex"))
}

fn peer_target_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([a-z0-9][a-z0-9_-]{0,63})/([a-zA-Z0-9][a-zA-Z0-9_-]{0,63})$")
            .expect("peer target regex")
    })
}

fn local_shape_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$").expect("local target regex"))
}

pub fn valid_delivery_id(id: &str) -> bool {
    hex_id_re().is_match(id.trim())
}

/// One durable delivery receipt (`runtime/bot_live_delivery/<id>.json`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DeliveryReceipt {
    #[serde(default)]
    pub delivery_id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<TurnAuthor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_home: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expects_reply: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

pub fn delivery_dir(home: &Path) -> PathBuf {
    home.join("runtime").join(DELIVERY_DIR_NAME)
}

pub fn receipt_path(home: &Path, delivery_id: &str) -> PathBuf {
    delivery_dir(home).join(format!("{delivery_id}.json"))
}

fn atomic_json(path: &Path, value: &Value) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "receipt path has no parent directory".to_owned())?;
    fs::create_dir_all(parent).map_err(|error| format!("create delivery dir: {error}"))?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)
        .map_err(|error| format!("stage delivery receipt: {error}"))?;
    let bytes = serde_json::to_vec(value).map_err(|error| format!("serialize receipt: {error}"))?;
    staged
        .write_all(&bytes)
        .map_err(|error| format!("write delivery receipt: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    staged
        .persist(path)
        .map_err(|error| format!("replace delivery receipt: {}", error.error))?;
    Ok(())
}

/// Write one receipt atomically (UTF-8 without BOM).
pub fn write_delivery_receipt(home: &Path, receipt: &DeliveryReceipt) -> Result<(), String> {
    if !valid_delivery_id(&receipt.delivery_id) {
        return Err("delivery id must be 32 to 64 lowercase hex characters".to_owned());
    }
    let value = serde_json::to_value(receipt).map_err(|error| error.to_string())?;
    atomic_json(&receipt_path(home, &receipt.delivery_id), &value)
}

fn read_receipt_file(path: &Path) -> Result<Option<DeliveryReceipt>, String> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("read delivery receipt: {error}")),
    };
    let raw = raw.trim_start_matches('\u{feff}');
    let value: Value = serde_json::from_str(raw)
        .map_err(|error| format!("malformed delivery receipt: {error}"))?;
    if !value.is_object() {
        return Err(format!(
            "ticket {} is not a JSON object",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("?")
        ));
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(|error| error.to_string())
}

/// Exact-id receipt read; malformed files fail closed instead of reading as absent.
pub fn read_delivery_receipt(
    home: &Path,
    delivery_id: &str,
) -> Result<Option<DeliveryReceipt>, String> {
    if !valid_delivery_id(delivery_id) {
        return Err("delivery id must be 32 to 64 lowercase hex characters".to_owned());
    }
    read_receipt_file(&receipt_path(home, delivery_id))
}

fn receipt_since(receipt: &DeliveryReceipt, path: &Path) -> f64 {
    receipt
        .completed_at
        .or(receipt.created_at)
        .or_else(|| {
            fs::metadata(path)
                .ok()?
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|duration| duration.as_secs_f64())
        })
        .unwrap_or(0.0)
}

fn failed_visible(now: f64, since: f64) -> bool {
    now - since <= FAILED_VISIBLE_SECONDS
}

/// The strip state of one receipt (upstream `delivery_state`).
pub fn delivery_state(
    receipt_status: &str,
    admission_status: Option<&str>,
    waiting_on: Option<&str>,
) -> Option<&'static str> {
    if FAILED_RECEIPT_STATUSES.contains(&receipt_status) {
        return Some("failed");
    }
    if !PENDING_RECEIPT_STATUSES.contains(&receipt_status) {
        return None;
    }
    if admission_status == Some("unknown") {
        return Some("failed");
    }
    if waiting_on.is_some() && admission_status == Some("started") {
        return Some("waiting_on_you");
    }
    match admission_status {
        Some("queued") => Some("queued"),
        Some("started") => Some("working"),
        Some("terminal") => Some("claimed"),
        _ => Some(if receipt_status == "claimed" {
            "claimed"
        } else {
            "queued"
        }),
    }
}

fn failure_reason_for(receipt: &DeliveryReceipt, admission_status: Option<&str>) -> String {
    if receipt.status == "ambiguous" || admission_status == Some("unknown") {
        return "unknown_outcome".to_owned();
    }
    if receipt.status == "cancelled" {
        return receipt
            .reason
            .clone()
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or_else(|| "cancelled".to_owned());
    }
    receipt
        .reason
        .clone()
        .filter(|reason| !reason.trim().is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Body preview without the `Message from 🤖 … (@handle): ` signature.
pub fn delivery_preview(message: &str) -> String {
    let mut text = message;
    if let Some((head, body)) = message.split_once("): ")
        && head.starts_with("Message from ")
    {
        text = body;
    }
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= PREVIEW_CHARS {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(PREVIEW_CHARS - 1).collect();
        out.push('…');
        out
    }
}

/// One row of the read-only delivery status strip.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeliveryStatusRow {
    pub delivery_id: String,
    pub target: String,
    pub target_handle: String,
    pub state: String,
    pub since: f64,
    pub preview: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Callback returning `(admission_status, waiting_on)` for one target receipt.
pub type LiveStateFn<'a> =
    dyn Fn(&str, &Path, &DeliveryReceipt) -> (Option<String>, Option<String>) + 'a;

fn default_live_state(
    _name: &str,
    _home: &Path,
    _receipt: &DeliveryReceipt,
) -> (Option<String>, Option<String>) {
    (None, None)
}

/// List every unsettled delivery `sender` made to local teammates, newest first.
pub fn list_sender_deliveries(
    root: &Path,
    sender: &str,
    now: f64,
    live_state: Option<&LiveStateFn<'_>>,
) -> Result<Vec<DeliveryStatusRow>, String> {
    let roster = super::roster::discover_roster(root);
    list_sender_deliveries_with_profiles(root, sender, now, live_state, Some(&roster))
}

fn list_sender_deliveries_with_profiles(
    root: &Path,
    sender: &str,
    now: f64,
    live_state: Option<&LiveStateFn<'_>>,
    roster: Option<&BotRoster>,
) -> Result<Vec<DeliveryStatusRow>, String> {
    let discovered;
    let roster = match roster {
        Some(roster) => roster,
        None => {
            discovered = super::roster::discover_roster(root);
            &discovered
        }
    };
    let names: BTreeSet<String> = roster
        .profiles
        .iter()
        .map(|profile| profile.name.clone())
        .collect();
    let author_id = format!("bot:{sender}");
    let mut rows = Vec::new();
    for profile in &roster.profiles {
        if profile.name == sender {
            continue;
        }
        let dir = delivery_dir(&profile.home);
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Ok(Some(receipt)) = read_receipt_file(&path) else {
                continue;
            };
            if !PENDING_RECEIPT_STATUSES.contains(&receipt.status.as_str())
                && !FAILED_RECEIPT_STATUSES.contains(&receipt.status.as_str())
            {
                continue;
            }
            let Some(author) = receipt.author.as_ref() else {
                continue;
            };
            if author.id != author_id {
                continue;
            }
            let since = receipt_since(&receipt, &path);
            let (admission, waiting_on) =
                if FAILED_RECEIPT_STATUSES.contains(&receipt.status.as_str()) {
                    if !failed_visible(now, since) {
                        continue;
                    }
                    (None, None)
                } else if let Some(live_state) = live_state {
                    live_state(&profile.name, &profile.home, &receipt)
                } else {
                    default_live_state(&profile.name, &profile.home, &receipt)
                };
            let admission_ref = admission.as_deref();
            let Some(state) = delivery_state(&receipt.status, admission_ref, waiting_on.as_deref())
            else {
                continue;
            };
            let delivery_id = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(&receipt.delivery_id)
                .to_owned();
            let mut row = DeliveryStatusRow {
                delivery_id,
                target: profile.name.clone(),
                target_handle: roster.handle_for(&profile.name),
                state: state.to_owned(),
                since,
                preview: delivery_preview(&receipt.message),
                waiting_on: None,
                reason: None,
                error: None,
            };
            if state == "waiting_on_you" {
                row.waiting_on = waiting_on;
            }
            if state == "failed" {
                row.reason = Some(failure_reason_for(&receipt, admission_ref));
                if let Some(error) = receipt.error.as_ref().filter(|error| !error.is_empty()) {
                    row.error = Some(error.chars().take(500).collect());
                }
            }
            rows.push(row);
        }
    }
    let _ = names;
    rows.sort_by(|left, right| right.since.total_cmp(&left.since));
    Ok(rows)
}

/// One final delivery outcome as the sender's wake-up receives it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryOutcome {
    pub delivery_id: String,
    pub to: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_state: Option<String>,
}

/// Plain sentence for one request outcome.
pub fn outcome_line(to: &str, outcome: &DeliveryOutcome) -> String {
    let status = outcome.status.as_str();
    if status == "settled" {
        return if outcome
            .reply
            .as_deref()
            .is_some_and(|reply| !reply.is_empty())
        {
            format!("{to} answered.")
        } else {
            format!("{to} finished its turn without replying.")
        };
    }
    let why = outcome
        .error
        .as_deref()
        .or(outcome.detail.as_deref())
        .unwrap_or_default()
        .trim()
        .trim_end_matches('.')
        .to_owned();
    if status == "cancelled" {
        return format!("{to} never answered: the request was cancelled.");
    }
    if matches!(status, "queued" | "claimed" | "pending") {
        let where_ = match outcome.target_state.as_deref() {
            Some("unreachable") => "its gateway is not reachable",
            Some("waiting_approval") => "it is waiting for its own user to approve a command",
            Some("waiting_clarify") => "it is waiting for its own user to answer a question",
            Some("paused") => "it is not starting new turns (restarting or updating)",
            Some("working") => "its turn is still running",
            _ => "it has not finished",
        };
        return format!(
            "{to} never answered within the wait: {where_}. The request is still on their side and its answer will NOT wake you; tell your user, do not resend."
        );
    }
    if status == "ambiguous" {
        let why = if why.is_empty() {
            "outcome unknown".to_owned()
        } else {
            why
        };
        return format!(
            "{to} never answered: whether it received the request is unknown ({why}). It may still run once their gateway is back; do not resend."
        );
    }
    let safe = why.contains("NOT sent") || why.contains("safe to resend");
    let why = if why.is_empty() {
        "the delivery failed".to_owned()
    } else {
        why
    };
    format!(
        "{to} never answered: {why}. {}",
        if safe {
            "Nothing reached them; you may resend."
        } else {
            "Do not resend blindly."
        }
    )
}

/// The fan-out join's lead line: every teammate's sentence, answered ones first.
pub fn combined_summary(entries: &[DeliveryOutcome]) -> String {
    let mut lines: Vec<String> = entries
        .iter()
        .map(|entry| {
            outcome_line(
                if entry.to.is_empty() {
                    "a teammate"
                } else {
                    &entry.to
                },
                entry,
            )
        })
        .collect();
    lines.sort_by_key(|line| line.contains(" never answered"));
    lines.join(" ")
}

/// One completion notification produced for a sender.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionNotice {
    pub key: String,
    pub text: String,
    pub combined: bool,
    pub outcomes: Vec<DeliveryOutcome>,
}

#[derive(Default)]
struct CompletionInner {
    outcomes: BTreeMap<String, DeliveryOutcome>,
    groups: BTreeMap<String, Vec<String>>,
    notices: BTreeMap<String, CompletionNotice>,
}

/// In-process completion notices for fire-and-forget deliveries (`expects_reply` only).
#[derive(Clone, Default)]
pub struct CompletionRegistry {
    inner: Arc<Mutex<CompletionInner>>,
}

impl CompletionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CompletionInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn build_group_notice(inner: &mut CompletionInner, group: &str) {
        let Some(members) = inner.groups.get(group).cloned() else {
            return;
        };
        if members.is_empty() || !members.iter().all(|id| inner.outcomes.contains_key(id)) {
            return;
        }
        if inner.notices.contains_key(group) {
            return;
        }
        let outcomes: Vec<DeliveryOutcome> = members
            .iter()
            .filter_map(|id| inner.outcomes.get(id).cloned())
            .collect();
        let text = combined_summary(&outcomes);
        inner.notices.insert(
            group.to_owned(),
            CompletionNotice {
                key: group.to_owned(),
                text,
                combined: true,
                outcomes,
            },
        );
    }

    /// Record one settled outcome; creates a single notice unless the delivery belongs to a
    /// fan-out group (recorded when the tool finalizes the group).
    pub fn settle(&self, outcome: DeliveryOutcome, fan_out_group: Option<&str>) {
        let delivery_id = outcome.delivery_id.clone();
        let mut inner = self.lock();
        inner.outcomes.entry(delivery_id.clone()).or_insert(outcome);
        match fan_out_group {
            Some(group) => {
                if inner.groups.contains_key(group) {
                    Self::build_group_notice(&mut inner, group);
                }
            }
            None => {
                let single = inner.outcomes.get(&delivery_id).cloned().expect("inserted");
                let text = outcome_line(&single.to, &single);
                inner
                    .notices
                    .entry(delivery_id.clone())
                    .or_insert(CompletionNotice {
                        key: delivery_id,
                        text,
                        combined: false,
                        outcomes: vec![single],
                    });
            }
        }
    }

    /// Finalize a fan-out group's members; creates the combined notice once every member settled.
    pub fn finalize_group(&self, group: &str, member_ids: Vec<String>) {
        let mut inner = self.lock();
        inner.groups.insert(group.to_owned(), member_ids);
        Self::build_group_notice(&mut inner, group);
    }

    pub fn outcome(&self, delivery_id: &str) -> Option<DeliveryOutcome> {
        self.lock().outcomes.get(delivery_id).cloned()
    }

    fn notice_for(
        &self,
        delivery_id: &str,
        fan_out_group: Option<&str>,
    ) -> Option<CompletionNotice> {
        let inner = self.lock();
        if let Some(group) = fan_out_group
            && let Some(notice) = inner.notices.get(group)
        {
            return Some(notice.clone());
        }
        if let Some(notice) = inner.notices.get(delivery_id) {
            return Some(notice.clone());
        }
        for (group, members) in &inner.groups {
            if members.iter().any(|member| member == delivery_id)
                && let Some(notice) = inner.notices.get(group)
            {
                return Some(notice.clone());
            }
        }
        None
    }

    pub fn notice_for_delivery(
        &self,
        delivery_id: &str,
        fan_out_group: Option<&str>,
    ) -> Option<CompletionNotice> {
        self.notice_for(delivery_id, fan_out_group)
    }

    pub fn take_notice(&self, key: &str) -> Option<CompletionNotice> {
        self.lock().notices.remove(key)
    }

    pub fn take_notice_for_delivery(
        &self,
        delivery_id: &str,
        fan_out_group: Option<&str>,
    ) -> Option<CompletionNotice> {
        let notice = self.notice_for(delivery_id, fan_out_group)?;
        self.lock().notices.remove(&notice.key);
        Some(notice)
    }

    pub fn pending_outcomes(&self) -> usize {
        self.lock().outcomes.len()
    }
}

/// Request passed to the injectable local delivery transport.
#[derive(Clone, Debug, PartialEq)]
pub struct LocalDmRequest {
    pub delivery_id: String,
    pub target_profile: String,
    pub target_home: PathBuf,
    pub message: String,
    pub author: TurnAuthor,
    pub expects_reply: bool,
    pub now: f64,
}

/// Outcome of one local delivery admission attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalDmOutcome {
    Queued {
        status: String,
        target_state: Option<String>,
    },
    Settled {
        reply: Option<String>,
    },
    Failed {
        error: String,
        reason: String,
    },
}

/// Result of cancelling a local delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CancelDisposition {
    Cancelled,
    Stopping,
    Finished { status: String },
    NotFound,
}

/// Injectable local teammate delivery transport.
#[async_trait]
pub trait LocalDeliveryTransport: Send + Sync {
    async fn deliver(&self, request: LocalDmRequest) -> Result<LocalDmOutcome, String>;

    async fn cancel(
        &self,
        target_home: &Path,
        delivery_id: &str,
        expected_author_id: &str,
        now: f64,
    ) -> Result<CancelDisposition, String>;

    async fn status(
        &self,
        target_home: &Path,
        delivery_id: &str,
    ) -> Result<Option<DeliveryReceipt>, String>;
}

/// Default local transport: ensures the target's canonical Bot Chat session exists and writes a
/// durable queued receipt into the target profile's `runtime/bot_live_delivery/` mailbox.
#[derive(Clone, Debug, Default)]
pub struct FileLocalDeliveryTransport;

fn ensure_bot_chat_session(home: &Path) -> Result<String, String> {
    match hermes_sqlite::session_by_title(home, BOT_CHAT_TITLE, true) {
        Ok(Some(session)) => return Ok(session.id),
        Ok(None) => {}
        Err(error) => return Err(error.to_string()),
    }
    let created = hermes_sqlite::create_session_api(
        home,
        hermes_sqlite::NewSession {
            id: None,
            source: "bot_peer_dm".to_owned(),
            title: Some(BOT_CHAT_TITLE.to_owned()),
            system_prompt: None,
            model: None,
            model_config: None,
            hidden: true,
            parent_session_id: None,
        },
    );
    match created {
        Ok(session) => Ok(session.id),
        Err(hermes_sqlite::SessionResourceError::TitleConflict(_, _))
        | Err(hermes_sqlite::SessionResourceError::Exists(_)) => {
            hermes_sqlite::session_by_title(home, BOT_CHAT_TITLE, true)
                .map_err(|error| error.to_string())?
                .map(|session| session.id)
                .ok_or_else(|| "Bot Chat session could not be created".to_owned())
        }
        Err(error) => Err(error.to_string()),
    }
}

fn cancel_file_receipt(
    home: &Path,
    delivery_id: &str,
    expected_author_id: &str,
    now: f64,
) -> Result<CancelDisposition, String> {
    let Some(mut receipt) = read_delivery_receipt(home, delivery_id)? else {
        return Ok(CancelDisposition::NotFound);
    };
    if receipt.author.as_ref().map(|author| author.id.as_str()) != Some(expected_author_id) {
        return Err("Only the agent that sent a request can cancel it. Do not retry.".to_owned());
    }
    if TERMINAL_DELIVERY_STATUSES.contains(&receipt.status.as_str()) {
        return Ok(CancelDisposition::Finished {
            status: receipt.status,
        });
    }
    if receipt
        .admission_id
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .is_empty()
    {
        return Err(
            "That request has no admission to cancel (its outcome is unknown). Do not retry."
                .to_owned(),
        );
    }
    match receipt.status.as_str() {
        "queued" | "canonical" => {
            receipt.status = "cancelled".to_owned();
            receipt.error = Some("Withdrawn by the sender".to_owned());
            receipt.reason = Some(failure::CANCELLED.to_owned());
            receipt.completed_at = Some(now);
            write_delivery_receipt(home, &receipt)?;
            Ok(CancelDisposition::Cancelled)
        }
        "claimed" => Ok(CancelDisposition::Stopping),
        other => Ok(CancelDisposition::Finished {
            status: other.to_owned(),
        }),
    }
}

#[async_trait]
impl LocalDeliveryTransport for FileLocalDeliveryTransport {
    async fn deliver(&self, request: LocalDmRequest) -> Result<LocalDmOutcome, String> {
        let session_id = ensure_bot_chat_session(&request.target_home)
            .map_err(|error| format!("canonical Bot Chat target is unavailable ({error})"))?;
        let receipt = DeliveryReceipt {
            delivery_id: request.delivery_id.clone(),
            status: "queued".to_owned(),
            message: request.message.clone(),
            author: Some(request.author.clone()),
            admission_id: Some(format!(
                "admission-{}",
                &request.delivery_id[..request.delivery_id.len().min(8)]
            )),
            profile_home: Some(request.target_home.to_string_lossy().into_owned()),
            session_id: Some(session_id),
            reply: None,
            error: None,
            reason: None,
            target_state: None,
            created_at: Some(request.now),
            completed_at: None,
            expects_reply: Some(request.expects_reply),
            refused: None,
            extra: Map::new(),
        };
        write_delivery_receipt(&request.target_home, &receipt)?;
        Ok(LocalDmOutcome::Queued {
            status: "queued".to_owned(),
            target_state: None,
        })
    }

    async fn cancel(
        &self,
        target_home: &Path,
        delivery_id: &str,
        expected_author_id: &str,
        now: f64,
    ) -> Result<CancelDisposition, String> {
        cancel_file_receipt(target_home, delivery_id, expected_author_id, now)
    }

    async fn status(
        &self,
        target_home: &Path,
        delivery_id: &str,
    ) -> Result<Option<DeliveryReceipt>, String> {
        read_delivery_receipt(target_home, delivery_id)
    }
}

/// Sender identity for one `message_agent` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SenderContext {
    pub profile_home: PathBuf,
    pub profile_name: String,
    pub handle: String,
    pub display_name: String,
    pub turn_author: Option<TurnAuthor>,
    /// Bot-to-bot chain hop carried in the delivery's author envelope.
    pub chain_hops: Option<u32>,
}

impl SenderContext {
    pub fn from_roster(roster: &BotRoster, profile_home: &Path) -> Self {
        let profile = roster.me_profile();
        let display_name = if profile.display_name.is_empty() && profile.title.is_empty() {
            profile.handle.clone()
        } else {
            profile.friendly_display_name()
        };
        Self {
            profile_home: profile_home.to_path_buf(),
            profile_name: roster.profile_name.clone(),
            handle: profile.handle,
            display_name,
            turn_author: None,
            chain_hops: None,
        }
    }

    pub fn with_turn_author(mut self, author: Option<TurnAuthor>) -> Self {
        self.turn_author = author;
        self
    }

    pub fn with_chain_hops(mut self, hops: Option<u32>) -> Self {
        self.chain_hops = hops;
        self
    }

    /// `Message from 🤖 <display> (@<handle>):` signature.
    pub fn signature(&self) -> String {
        format!(
            "Message from 🤖 {} (@{}):",
            self.display_name.trim(),
            self.handle.trim()
        )
    }

    pub fn local_author(&self) -> TurnAuthor {
        TurnAuthor {
            id: bot_author_id(&self.profile_name, None),
            name: self.handle.clone(),
            is_bot: true,
            hops: self.chain_hops,
            origin: None,
        }
    }
}

/// Failure returned by dispatch/cancel, serialized in upstream `_err` shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchError {
    pub message: String,
    pub reason: Option<String>,
    pub teammates: Option<Vec<String>>,
    pub peers: Option<Vec<String>>,
    pub delivery_id: Option<String>,
}

impl DispatchError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            reason: None,
            teammates: None,
            peers: None,
            delivery_id: None,
        }
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    pub fn with_delivery_id(mut self, id: impl Into<String>) -> Self {
        self.delivery_id = Some(id.into());
        self
    }

    pub fn roster(roster: &BotRoster, message: impl Into<String>) -> Self {
        let me = &roster.profile_name;
        let teammates = roster
            .profiles
            .iter()
            .filter(|profile| &profile.name != me)
            .map(|profile| roster.handle_for(&profile.name))
            .collect();
        let peers = roster.peers.keys().cloned().collect();
        Self {
            message: message.into(),
            reason: None,
            teammates: Some(teammates),
            peers: Some(peers),
            delivery_id: None,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("error".to_owned(), json!(self.message));
        let reason = self
            .reason
            .clone()
            .unwrap_or_else(|| failure::classify_agent_error(&self.message).to_owned());
        map.insert("reason".to_owned(), json!(reason));
        if let Some(teammates) = &self.teammates {
            map.insert("teammates".to_owned(), json!(teammates));
        }
        if let Some(peers) = &self.peers {
            map.insert("peers".to_owned(), json!(peers));
        }
        if let Some(delivery_id) = &self.delivery_id {
            map.insert("delivery_id".to_owned(), json!(delivery_id));
        }
        Value::Object(map)
    }

    pub fn to_json_string(&self) -> String {
        self.to_value().to_string()
    }
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DispatchError {}

/// Acknowledgment for one dispatched target.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchAck {
    pub to: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expects_reply: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_delivery: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Delivery tracked in-memory for status/poll within this process.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrackedDelivery {
    pub delivery_id: String,
    pub to: String,
    pub kind: String,
    pub status: String,
    pub expects_reply: bool,
    pub author: TurnAuthor,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_home: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_root: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fan_out: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

/// Status/poll result for one delivery id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPoll {
    pub delivery_id: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion: Option<String>,
    pub done: bool,
}

fn is_terminal_status(status: &str) -> bool {
    TERMINAL_DELIVERY_STATUSES.contains(&status)
}

fn blocked_detail(state: Option<&str>) -> Option<&'static str> {
    match state {
        Some("waiting_approval") => Some(BLOCKED_APPROVAL_DETAIL),
        Some("waiting_clarify") => Some(BLOCKED_CLARIFY_DETAIL),
        Some("paused") => Some(BLOCKED_PAUSED_DETAIL),
        _ => None,
    }
}

fn receipt_to_status(status: &str) -> String {
    match status {
        "canonical" => "queued".to_owned(),
        other => other.to_owned(),
    }
}

/// Bot Mode runtime: roster discovery + peer/local/relay transports + clock + completion registry.
#[derive(Clone)]
pub struct BotModeRuntime {
    pub roster_source: Arc<dyn RosterSource>,
    pub peer_transport: Arc<dyn PeerTransport>,
    pub local_transport: Arc<dyn LocalDeliveryTransport>,
    pub clock: Arc<dyn Clock>,
    pub notifications: Arc<CompletionRegistry>,
    pub origin: Option<String>,
    pub chain: Arc<BotChain>,
    ledger: Arc<Mutex<BTreeMap<String, TrackedDelivery>>>,
}

impl std::fmt::Debug for BotModeRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BotModeRuntime")
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

impl BotModeRuntime {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            roster_source: super::roster::shared_fs_roster_source(),
            peer_transport: Arc::new(super::peer::HttpPeerTransport::new()),
            local_transport: Arc::new(FileLocalDeliveryTransport),
            clock,
            notifications: Arc::new(CompletionRegistry::new()),
            origin: None,
            chain: Arc::new(BotChain::new()),
            ledger: Arc::default(),
        }
    }

    pub fn system() -> Self {
        Self::new(Arc::new(SystemClock))
    }

    pub fn with_roster_source(mut self, source: Arc<dyn RosterSource>) -> Self {
        self.roster_source = source;
        self
    }

    pub fn with_peer_transport(mut self, transport: Arc<dyn PeerTransport>) -> Self {
        self.peer_transport = transport;
        self
    }

    pub fn with_local_transport(mut self, transport: Arc<dyn LocalDeliveryTransport>) -> Self {
        self.local_transport = transport;
        self
    }

    pub fn with_notifications(mut self, notifications: Arc<CompletionRegistry>) -> Self {
        self.notifications = notifications;
        self
    }

    pub fn with_origin(mut self, origin: Option<String>) -> Self {
        self.origin = origin;
        self
    }

    pub fn with_chain(mut self, chain: Arc<BotChain>) -> Self {
        self.chain = chain;
        self
    }

    /// Enter the Bot Mode chain turn once per dispatch-owned tool call; settings re-read live.
    pub fn begin_bot_turn(
        &self,
        profile_home: &Path,
        session_key: &str,
        author: Option<&TurnAuthor>,
        inbound_text: Option<&str>,
    ) {
        let settings = BotChainSettings::load(profile_home);
        self.chain
            .on_turn_start(session_key, author, inbound_text, &settings, self.now());
    }

    /// Admit one `message_agent` call through the bot-chain gate before any transport starts.
    pub fn admit_bot_send(
        &self,
        profile_home: &Path,
        session_key: &str,
        author: Option<&TurnAuthor>,
        recipients: &[String],
        body: &str,
    ) -> ChainAdmission {
        let settings = BotChainSettings::load(profile_home);
        self.chain
            .admit_send(session_key, author, recipients, body, &settings, self.now())
    }

    /// Refund a definitely-unsent recipient's ask and hop.
    pub fn release_bot_send(
        &self,
        profile_home: &Path,
        admission: &mut ChainAdmission,
        recipient: &str,
    ) {
        let settings = BotChainSettings::load(profile_home);
        self.chain
            .release(admission, recipient, &settings, self.now());
    }

    /// Carry chain state when a compression rotation changes the conversation's session id.
    pub fn carry_bot_chain(&self, old_session_id: &str, new_session_id: &str) {
        self.chain.carry_chain(old_session_id, new_session_id);
    }

    pub fn now(&self) -> f64 {
        self.clock.now()
    }

    pub fn discover(&self, profile_home: &Path) -> Result<BotRoster, String> {
        self.roster_source.discover(profile_home)
    }

    fn next_id(&self) -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    fn origin_clean(&self) -> String {
        self.origin
            .clone()
            .or_else(|| {
                let origin = local_origin();
                (!origin.is_empty()).then_some(origin)
            })
            .unwrap_or_default()
            .chars()
            .filter(|ch| !ch.is_control())
            .collect::<String>()
            .replace('/', "")
    }

    fn lock_ledger(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, TrackedDelivery>> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn tracked(&self, delivery_id: &str) -> Option<TrackedDelivery> {
        self.lock_ledger().get(delivery_id).cloned()
    }

    fn track(&self, delivery: TrackedDelivery) {
        self.lock_ledger()
            .insert(delivery.delivery_id.clone(), delivery);
    }

    #[allow(clippy::too_many_arguments)]
    fn settle(
        &self,
        tracked: &mut TrackedDelivery,
        status: &str,
        reply: Option<String>,
        error: Option<String>,
        reason: Option<String>,
        detail: Option<String>,
        target_state: Option<String>,
    ) {
        let now = self.now();
        tracked.status = status.to_owned();
        tracked.reply = reply;
        tracked.error = error;
        tracked.reason = reason;
        tracked.detail = detail;
        tracked.target_state = target_state;
        tracked.updated_at = now;
        self.track(tracked.clone());
        if tracked.expects_reply {
            let outcome = DeliveryOutcome {
                delivery_id: tracked.delivery_id.clone(),
                to: tracked.to.clone(),
                status: tracked.status.clone(),
                reply: tracked.reply.clone(),
                error: tracked.error.clone(),
                reason: tracked.reason.clone(),
                detail: tracked.detail.clone(),
                target_state: tracked.target_state.clone(),
            };
            self.notifications
                .settle(outcome, tracked.fan_out.as_deref());
        }
    }

    /// Dispatch one target with an already attribution-prefixed message.
    pub async fn dispatch_target(
        &self,
        roster: &BotRoster,
        sender: &SenderContext,
        raw_target: &str,
        message: &str,
        expects_reply: bool,
        fan_out_group: Option<&str>,
    ) -> Result<DispatchAck, DispatchError> {
        let raw_target = raw_target.trim();
        if raw_target.is_empty() {
            return Err(DispatchError::roster(roster, "target is required."));
        }
        let stripped = raw_target.trim_start_matches('@');
        let peer_match = peer_target_re().captures(stripped);
        let bare_peer = stripped.to_lowercase();
        let is_peer_route = peer_match.is_some() || roster.peers.contains_key(&bare_peer);
        if is_peer_route {
            let (peer_name, peer_profile, is_bare) = match peer_match.as_ref() {
                Some(captures) => (
                    captures.get(1).map_or("", |m| m.as_str()).to_owned(),
                    captures.get(2).map(|m| m.as_str().to_owned()),
                    false,
                ),
                None => (bare_peer.clone(), None, true),
            };
            let Some(peer_config) = roster.peers.get(&peer_name) else {
                return Err(DispatchError::roster(
                    roster,
                    format!("No registered peer named '{peer_name}'."),
                ));
            };
            if is_bare {
                let mut claims = roster.local_claims(raw_target);
                claims.remove(&roster.profile_name);
                if !claims.is_empty() {
                    let handles: Vec<String> = claims
                        .iter()
                        .map(|name| roster.handle_for(name))
                        .filter(|handle| !roster.peers.contains_key(&handle.to_lowercase()))
                        .collect();
                    let local = if handles.is_empty() {
                        "a friendly name of the local bot that no peer uses".to_owned()
                    } else {
                        handles
                            .iter()
                            .map(|handle| format!("@{handle}"))
                            .collect::<Vec<_>>()
                            .join(" or ")
                    };
                    return Err(DispatchError::roster(
                        roster,
                        format!(
                            "'{raw_target}' is ambiguous: it names both a local profile and a registered peer. Use '{peer_name}/<agent>' for the peer, or {local} to reach it on this install."
                        ),
                    ));
                }
            }
            let delivery_id = self.next_id();
            let label = format!(
                "@{} on peer '{}'",
                peer_profile.as_deref().unwrap_or(&peer_name),
                peer_name
            );
            let api_key =
                resolve_peer_api_key(peer_config, &sender.profile_home, &roster.install_root)
                    .unwrap_or_default();
            let target = PeerTarget::from_config(peer_config, api_key);
            let origin = self.origin_clean();
            let author = TurnAuthor {
                id: bot_author_id(
                    &sender.profile_name,
                    (!origin.is_empty()).then_some(origin.as_str()),
                ),
                name: sender.handle.clone(),
                is_bot: true,
                hops: sender.chain_hops,
                origin: None,
            };
            let request = PeerDeliveryRequest {
                delivery_id: delivery_id.clone(),
                peer_name: peer_name.clone(),
                profile: peer_profile.clone(),
                message: message.to_owned(),
                author: Some(author.clone()),
                expects_reply,
                now: self.now(),
            };
            let outcome = self.peer_transport.deliver(&target, request).await;
            let mut tracked = TrackedDelivery {
                delivery_id: delivery_id.clone(),
                to: label.clone(),
                kind: "peer".to_owned(),
                status: "queued".to_owned(),
                expects_reply,
                author,
                message: message.to_owned(),
                reply: None,
                error: None,
                reason: None,
                detail: None,
                target_state: None,
                target_home: None,
                relay_root: None,
                peer_name: Some(peer_name.clone()),
                session_id: None,
                fan_out: fan_out_group.map(str::to_owned),
                created_at: self.now(),
                updated_at: self.now(),
            };
            match outcome {
                Ok(outcome) => {
                    let (_status, detail, session_id) = match outcome {
                        PeerDeliveryOutcome::Settled { reply, session_id } => {
                            self.settle(
                                &mut tracked,
                                "settled",
                                Some(reply),
                                None,
                                None,
                                None,
                                None,
                            );
                            tracked.session_id = session_id.clone();
                            self.track(tracked.clone());
                            ("settled", None, session_id)
                        }
                        PeerDeliveryOutcome::Queued {
                            status,
                            session_id,
                            detail,
                        } => {
                            let status = if status.is_empty() { "queued" } else { &status };
                            tracked.status = status.to_owned();
                            tracked.detail = Some(detail.clone());
                            tracked.session_id = session_id.clone();
                            tracked.updated_at = self.now();
                            self.track(tracked.clone());
                            ("queued", Some(detail), session_id)
                        }
                        PeerDeliveryOutcome::Pending { detail, session_id } => {
                            tracked.status = "pending".to_owned();
                            tracked.detail = Some(detail.clone());
                            tracked.session_id = session_id.clone();
                            tracked.updated_at = self.now();
                            self.track(tracked.clone());
                            ("pending", Some(detail), session_id)
                        }
                        PeerDeliveryOutcome::Failed { error, reason } => {
                            let reason = reason.unwrap_or_else(|| {
                                failure::classify_agent_error(&error).to_owned()
                            });
                            self.settle(
                                &mut tracked,
                                "failed",
                                None,
                                Some(error.clone()),
                                Some(reason),
                                None,
                                None,
                            );
                            ("failed", Some(error), None)
                        }
                        PeerDeliveryOutcome::Ambiguous { error } => {
                            self.settle(
                                &mut tracked,
                                "ambiguous",
                                None,
                                Some(error.clone()),
                                Some(failure::UNKNOWN.to_owned()),
                                None,
                                None,
                            );
                            ("ambiguous", Some(error), None)
                        }
                    };
                    let reply_delivery = if expects_reply {
                        "poll"
                    } else {
                        "notification"
                    };
                    let detail_text = if !expects_reply {
                        NOTIFY_ONLY_DETAIL.to_owned()
                    } else {
                        detail.unwrap_or_else(|| {
                            "Peer delivery accepted; poll the delivery status for the outcome. Do not resend.".to_owned()
                        })
                    };
                    Ok(DispatchAck {
                        to: label,
                        status: "queued".to_owned(),
                        delivery_id: Some(delivery_id),
                        expects_reply: Some(expects_reply),
                        reply_delivery: expects_reply.then(|| reply_delivery.to_owned()),
                        detail: Some(detail_text),
                        target_state: None,
                        session_id,
                        queued_at: Some(self.now() as i64),
                        error: None,
                        reason: None,
                    })
                }
                Err(error) => {
                    let reason = peer_error_reason(&error).to_owned();
                    let message = match error {
                        PeerError::UnknownPeer(message) => {
                            return Err(DispatchError::roster(roster, message));
                        }
                        PeerError::AcceptedPending { session_id, detail } => {
                            tracked.status = "pending".to_owned();
                            tracked.detail = Some(detail.clone());
                            tracked.session_id = Some(session_id.clone());
                            tracked.updated_at = self.now();
                            self.track(tracked);
                            return Ok(DispatchAck {
                                to: label,
                                status: "pending".to_owned(),
                                delivery_id: Some(delivery_id),
                                expects_reply: Some(expects_reply),
                                reply_delivery: expects_reply.then(|| "poll".to_owned()),
                                detail: Some(detail),
                                target_state: None,
                                session_id: Some(session_id),
                                queued_at: Some(self.now() as i64),
                                error: None,
                                reason: None,
                            });
                        }
                        PeerError::MissingKey(message) | PeerError::InvalidTarget(message) => {
                            message
                        }
                        PeerError::Unreachable(message) => {
                            format!("NOT sent: {message}")
                        }
                        PeerError::Rejected { error, .. } => error,
                        PeerError::Malformed(message) => message,
                    };
                    Err(DispatchError::new(message).with_reason(reason))
                }
            }
        } else {
            // Connection-qualified relay target takes precedence over a look-alike local name.
            if stripped.contains('@')
                && let Some(result) = self
                    .try_relay_delivery(
                        roster,
                        sender,
                        raw_target,
                        message,
                        expects_reply,
                        fan_out_group,
                    )
                    .await
            {
                return result;
            }
            let resolved = roster.resolve_local_name(raw_target);
            let is_local_shape = local_shape_re().is_match(raw_target);
            if resolved.is_none() && !is_local_shape && !raw_target.contains('@') {
                return Err(DispatchError::roster(
                    roster,
                    format!("Invalid target: {raw_target:?}."),
                ));
            }
            if resolved.is_none() || resolved.as_deref() == Some(roster.profile_name.as_str()) {
                if let Some(result) = self
                    .try_relay_delivery(
                        roster,
                        sender,
                        raw_target,
                        message,
                        expects_reply,
                        fan_out_group,
                    )
                    .await
                {
                    return result;
                }
                if resolved.as_deref() == Some(roster.profile_name.as_str()) {
                    return Err(DispatchError::new(
                        "You can't message yourself. Pick a teammate from the roster.",
                    ));
                }
                return Err(DispatchError::roster(
                    roster,
                    format!(
                        "No teammate named '{raw_target}' on this install, on a connected machine, or on a registered peer. Pick a name from the roster (roles are listed in your system prompt)."
                    ),
                ));
            }
            let resolved = resolved.expect("checked above");
            if sender
                .turn_author
                .as_ref()
                .is_some_and(|author| author.id == bot_author_id(&resolved, None))
            {
                return Err(DispatchError::new(format!(
                    "@{} messaged you this turn and your final response already goes back to them: put your reply in it instead of messaging them. Do not retry.",
                    roster.handle_for(&resolved)
                )));
            }
            let delivery_id = self.next_id();
            let label = format!("@{}", roster.handle_for(&resolved));
            let profile = roster
                .profiles
                .iter()
                .find(|profile| profile.name == resolved)
                .cloned();
            let target_home = profile
                .as_ref()
                .map(|profile| profile.home.clone())
                .unwrap_or_else(|| roster.install_root.join("profiles").join(&resolved));
            let author = sender.local_author();
            let request = LocalDmRequest {
                delivery_id: delivery_id.clone(),
                target_profile: resolved.clone(),
                target_home: target_home.clone(),
                message: message.to_owned(),
                author: author.clone(),
                expects_reply,
                now: self.now(),
            };
            let outcome = self.local_transport.deliver(request).await;
            let mut tracked = TrackedDelivery {
                delivery_id: delivery_id.clone(),
                to: label.clone(),
                kind: "local".to_owned(),
                status: "queued".to_owned(),
                expects_reply,
                author,
                message: message.to_owned(),
                reply: None,
                error: None,
                reason: None,
                detail: None,
                target_state: None,
                target_home: Some(target_home),
                relay_root: None,
                peer_name: None,
                session_id: None,
                fan_out: fan_out_group.map(str::to_owned),
                created_at: self.now(),
                updated_at: self.now(),
            };
            match outcome {
                Ok(LocalDmOutcome::Queued {
                    status,
                    target_state,
                }) => {
                    tracked.status = if status.is_empty() {
                        "queued".to_owned()
                    } else {
                        status
                    };
                    tracked.target_state = target_state.clone();
                    tracked.updated_at = self.now();
                    self.track(tracked);
                    let mut detail = "Durably queued for the live Bot Chat owner. Do NOT wait or resend; finish your turn.".to_owned();
                    if let Some(blocked) = blocked_detail(target_state.as_deref()) {
                        detail.push_str(&format!(
                            " {label} {blocked}, so its reply comes only after that: tell your user now."
                        ));
                    }
                    Ok(DispatchAck {
                        to: label,
                        status: "queued".to_owned(),
                        delivery_id: Some(delivery_id),
                        expects_reply: Some(expects_reply),
                        reply_delivery: expects_reply.then(|| "poll".to_owned()),
                        detail: Some(if expects_reply {
                            detail
                        } else {
                            NOTIFY_ONLY_DETAIL.to_owned()
                        }),
                        target_state,
                        session_id: None,
                        queued_at: Some(self.now() as i64),
                        error: None,
                        reason: None,
                    })
                }
                Ok(LocalDmOutcome::Settled { reply }) => {
                    self.settle(&mut tracked, "settled", reply, None, None, None, None);
                    Ok(DispatchAck {
                        to: label,
                        status: "queued".to_owned(),
                        delivery_id: Some(delivery_id),
                        expects_reply: Some(expects_reply),
                        reply_delivery: expects_reply.then(|| "poll".to_owned()),
                        detail: Some(if expects_reply {
                            "Delivered; poll the delivery status for the outcome.".to_owned()
                        } else {
                            NOTIFY_ONLY_DETAIL.to_owned()
                        }),
                        target_state: None,
                        session_id: None,
                        queued_at: Some(self.now() as i64),
                        error: None,
                        reason: None,
                    })
                }
                Ok(LocalDmOutcome::Failed { error, reason }) => {
                    tracked.status = "failed".to_owned();
                    tracked.error = Some(error.clone());
                    tracked.reason = Some(reason.clone());
                    tracked.updated_at = self.now();
                    self.track(tracked);
                    Err(DispatchError::new(format!(
                        "{error} — the message was NOT sent; it is safe to resend once the target is up."
                    ))
                    .with_reason(reason)
                    .with_delivery_id(delivery_id))
                }
                Err(error) => {
                    tracked.status = "failed".to_owned();
                    tracked.error = Some(error.clone());
                    tracked.updated_at = self.now();
                    self.track(tracked);
                    Err(DispatchError::new(format!(
                        "Delivery to {label} could not be started: {error}"
                    ))
                    .with_delivery_id(delivery_id))
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn try_relay_delivery(
        &self,
        roster: &BotRoster,
        sender: &SenderContext,
        raw_target: &str,
        message: &str,
        expects_reply: bool,
        fan_out_group: Option<&str>,
    ) -> Option<Result<DispatchAck, DispatchError>> {
        let store = RelayStore::new(&sender.profile_home, Arc::clone(&self.clock));
        let remote = read_remote_roster(&sender.profile_home);
        if remote.is_empty() {
            return None;
        }
        match store.resolve_remote_target(raw_target) {
            None => None,
            Some(RemoteTargetMatch::Ambiguous) => {
                let forms = matching_target_forms(raw_target, &remote, &roster.local_taken_forms());
                Some(Err(DispatchError::new(format!(
                    "'{raw_target}' exists on several connected machines — disambiguate with one of: {}.",
                    forms.join(", ")
                ))))
            }
            Some(RemoteTargetMatch::Found(target)) => {
                let envelope =
                    match store.enqueue(&target, message, &sender.profile_name, &sender.handle) {
                        Ok(envelope) => envelope,
                        Err(refused) => {
                            return Some(Err(
                                DispatchError::new(refused.message).with_reason(refused.reason)
                            ));
                        }
                    };
                let label = target.label();
                let delivery_id = envelope.id.clone();
                let mut tracked = TrackedDelivery {
                    delivery_id: delivery_id.clone(),
                    to: label.clone(),
                    kind: "relay".to_owned(),
                    status: "queued".to_owned(),
                    expects_reply,
                    author: sender.local_author(),
                    message: message.to_owned(),
                    reply: None,
                    error: None,
                    reason: None,
                    detail: None,
                    target_state: None,
                    target_home: None,
                    relay_root: Some(sender.profile_home.clone()),
                    peer_name: None,
                    session_id: None,
                    fan_out: fan_out_group.map(str::to_owned),
                    created_at: self.now(),
                    updated_at: self.now(),
                };
                tracked.detail = Some(if expects_reply {
                    format!(
                        "Message queued for {label}; poll the delivery status for the reply. Do NOT resend."
                    )
                } else {
                    NOTIFY_ONLY_DETAIL.to_owned()
                });
                let detail = tracked.detail.clone();
                self.track(tracked);
                Some(Ok(DispatchAck {
                    to: label,
                    status: "queued".to_owned(),
                    delivery_id: Some(delivery_id),
                    expects_reply: Some(expects_reply),
                    reply_delivery: expects_reply.then(|| "poll".to_owned()),
                    detail,
                    target_state: None,
                    session_id: None,
                    queued_at: Some(self.now() as i64),
                    error: None,
                    reason: None,
                }))
            }
        }
    }

    /// Cancel one of the caller's own local deliveries by `delivery_id`.
    pub async fn cancel_own_delivery(
        &self,
        roster: &BotRoster,
        sender: &SenderContext,
        raw_target: &str,
        delivery_id: &str,
    ) -> Result<Value, DispatchError> {
        let delivery_id = delivery_id.trim();
        if !valid_delivery_id(delivery_id) {
            return Err(DispatchError::new(
                "cancel takes the delivery_id from your own message_agent ack. Do not retry.",
            ));
        }
        let expected_author = bot_author_id(&sender.profile_name, None);
        let named = raw_target.trim().trim_start_matches('@');
        let resolved = if named.is_empty() {
            None
        } else {
            roster.resolve_local_name(named)
        };
        let homes: Vec<(String, PathBuf)> = if let Some(resolved) = resolved {
            roster
                .profiles
                .iter()
                .filter(|profile| profile.name == resolved)
                .map(|profile| (profile.name.clone(), profile.home.clone()))
                .collect()
        } else {
            roster
                .profiles
                .iter()
                .filter(|profile| profile.name != roster.profile_name)
                .map(|profile| (profile.name.clone(), profile.home.clone()))
                .collect()
        };
        let mut found: Option<(String, PathBuf, DeliveryReceipt)> = None;
        for (name, home) in &homes {
            match read_delivery_receipt(home, delivery_id) {
                Ok(Some(receipt)) => {
                    found = Some((name.clone(), home.clone(), receipt));
                    break;
                }
                Ok(None) => {}
                Err(_) => continue,
            }
        }
        let (home, receipt) = if let Some((_name, home, receipt)) = found {
            (home, receipt)
        } else if let Some(tracked) = self.tracked(delivery_id)
            && tracked.kind == "local"
            && let Some(home) = tracked.target_home.clone()
        {
            if tracked.author.id != expected_author {
                return Err(DispatchError::new(
                    "Only the agent that sent a request can cancel it. Do not retry.",
                ));
            }
            let disposition = self
                .local_transport
                .cancel(&home, delivery_id, &expected_author, self.now())
                .await
                .map_err(|error| DispatchError::new(format!("Cancel failed: {error}")))?;
            return Ok(match disposition {
                CancelDisposition::Cancelled => json!({
                    "status": "cancelled",
                    "delivery_id": delivery_id,
                    "detail": "Withdrawn before it ran (or before its automatic retry); it will not run.",
                }),
                CancelDisposition::Stopping => json!({
                    "status": "stopping",
                    "delivery_id": delivery_id,
                    "detail": "Its turn was running and was told to stop; its delivery process reports how it ended.",
                }),
                CancelDisposition::Finished { status } => json!({
                    "status": status,
                    "delivery_id": delivery_id,
                    "detail": "That request already finished; nothing to cancel.",
                }),
                CancelDisposition::NotFound => {
                    return Err(DispatchError::new(
                        "No request with that delivery_id to a teammate on this install (requests to another machine cannot be cancelled). Do not retry.",
                    ));
                }
            });
        } else {
            return Err(DispatchError::new(
                "No request with that delivery_id to a teammate on this install (requests to another machine cannot be cancelled). Do not retry.",
            ));
        };
        if receipt.author.as_ref().map(|author| author.id.as_str())
            != Some(expected_author.as_str())
        {
            return Err(DispatchError::new(
                "Only the agent that sent a request can cancel it. Do not retry.",
            ));
        }
        if is_terminal_status(&receipt.status) {
            return Ok(json!({
                "status": receipt.status,
                "delivery_id": delivery_id,
                "detail": "That request already finished; nothing to cancel.",
            }));
        }
        if receipt
            .admission_id
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .is_empty()
        {
            return Err(DispatchError::new(
                "That request has no admission to cancel (its outcome is unknown). Do not retry.",
            ));
        }
        let disposition = self
            .local_transport
            .cancel(&home, delivery_id, &expected_author, self.now())
            .await
            .map_err(|error| DispatchError::new(format!("Cancel failed: {error}")))?;
        if let Some(mut tracked) = self.tracked(delivery_id) {
            match &disposition {
                CancelDisposition::Cancelled => {
                    self.settle(
                        &mut tracked,
                        "cancelled",
                        None,
                        None,
                        Some(failure::CANCELLED.to_owned()),
                        None,
                        None,
                    );
                }
                CancelDisposition::Stopping => {
                    tracked.status = "stopping".to_owned();
                    tracked.updated_at = self.now();
                    self.track(tracked);
                }
                CancelDisposition::Finished { status } => {
                    let status = status.clone();
                    self.settle(&mut tracked, &status, None, None, None, None, None);
                }
                CancelDisposition::NotFound => {}
            }
        }
        Ok(match disposition {
            CancelDisposition::Cancelled => json!({
                "status": "cancelled",
                "delivery_id": delivery_id,
                "detail": "Withdrawn before it ran (or before its automatic retry); it will not run.",
            }),
            CancelDisposition::Stopping => json!({
                "status": "stopping",
                "delivery_id": delivery_id,
                "detail": "Its turn was running and was told to stop; its delivery process reports how it ended.",
            }),
            CancelDisposition::Finished { status } => json!({
                "status": status,
                "delivery_id": delivery_id,
                "detail": "That request already finished; nothing to cancel.",
            }),
            CancelDisposition::NotFound => {
                return Err(DispatchError::new(
                    "No request with that delivery_id to a teammate on this install (requests to another machine cannot be cancelled). Do not retry.",
                ));
            }
        })
    }

    /// Poll one delivery's current state (no sleeps): refreshes local receipts and relay replies,
    /// updates completion notices and returns the typed status.
    pub async fn poll_delivery(&self, delivery_id: &str) -> Option<DeliveryPoll> {
        let mut tracked = self.tracked(delivery_id.trim())?;
        let terminal = is_terminal_status(&tracked.status);
        if !terminal {
            match tracked.kind.as_str() {
                "local" => {
                    if let Some(home) = tracked.target_home.as_ref()
                        && let Ok(Some(receipt)) = self
                            .local_transport
                            .status(home, &tracked.delivery_id)
                            .await
                    {
                        let status = receipt_to_status(&receipt.status);
                        if status != tracked.status
                            || receipt.reply.is_some()
                            || receipt.error.is_some()
                        {
                            tracked.status = status.clone();
                            tracked.reply = receipt.reply.clone();
                            tracked.error = receipt.error.clone();
                            tracked.reason = receipt.reason.clone();
                            tracked.target_state = receipt.target_state.clone();
                            tracked.session_id = receipt.session_id.clone();
                            tracked.updated_at = self.now();
                            if is_terminal_status(&status) {
                                self.settle(
                                    &mut tracked,
                                    &status,
                                    receipt.reply.clone(),
                                    receipt.error.clone(),
                                    receipt.reason.clone(),
                                    None,
                                    receipt.target_state.clone(),
                                );
                            } else {
                                self.track(tracked.clone());
                            }
                        }
                    }
                }
                "relay" => {
                    if let Some(root) = tracked.relay_root.as_ref()
                        && let Some(reply) = super::relay::read_reply(root, &tracked.delivery_id)
                    {
                        if reply.error.trim().is_empty() {
                            self.settle(
                                &mut tracked,
                                "settled",
                                Some(reply.reply.clone()),
                                None,
                                None,
                                None,
                                None,
                            );
                        } else {
                            self.settle(
                                &mut tracked,
                                "failed",
                                None,
                                Some(reply.error.clone()),
                                Some(if reply.reason.is_empty() {
                                    failure::classify_agent_error(&reply.error).to_owned()
                                } else {
                                    reply.reason.clone()
                                }),
                                None,
                                None,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        let notice = self
            .notifications
            .notice_for_delivery(&tracked.delivery_id, tracked.fan_out.as_deref());
        let done = is_terminal_status(&tracked.status) || notice.is_some();
        Some(DeliveryPoll {
            delivery_id: tracked.delivery_id,
            status: tracked.status,
            reply: tracked.reply,
            error: tracked.error,
            reason: tracked.reason,
            detail: tracked.detail,
            target_state: tracked.target_state,
            completion: notice.map(|notice| notice.text),
            done,
        })
    }

    /// Deliver lifecycle status rows for one sender (read-only over local mailbox receipts).
    pub fn list_sender_deliveries(
        &self,
        roster: &BotRoster,
        sender: &str,
    ) -> Result<Vec<DeliveryStatusRow>, String> {
        list_sender_deliveries_with_profiles(
            &roster.install_root,
            sender,
            self.now(),
            None,
            Some(roster),
        )
    }

    pub fn take_completion(&self, delivery_id: &str) -> Option<CompletionNotice> {
        let tracked = self.tracked(delivery_id);
        self.notifications.take_notice_for_delivery(
            delivery_id,
            tracked
                .as_ref()
                .and_then(|tracked| tracked.fan_out.as_deref()),
        )
    }
}

impl Default for BotModeRuntime {
    fn default() -> Self {
        Self::system()
    }
}

/// Destination key used to deduplicate fan-out targets (`hermes` and `default` are one bot).
pub fn destination_key(name: &str, roster: &BotRoster) -> (String, String) {
    let name = name.trim().trim_start_matches('@');
    if let Some(captures) = peer_target_re().captures(name) {
        let peer = captures.get(1).map_or("", |m| m.as_str());
        let profile = captures.get(2).map_or("", |m| m.as_str());
        return (
            "peer".to_owned(),
            format!("{peer}/{profile}").to_lowercase(),
        );
    }
    let lower = name.to_lowercase();
    if roster.peers.contains_key(&lower) {
        return ("peer".to_owned(), format!("{lower}/").to_lowercase());
    }
    if name.contains('@') {
        return ("relay".to_owned(), lower);
    }
    if let Some(local) = roster.resolve_local_name(name) {
        return ("local".to_owned(), local);
    }
    ("unresolved".to_owned(), lower)
}

/// Split a comma-separated target list, deduplicating by destination. A friendly name that
/// itself contains a comma resolves whole and is not split.
pub fn split_targets(target: &str, roster: &BotRoster) -> Vec<String> {
    let raw = target.trim().trim_start_matches('@');
    if raw.is_empty() {
        return Vec::new();
    }
    if !raw.contains(',') || roster.resolve_local_name(raw).is_some() {
        return vec![raw.to_owned()];
    }
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut out = Vec::new();
    for part in raw.split(',') {
        let name = part.trim().trim_start_matches('@');
        if name.is_empty() {
            continue;
        }
        let key = destination_key(name, roster);
        if seen.insert(key) {
            out.push(name.to_owned());
        }
    }
    out
}

/// Build the request envelope body: message, then labelled constraints/reply-needed lines.
pub fn message_envelope(
    message: &str,
    constraints: Option<&str>,
    expecting: Option<&str>,
) -> String {
    let mut parts = vec![message.trim().to_owned()];
    let mut typed = Vec::new();
    if let Some(constraints) = constraints.map(str::trim).filter(|value| !value.is_empty()) {
        typed.push(format!("Constraints: {constraints}"));
    }
    if let Some(expecting) = expecting.map(str::trim).filter(|value| !value.is_empty()) {
        typed.push(format!("Reply needed: {expecting}"));
    }
    if !typed.is_empty() {
        parts.push(typed.join("\n"));
    }
    parts.join("\n\n")
}

/// Content for one target: signature + optional no-reply marker + body.
pub fn attributed_content(signature: &str, body: &str, expects_reply: bool) -> String {
    if expects_reply {
        format!("{signature} {body}")
    } else {
        format!("{signature} {NO_REPLY_MARKER} {body}")
    }
}

/// Bot Chat gate: on a managed install `message_agent` is only available in the canonical
/// "Bot Chat" session.
pub fn bot_chat_gate_error(roster: &BotRoster, session_title: Option<&str>) -> Option<String> {
    if !roster.managed_any() {
        return None;
    }
    if is_bot_chat_title(session_title) {
        None
    } else {
        Some(
            "message_agent is only available in a Bot Mode 'Bot Chat' session. This session is not one; do not retry."
                .to_owned(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::author::parse_turn_author;
    use crate::messaging::roster::BotProfile;

    fn roster() -> BotRoster {
        let tmp = PathBuf::from("/tmp/hermes-roster-test");
        let profiles = vec![
            BotProfile {
                name: "default".to_owned(),
                handle: "hermes".to_owned(),
                home: tmp.clone(),
                title: "Maia".to_owned(),
                display_name: String::new(),
                description: "Main".to_owned(),
                managed: true,
            },
            BotProfile {
                name: "researcher".to_owned(),
                handle: "researcher".to_owned(),
                home: tmp.join("profiles/researcher"),
                title: String::new(),
                display_name: "Researcher".to_owned(),
                description: "Reads things".to_owned(),
                managed: true,
            },
        ];
        BotRoster::from_profiles(tmp.clone(), &tmp, profiles)
    }

    #[test]
    fn outcome_lines_and_combined_summary() {
        let settled = DeliveryOutcome {
            to: "@beta".to_owned(),
            status: "settled".to_owned(),
            reply: Some("x".to_owned()),
            ..Default::default()
        };
        assert_eq!(outcome_line("@beta", &settled), "@beta answered.");
        let empty = DeliveryOutcome {
            to: "@beta".to_owned(),
            status: "settled".to_owned(),
            reply: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(
            outcome_line("@beta", &empty),
            "@beta finished its turn without replying."
        );
        let queued = DeliveryOutcome {
            to: "@beta".to_owned(),
            status: "claimed".to_owned(),
            target_state: Some("unreachable".to_owned()),
            ..Default::default()
        };
        assert!(
            outcome_line("@beta", &queued)
                .starts_with("@beta never answered within the wait: its gateway is not reachable.")
        );
        let ambiguous = DeliveryOutcome {
            to: "@gamma".to_owned(),
            status: "ambiguous".to_owned(),
            error: Some("outcome unknown".to_owned()),
            ..Default::default()
        };
        assert!(outcome_line("@gamma", &ambiguous).contains("do not resend"));
        let failed_safe = DeliveryOutcome {
            to: "@gamma".to_owned(),
            status: "failed".to_owned(),
            error: Some("x — the message was NOT sent".to_owned()),
            ..Default::default()
        };
        assert!(outcome_line("@gamma", &failed_safe).ends_with("you may resend."));
        let cancelled = DeliveryOutcome {
            to: "@gamma".to_owned(),
            status: "cancelled".to_owned(),
            ..Default::default()
        };
        assert_eq!(
            outcome_line("@gamma", &cancelled),
            "@gamma never answered: the request was cancelled."
        );
        let summary = combined_summary(&[
            DeliveryOutcome {
                to: "@gamma".to_owned(),
                status: "pending".to_owned(),
                detail: Some("No outcome".to_owned()),
                ..Default::default()
            },
            settled,
        ]);
        assert!(summary.starts_with("@beta answered. @gamma never answered within the wait"));
    }

    #[test]
    fn completion_registry_groups_fanout_into_one_notice() {
        let registry = CompletionRegistry::new();
        let a = DeliveryOutcome {
            delivery_id: "a".to_owned(),
            to: "@a".to_owned(),
            status: "settled".to_owned(),
            reply: Some("done".to_owned()),
            ..Default::default()
        };
        let b = DeliveryOutcome {
            delivery_id: "b".to_owned(),
            to: "@b".to_owned(),
            status: "failed".to_owned(),
            error: Some("boom".to_owned()),
            ..Default::default()
        };
        registry.settle(a.clone(), Some("fanout-1"));
        assert!(
            registry
                .notice_for_delivery("a", Some("fanout-1"))
                .is_none()
        );
        registry.finalize_group("fanout-1", vec!["a".to_owned(), "b".to_owned()]);
        assert!(
            registry
                .notice_for_delivery("a", Some("fanout-1"))
                .is_none()
        );
        registry.settle(b.clone(), Some("fanout-1"));
        let notice = registry.notice_for_delivery("a", Some("fanout-1")).unwrap();
        assert!(notice.combined);
        assert!(notice.text.starts_with("@a answered."));
        assert!(notice.text.contains("@b never answered: boom."));
        assert!(registry.take_notice("fanout-1").is_some());
        assert!(
            registry
                .notice_for_delivery("a", Some("fanout-1"))
                .is_none()
        );
    }

    #[test]
    fn delivery_status_states_and_failed_visibility() {
        assert_eq!(delivery_state("settled", None, None), None);
        assert_eq!(delivery_state("failed", None, None), Some("failed"));
        assert_eq!(delivery_state("ambiguous", None, None), Some("failed"));
        assert_eq!(
            delivery_state("queued", Some("started"), None),
            Some("working")
        );
        assert_eq!(
            delivery_state("claimed", Some("started"), Some("clarify")),
            Some("waiting_on_you")
        );
        assert_eq!(
            delivery_state("queued", Some("unknown"), None),
            Some("failed")
        );
        assert_eq!(delivery_state("queued", None, None), Some("queued"));
        assert_eq!(delivery_state("claimed", None, None), Some("claimed"));
        assert!(failed_visible(1000.0, 1000.0));
        assert!(!failed_visible(
            1000.0 + FAILED_VISIBLE_SECONDS + 1.0,
            1000.0
        ));
    }

    #[test]
    fn preview_strips_signature_and_splits_targets() {
        assert_eq!(
            delivery_preview("Message from 🤖 hermes (@hermes):  hello   world "),
            "hello world"
        );
        let roster = roster();
        assert_eq!(
            split_targets("hermes, RESEARCHER", &roster),
            vec!["hermes", "RESEARCHER"]
        );
        assert_eq!(split_targets("@hermes, @default", &roster), vec!["hermes"]);
        assert_eq!(split_targets("QA, Release", &roster), vec!["QA", "Release"]);
    }

    #[test]
    fn local_receipt_roundtrip_and_sender_status_listing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".hermes");
        let writer_home = root.join("profiles/writer");
        let reader_home = root.join("profiles/reader");
        for home in [&root, &writer_home, &reader_home] {
            fs::create_dir_all(home).unwrap();
            fs::write(home.join("config.yaml"), "{}\n").unwrap();
        }
        fs::write(
            writer_home.join("profile.yaml"),
            "ui_meta:\n  hermes-bots:\n    shape: cloud\n",
        )
        .unwrap();
        let roster = super::super::roster::discover_roster(&writer_home);
        let sender = SenderContext::from_roster(&roster, &writer_home);
        let id = "a".repeat(32);
        let receipt = DeliveryReceipt {
            delivery_id: id.clone(),
            status: "queued".to_owned(),
            message: "Message from 🤖 Writer (@writer): hi".to_owned(),
            author: Some(sender.local_author()),
            admission_id: Some("adm".to_owned()),
            profile_home: Some(reader_home.to_string_lossy().into_owned()),
            session_id: Some("bot-chat".to_owned()),
            created_at: Some(500.0),
            expects_reply: Some(true),
            ..Default::default()
        };
        write_delivery_receipt(&reader_home, &receipt).unwrap();
        let rows =
            list_sender_deliveries_with_profiles(&root, "writer", 1000.0, None, Some(&roster))
                .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].delivery_id, id);
        assert_eq!(rows[0].target, "reader");
        assert_eq!(rows[0].state, "queued");
        assert_eq!(rows[0].preview, "hi");
        // Malformed exact-id reads fail closed.
        let broken_path = receipt_path(&reader_home, &"b".repeat(32));
        fs::create_dir_all(broken_path.parent().unwrap()).unwrap();
        fs::write(&broken_path, "\"oops\"").unwrap();
        assert!(read_delivery_receipt(&reader_home, &"b".repeat(32)).is_err());
        // Failed drops after visibility window; terminal settled drops.
        let mut failed = receipt.clone();
        failed.delivery_id = "c".repeat(32);
        failed.status = "failed".to_owned();
        failed.completed_at = Some(600.0);
        failed.reason = Some("runtime_offline".to_owned());
        write_delivery_receipt(&reader_home, &failed).unwrap();
        let rows =
            list_sender_deliveries_with_profiles(&root, "writer", 601.0, None, Some(&roster))
                .unwrap();
        let failed_row = rows
            .iter()
            .find(|row| row.delivery_id == failed.delivery_id)
            .unwrap();
        assert_eq!(failed_row.state, "failed");
        assert_eq!(failed_row.reason.as_deref(), Some("runtime_offline"));
        let rows = list_sender_deliveries_with_profiles(
            &root,
            "writer",
            600.0 + FAILED_VISIBLE_SECONDS + 1.0,
            None,
            Some(&roster),
        )
        .unwrap();
        assert!(rows.iter().all(|row| row.delivery_id != failed.delivery_id));
        assert_eq!(receipt_to_status("canonical"), "queued");
    }

    #[test]
    fn local_file_transport_creates_bot_chat_and_cancels_only_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".hermes");
        let sender_home = root.join("profiles/writer");
        let target_home = root.join("profiles/reader");
        for home in [&root, &sender_home, &target_home] {
            fs::create_dir_all(home).unwrap();
            fs::write(home.join("config.yaml"), "{}\n").unwrap();
        }
        fs::write(
            sender_home.join("profile.yaml"),
            "ui_meta:\n  hermes-bots:\n    shape: cloud\n",
        )
        .unwrap();
        fs::write(
            target_home.join("profile.yaml"),
            "ui_meta:\n  hermes-bots:\n    shape: cloud\n",
        )
        .unwrap();
        let roster = super::super::roster::discover_roster(&sender_home);
        let sender = SenderContext::from_roster(&roster, &sender_home);
        let clock = Arc::new(hermes_runtime::clock::FakeClock::new(1000.0));
        let runtime =
            BotModeRuntime::new(clock).with_roster_source(Arc::new(StaticRoster(roster.clone())));
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let ack = runtime
                .dispatch_target(
                    &roster,
                    &sender,
                    "reader",
                    "Message from 🤖 Writer (@writer): hi",
                    true,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(ack.status, "queued");
            assert_eq!(ack.to, "@reader");
            let id = ack.delivery_id.unwrap();
            let receipt = read_delivery_receipt(&target_home, &id).unwrap().unwrap();
            assert_eq!(receipt.status, "queued");
            assert!(receipt.session_id.is_some());
            // Another sender cannot cancel.
            let mut stranger = sender.clone();
            stranger.profile_name = "other".to_owned();
            let refused = runtime
                .cancel_own_delivery(&roster, &stranger, "reader", &id)
                .await
                .unwrap_err();
            assert!(refused.message.contains("Only the agent that sent"));
            // Owner cancels queued request.
            let cancelled = runtime
                .cancel_own_delivery(&roster, &sender, "reader", &id)
                .await
                .unwrap();
            assert_eq!(cancelled["status"], "cancelled");
            // Terminal request reports finished.
            let again = runtime
                .cancel_own_delivery(&roster, &sender, "reader", &id)
                .await
                .unwrap();
            assert_eq!(again["status"], "cancelled");
            let poll = runtime.poll_delivery(&id).await.unwrap();
            assert_eq!(poll.status, "cancelled");
            assert!(poll.done);
        });
    }

    struct StaticRoster(BotRoster);
    impl RosterSource for StaticRoster {
        fn discover(&self, _profile_home: &Path) -> Result<BotRoster, String> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn author_helpers_are_reused() {
        let author =
            parse_turn_author(&json!({"id": "bot:writer", "name": "Writer", "is_bot": true}))
                .unwrap();
        assert_eq!(author.id, "bot:writer");
    }
}
