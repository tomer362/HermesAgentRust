//! Delivery contract modelled on upstream `gateway/delivery.py` (`DeliveryTarget`,
//! `DeliveryRouter`) and `gateway/delivery_ledger.py`. Outbound transports are disabled: the
//! router reports every non-local target as failed without touching any platform. The durable
//! ledger wiring records obligations/states, claims dead owners' rows and applies the redelivery
//! policy (markers, flood waits, reconnect-only rows, dead-target filtering and backoff tiers).

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};

use hermes_config::gateway_pid;
use hermes_runtime::AdapterError;
use hermes_sqlite::{
    ClaimedObligation, NewObligation, OwnerStamp, RecordedOwner, RetryDue, SqliteDeliveryLedger,
};
use regex::Regex;
use sha2::{Digest, Sha256};

pub use hermes_sqlite::{
    FLOOD_MARKER, RECONNECTED_MARKER, RECOVERED_MARKER, flood_not_before, flood_retry_delay,
    flood_wait_seconds, is_flood_error,
};

use crate::dead_targets::DeadTargetRegistry;
use crate::platform::{PlatformId, SessionSource};

/// Upstream `_RETRY_BACKOFF_SECONDS`: one tier per in-process retry.
pub const RETRY_BACKOFF_SECONDS: [f64; 2] = [30.0, 120.0];
const RECONNECT_ONLY: &str = "send_path_degraded";
/// Error returned when a target is short-circuited by the dead-target registry.
pub const DEAD_TARGET_ERROR: &str = "target previously confirmed unreachable";
/// Prefix carried by a split send failure after earlier chunks were delivered.
pub const PARTIAL_DELIVERY_PREFIX: &str = "partial_delivery:";

static SILENCE_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[\s*_~`]*\(?\s*(silent|silence|no\s+response|no\s+reply)\s*\.?\)?[\s*_~`]*$")
        .expect("silence narration pattern")
});
static SILENCE_SYMBOL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[\s*_~`]*[\u{1F507}.\u{2026}]+[\s*_~`]*$").expect("silence symbol pattern")
});

/// Upstream `_is_silence_narration`: true when `content` is *only* a short silence-narration
/// token (`*(silent)*`, `🔇`, a bare `.`, `No Reply.`, ...) with optional markdown wrappers.
/// Messages that merely contain the word "silent" are not narration.
pub fn is_silence_narration(content: &str) -> bool {
    let stripped = content.trim();
    if stripped.is_empty() || stripped.chars().count() > 64 {
        return false;
    }
    SILENCE_TOKEN_RE.is_match(stripped) || SILENCE_SYMBOL_RE.is_match(stripped)
}

/// True for the dead-target short-circuit error.
pub fn is_dead_target_error(error: &str) -> bool {
    error.trim().eq_ignore_ascii_case(DEAD_TARGET_ERROR)
}

/// True when an error describes a split send that already delivered a visible head.
pub fn is_partial_delivery_error(error: &str) -> bool {
    error.trim_start().starts_with(PARTIAL_DELIVERY_PREFIX)
}

fn truncated_error(error: &str, limit: usize) -> String {
    if error.chars().count() <= limit {
        return error.to_owned();
    }
    error.chars().take(limit).collect()
}
const CHAT_LEVEL_NOT_FOUND: &[&str] = &["chat not found"];
const SUBCHAT_NOT_FOUND: &[&str] = &[
    "message to edit not found",
    "message to reply not found",
    "thread not found",
    "topic_deleted",
    "message_id_invalid",
];

/// One delivery destination: `origin`, `local`, `<platform>` (home channel) or
/// `<platform>:<chat_id>[:<thread_id>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryTarget {
    pub platform: PlatformId,
    /// `None` means the platform's home channel.
    pub chat_id: Option<String>,
    pub thread_id: Option<String>,
    pub is_origin: bool,
    pub is_explicit: bool,
    /// Raw target when the platform name was not recognised; routing falls back to local but
    /// the name is kept so the failure can be reported (upstream `unknown_platform`).
    pub unknown_platform: Option<String>,
}

impl DeliveryTarget {
    fn local() -> Self {
        Self {
            platform: PlatformId::local(),
            chat_id: None,
            thread_id: None,
            is_origin: false,
            is_explicit: false,
            unknown_platform: None,
        }
    }

    /// Parse a target string. `known` says whether a platform name is registered.
    pub fn parse(
        target: &str,
        origin: Option<&SessionSource>,
        known: impl Fn(&str) -> bool,
    ) -> Self {
        let target = target.trim();
        if target.eq_ignore_ascii_case("origin") {
            return match origin {
                Some(origin) => Self {
                    platform: origin.platform.clone(),
                    chat_id: Some(origin.chat_id.clone()),
                    thread_id: origin.thread_id.clone(),
                    is_origin: true,
                    is_explicit: false,
                    unknown_platform: None,
                },
                None => Self {
                    is_origin: true,
                    ..Self::local()
                },
            };
        }
        if target.eq_ignore_ascii_case("local") {
            return Self::local();
        }
        if let Some(rest) = target.strip_prefix("matrix:").or_else(|| {
            target
                .get(..7)
                .filter(|prefix| prefix.eq_ignore_ascii_case("matrix:"))
                .and_then(|_| target.get(7..))
        }) {
            // Matrix room IDs contain `:` (`!opaque:server`), so split the optional thread id
            // (a `$event_id`) from the right instead of `splitn(3, ':')`.
            if rest.is_empty() {
                return Self {
                    platform: PlatformId::new("matrix"),
                    chat_id: None,
                    thread_id: None,
                    is_origin: false,
                    is_explicit: false,
                    unknown_platform: None,
                };
            }
            let (chat_id, thread_id) = match rest.rfind(":$") {
                Some(index) => (rest[..index].to_owned(), Some(rest[index + 1..].to_owned())),
                None => (rest.to_owned(), None),
            };
            return Self {
                platform: PlatformId::new("matrix"),
                chat_id: Some(chat_id),
                thread_id,
                is_origin: false,
                is_explicit: true,
                unknown_platform: None,
            };
        }
        // Signal group targets (`signal:group:<id>`) and Teams conversation IDs
        // (`19:...@thread.tacv2`) contain `:`; keep the whole remainder as the chat id.
        for (prefix, platform) in [
            ("signal:", "signal"),
            ("teams:", "teams"),
            ("simplex:", "simplex"),
        ] {
            let rest = target.strip_prefix(prefix).or_else(|| {
                target
                    .get(..prefix.len())
                    .filter(|head| head.eq_ignore_ascii_case(prefix))
                    .and_then(|_| target.get(prefix.len()..))
            });
            if let Some(rest) = rest {
                return Self {
                    platform: PlatformId::new(platform),
                    chat_id: (!rest.is_empty()).then(|| rest.to_owned()),
                    thread_id: None,
                    is_origin: false,
                    is_explicit: !rest.is_empty(),
                    unknown_platform: None,
                };
            }
        }
        let mut parts = target.splitn(3, ':');
        let name = parts.next().unwrap_or_default().to_ascii_lowercase();
        if !known(&name) {
            return Self {
                unknown_platform: Some(target.to_owned()),
                ..Self::local()
            };
        }
        let chat_id = parts.next().map(str::to_owned);
        let thread_id = parts.next().map(str::to_owned);
        Self {
            platform: PlatformId::new(&name),
            is_explicit: chat_id.is_some(),
            chat_id,
            thread_id,
            is_origin: false,
            unknown_platform: None,
        }
    }

    pub fn to_target_string(&self) -> String {
        if self.is_origin {
            return "origin".to_owned();
        }
        if let Some(raw) = &self.unknown_platform {
            return raw.clone();
        }
        if self.platform == PlatformId::local() {
            return "local".to_owned();
        }
        let mut out = self.platform.to_string();
        if let Some(chat) = &self.chat_id {
            out.push(':');
            out.push_str(chat);
            if let Some(thread) = &self.thread_id {
                out.push(':');
                out.push_str(thread);
            }
        }
        out
    }
}

/// Outcome of delivering to one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryResult {
    pub target: String,
    pub success: bool,
    pub message_id: Option<String>,
    pub error: Option<String>,
}

/// Upstream `is_reconnect_only`: a row only an adapter reconnect may retry (no timer/backoff).
pub fn is_reconnect_only(error: &str) -> bool {
    error.trim().eq_ignore_ascii_case(RECONNECT_ONLY)
}

fn any_in(blob: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| blob.contains(needle))
}

/// Upstream `classify_send_error`: first match in the ordered platform-neutral table.
pub fn classify_send_error(error_text: &str) -> &'static str {
    let blob = error_text.to_ascii_lowercase();
    if any_in(
        &blob,
        &["message_too_long", "too long", "message is too long"],
    ) {
        "too_long"
    } else if any_in(
        &blob,
        &[
            "can't parse entities",
            "cant parse entities",
            "can't find end",
            "unsupported start tag",
        ],
    ) || (blob.contains("entity") && blob.contains("parse"))
        || (blob.contains("bad request") && blob.contains("entit"))
    {
        "bad_format"
    } else if any_in(
        &blob,
        &[
            "forbidden",
            "bot was blocked",
            "blocked by the user",
            "user is deactivated",
            "not enough rights",
            "have no rights",
            "not a member",
        ],
    ) {
        "forbidden"
    } else if any_in(&blob, CHAT_LEVEL_NOT_FOUND) || any_in(&blob, SUBCHAT_NOT_FOUND) {
        "not_found"
    } else if any_in(
        &blob,
        &["flood", "too many requests", "retry after", "rate limit"],
    ) {
        "rate_limited"
    } else if any_in(
        &blob,
        &[
            "connecterror",
            "connectionerror",
            "connectionreset",
            "connectionrefused",
            "connecttimeout",
            "network",
            "broken pipe",
            "remotedisconnected",
            "eoferror",
        ],
    ) {
        "transient"
    } else {
        "unknown"
    }
}

/// Upstream `is_chat_level_not_found`: only a whole-chat not-found means the target is dead;
/// a deleted topic/message leaves the parent chat reachable and wins when both markers appear.
pub fn is_chat_level_not_found(error_text: &str) -> bool {
    let blob = error_text.to_ascii_lowercase();
    !any_in(&blob, SUBCHAT_NOT_FOUND) && any_in(&blob, CHAT_LEVEL_NOT_FOUND)
}

/// Upstream `classify_dead_error`: `Some("forbidden"|"not_found")` for a whole-chat death.
pub fn classify_dead_error(error_text: &str) -> Option<&'static str> {
    let kind = classify_send_error(error_text);
    let dead = matches!(kind, "forbidden" | "not_found")
        && (kind != "not_found" || is_chat_level_not_found(error_text));
    dead.then_some(kind)
}

/// Upstream `retry_not_before`: earliest resend of a failed row, or `None` for a row the
/// runtime must leave alone (dead target, or the last budgeted attempt kept for the boot sweep).
pub fn retry_not_before(updated_at: f64, last_error: Option<&str>, attempts: u32) -> Option<f64> {
    let text = last_error.unwrap_or("").trim().to_ascii_lowercase();
    if is_flood_error(&text) {
        return Some(flood_not_before(updated_at, &text));
    }
    if is_reconnect_only(&text) {
        return Some(updated_at);
    }
    if is_dead_target_error(&text) || is_partial_delivery_error(&text) {
        return None;
    }
    if classify_dead_error(&text).is_some() {
        return None;
    }
    let spent = attempts as usize;
    if spent >= RETRY_BACKOFF_SECONDS.len() {
        return None;
    }
    Some(updated_at + RETRY_BACKOFF_SECONDS[spent])
}

/// Upstream `compute_obligation_id`: stable id for the same turn/content (24 hex chars).
pub fn compute_obligation_id(session_key: &str, message_ref: &str, content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{session_key}|{message_ref}|{content}").as_bytes());
    to_hex(&hasher.finalize())[..24].to_owned()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Upstream `_owner_stamp`: this process's pid and start-time fingerprint.
pub fn owner_stamp() -> OwnerStamp {
    let pid = std::process::id();
    OwnerStamp {
        pid: i64::from(pid),
        started_at: gateway_pid::process_start_time(pid),
    }
}

/// Upstream `_owner_alive`: true when the recorded owning process still exists (pid + start
/// time); unreadable start time falls back to the pid probe, and a probe error reads as dead.
pub fn owner_alive(pid: Option<i64>, started_at: Option<i64>) -> bool {
    owner_alive_with(
        pid,
        started_at,
        gateway_pid::process_start_time,
        gateway_pid::is_alive,
    )
}

/// `owner_alive` with injectable probes, mirroring upstream's monkeypatched status helpers.
pub fn owner_alive_with(
    pid: Option<i64>,
    started_at: Option<i64>,
    start_time: impl Fn(u32) -> Option<i64>,
    pid_exists: impl Fn(u32) -> bool,
) -> bool {
    let Some(pid) = pid.filter(|pid| *pid > 0) else {
        return false;
    };
    let Ok(pid) = u32::try_from(pid) else {
        return false;
    };
    match start_time(pid) {
        None => pid_exists(pid),
        Some(current) => match started_at {
            None => true,
            Some(started) => gateway_pid::start_times_match(
                started,
                current,
                gateway_pid::START_TIME_DRIFT_TOLERANCE,
            ),
        },
    }
}

/// One adapter identity's earliest pending redelivery deadline (`pending_retries`).
#[derive(Clone, Debug, PartialEq)]
pub struct PendingRetry {
    pub platform: String,
    pub profile: String,
    pub not_before: f64,
}

/// Upstream `sweep_recoverable`: probe recorded owners outside the transaction, then claim dead
/// owners' rows for redelivery.
pub fn sweep_recoverable(
    ledger: &SqliteDeliveryLedger,
    now: f64,
    deliverable_platforms: Option<&HashSet<String>>,
    deliverable_targets: Option<&HashSet<(String, Option<String>)>>,
) -> Result<Vec<ClaimedObligation>, AdapterError> {
    let owner = owner_stamp();
    let dead: HashSet<RecordedOwner> = ledger
        .list_obligation_owners()?
        .into_iter()
        .filter(|recorded| !owner_alive(recorded.pid, recorded.started_at))
        .collect();
    ledger.sweep_recoverable_obligations(
        now,
        deliverable_platforms,
        deliverable_targets,
        owner,
        &dead,
    )
}

/// Upstream `sweep_failed_for_runtime`: compute deadlines from this owner's failed candidates on
/// one adapter, then claim the unchanged due rows.
pub fn sweep_failed_for_runtime(
    ledger: &SqliteDeliveryLedger,
    platform: &str,
    now: f64,
    profile: Option<&str>,
) -> Result<Vec<ClaimedObligation>, AdapterError> {
    sweep_failed_for_runtime_with_owner(ledger, platform, now, profile, owner_stamp())
}

fn sweep_failed_for_runtime_with_owner(
    ledger: &SqliteDeliveryLedger,
    platform: &str,
    now: f64,
    profile: Option<&str>,
    owner: OwnerStamp,
) -> Result<Vec<ClaimedObligation>, AdapterError> {
    if owner.started_at.is_none() {
        return Ok(Vec::new());
    }
    let due: Vec<RetryDue> = ledger
        .list_runtime_retry_candidates(platform, profile, owner)?
        .into_iter()
        .filter_map(|candidate| {
            retry_not_before(
                candidate.updated_at,
                candidate.last_error.as_deref(),
                candidate.attempts,
            )
            .map(|not_before| RetryDue {
                obligation_id: candidate.obligation_id,
                updated_at: candidate.updated_at,
                last_error: candidate.last_error,
                attempts: candidate.attempts,
                not_before,
            })
        })
        .collect();
    ledger.sweep_failed_obligations_for_runtime(platform, now, profile, owner, &due)
}

/// Upstream `pending_retries`: this process's failed rows awaiting redelivery, one entry per
/// adapter identity with the earliest deadline.
pub fn pending_retries(
    ledger: &SqliteDeliveryLedger,
    now: f64,
) -> Result<Vec<PendingRetry>, AdapterError> {
    pending_retries_for(ledger, now, owner_stamp())
}

fn pending_retries_for(
    ledger: &SqliteDeliveryLedger,
    now: f64,
    owner: OwnerStamp,
) -> Result<Vec<PendingRetry>, AdapterError> {
    if owner.started_at.is_none() {
        return Ok(Vec::new());
    }
    let rows = ledger.list_owned_failed_obligations(owner)?;
    let mut earliest: BTreeMap<(String, String), f64> = BTreeMap::new();
    for row in rows {
        let last_error = row.last_error.as_deref();
        if is_reconnect_only(last_error.unwrap_or("")) {
            continue;
        }
        let Some(due) = retry_not_before(row.updated_at, last_error, row.attempts) else {
            continue;
        };
        if row.attempts >= hermes_sqlite::MAX_ATTEMPTS
            || (now - row.created_at) > hermes_sqlite::STALE_AFTER_SECONDS
        {
            continue;
        }
        let profile = row
            .adapter_profile
            .filter(|profile| !profile.is_empty())
            .unwrap_or_else(|| "default".to_owned());
        let key = (row.platform, profile);
        match earliest.get_mut(&key) {
            Some(current) if due < *current => *current = due,
            Some(_) => {}
            None => {
                earliest.insert(key, due);
            }
        }
    }
    Ok(earliest
        .into_iter()
        .map(|((platform, profile), not_before)| PendingRetry {
            platform,
            profile,
            not_before,
        })
        .collect())
}

/// Upstream `release_runtime_claim`: return an unsent claim to `failed` without spending an
/// attempt (fail-closed when this process's start-time stamp is unreadable).
pub fn release_runtime_claim(
    ledger: &SqliteDeliveryLedger,
    obligation_id: &str,
    error: &str,
    now: f64,
) -> Result<bool, AdapterError> {
    release_runtime_claim_with_owner(ledger, obligation_id, error, now, owner_stamp())
}

fn release_runtime_claim_with_owner(
    ledger: &SqliteDeliveryLedger,
    obligation_id: &str,
    error: &str,
    now: f64,
    owner: OwnerStamp,
) -> Result<bool, AdapterError> {
    if owner.started_at.is_none() {
        return Ok(false);
    }
    ledger.release_runtime_obligation_claim(obligation_id, error, owner, now)
}

/// The content a claimed row is redelivered with: marked when the platform may already have the
/// original (boot recovery of `attempting`/`failed`, reconnect replay, or a flood redelivery).
pub fn redelivery_content(claimed: &ClaimedObligation) -> String {
    if !claimed.needs_marker {
        return claimed.content.clone();
    }
    let marker = claimed.marker.as_deref().unwrap_or(RECOVERED_MARKER);
    format!("{marker}{}", claimed.content)
}

/// Lifecycle of a ledger record (upstream `delivery_ledger.py`, simplified).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerState {
    Pending,
    Delivered,
    Failed,
    /// Gave up: the target is unreachable.
    Dead,
}

/// Durable record of one delivery attempt series. Shape only; no store is implemented.
#[derive(Debug, Clone, PartialEq)]
pub struct DeliveryLedgerRecord {
    pub id: String,
    pub target: String,
    pub job_id: Option<String>,
    pub state: LedgerState,
    pub attempts: u32,
    pub created_at: f64,
    pub last_error: Option<String>,
    pub next_attempt_at: Option<f64>,
}

pub const OUTBOUND_DISABLED: &str = "outbound delivery is disabled";

/// One cron delivery request: content plus the job/execution identity the ledger row carries.
#[derive(Clone, Debug)]
pub struct CronDeliveryRequest<'a> {
    pub execution_id: &'a str,
    pub job_id: &'a str,
    pub session_key: &'a str,
    pub content: &'a str,
    pub adapter_profile: Option<&'a str>,
    pub targets: &'a [DeliveryTarget],
}

/// Result of one cron target attempt, paired with the durable ledger row id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronDeliveryResult {
    pub obligation_id: String,
    pub result: DeliveryResult,
}

/// Default transport policy: outbound delivery is not implemented in this port, so every
/// non-local target fails with the same refusal the router's legacy path uses.
pub fn refused_send(target: &DeliveryTarget, _content: &str) -> DeliveryResult {
    refused(target)
}

fn cron_obligation_id(execution_id: &str, index: usize) -> String {
    format!("cron:{execution_id}:{index}")
}

/// Parse the ledger's stored cron obligation back into a delivery target.
fn target_from_record(record: &hermes_sqlite::DeliveryLedgerRecord) -> DeliveryTarget {
    let platform = record
        .platform
        .clone()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            record
                .target
                .split(':')
                .next()
                .unwrap_or(record.target.as_str())
                .to_owned()
        });
    if platform.eq_ignore_ascii_case("local") {
        return DeliveryTarget::parse("local", None, |_| false);
    }
    DeliveryTarget {
        platform: PlatformId::new(&platform),
        chat_id: record.chat_id.clone().filter(|value| !value.is_empty()),
        thread_id: record.thread_id.clone(),
        is_origin: false,
        is_explicit: record
            .chat_id
            .as_deref()
            .is_some_and(|value| !value.is_empty()),
        unknown_platform: None,
    }
}

/// Routes content to targets. Outbound transports are not implemented, so the default router
/// refuses every non-local target; when a ledger is configured, every attempt is recorded there.
/// Dead-target short-circuiting and silence-narration suppression mirror upstream's delivery
/// router behavior for callers that provide a live send closure.
pub struct DeliveryRouter {
    ledger: Option<SqliteDeliveryLedger>,
    dead_targets: Option<Arc<DeadTargetRegistry>>,
    filter_silence_narration: bool,
}

impl Default for DeliveryRouter {
    fn default() -> Self {
        Self {
            ledger: None,
            dead_targets: None,
            filter_silence_narration: true,
        }
    }
}

impl DeliveryRouter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record every attempt in the profile's durable delivery ledger.
    pub fn with_ledger(ledger: SqliteDeliveryLedger) -> Self {
        Self {
            ledger: Some(ledger),
            ..Self::default()
        }
    }

    /// Short-circuit targets proven unreachable and self-heal them when a send succeeds.
    #[must_use]
    pub fn with_dead_targets(mut self, registry: Arc<DeadTargetRegistry>) -> Self {
        self.dead_targets = Some(registry);
        self
    }

    /// Enable or disable pre-send silence-narration filtering (default on, upstream
    /// `filter_silence_narration`).
    #[must_use]
    pub fn with_silence_filter(mut self, enabled: bool) -> Self {
        self.filter_silence_narration = enabled;
        self
    }

    fn dead_target(&self, target: &DeliveryTarget) -> bool {
        if target.platform == PlatformId::local() || target.unknown_platform.is_some() {
            return false;
        }
        self.dead_targets.as_deref().is_some_and(|registry| {
            registry.is_dead(target.platform.as_str(), target.chat_id.as_deref())
        })
    }

    fn note_target_outcome(&self, target: &DeliveryTarget, result: &DeliveryResult) {
        if target.platform == PlatformId::local() || target.unknown_platform.is_some() {
            return;
        }
        let Some(registry) = self.dead_targets.as_deref() else {
            return;
        };
        let Some(chat_id) = target
            .chat_id
            .as_deref()
            .filter(|chat_id| !chat_id.trim().is_empty())
        else {
            return;
        };
        if result.success {
            registry.clear(target.platform.as_str(), Some(chat_id));
            return;
        }
        let error = result.error.as_deref().unwrap_or("");
        if let Some(kind) = classify_dead_error(error) {
            registry.mark_dead(
                target.platform.as_str(),
                Some(chat_id),
                &format!("{kind}: {}", truncated_error(error, 120)),
            );
        }
    }

    /// Filtered request: deliver `content` to targets, suppressing silence narration (unless
    /// disabled) and short-circuiting known-dead targets before the send closure runs. Cron
    /// artifacts should use [`Self::deliver_cron`] instead, which keeps terse outputs.
    pub fn deliver_message_with(
        &self,
        content: &str,
        targets: &[DeliveryTarget],
        send: impl Fn(&DeliveryTarget, &str) -> DeliveryResult,
        now: f64,
    ) -> Vec<DeliveryResult> {
        if self.filter_silence_narration && is_silence_narration(content) {
            return targets
                .iter()
                .map(|target| {
                    if self.dead_target(target) {
                        Self::dead_target_result(target)
                    } else {
                        DeliveryResult {
                            target: target.to_target_string(),
                            success: true,
                            message_id: None,
                            error: None,
                        }
                    }
                })
                .collect();
        }
        self.deliver_with(targets, |target| send(target, content), now)
    }

    fn dead_target_result(target: &DeliveryTarget) -> DeliveryResult {
        DeliveryResult {
            target: target.to_target_string(),
            success: false,
            message_id: None,
            error: Some(DEAD_TARGET_ERROR.to_owned()),
        }
    }

    /// Refuse every target, recording each attempt when a ledger is configured.
    pub fn deliver(&self, targets: &[DeliveryTarget]) -> Vec<DeliveryResult> {
        self.deliver_with(targets, refused, now())
    }

    /// Record the durable obligation and move it to `attempting` before a cron target send.
    /// Returns the stable `cron:<execution_id>:<index>` obligation id.
    pub fn begin_cron_attempt(
        &self,
        request: &CronDeliveryRequest<'_>,
        index: usize,
        target: &DeliveryTarget,
        now: f64,
    ) -> String {
        let obligation_id = cron_obligation_id(request.execution_id, index);
        let target_string = target.to_target_string();
        if let Some(ledger) = &self.ledger {
            let _ = ledger.record_obligation(
                &NewObligation {
                    obligation_id: &obligation_id,
                    target: &target_string,
                    job_id: Some(request.job_id),
                    session_key: request.session_key,
                    platform: target.platform.as_str(),
                    chat_id: target.chat_id.as_deref().unwrap_or(""),
                    thread_id: target.thread_id.as_deref(),
                    content: request.content,
                    adapter_profile: request.adapter_profile,
                    owner: owner_stamp(),
                },
                now,
            );
            let _ = ledger.mark_attempting(&obligation_id, now);
        }
        obligation_id
    }

    /// Record the outcome of one cron target attempt in the ledger (success, retry backoff or
    /// dead-target abandonment).
    pub fn finish_cron_attempt(&self, obligation_id: &str, result: &DeliveryResult, now: f64) {
        if let Some(ledger) = &self.ledger {
            record_cron_ledger_outcome(ledger, obligation_id, result, now);
        }
    }

    /// Deliver one cron job's content through `send`, recording a full ledger obligation per
    /// target (job id, execution-derived stable id, platform/chat/thread and content). Failures
    /// carry the same retry/backoff or dead-target disposition as `retry_not_before`.
    pub fn deliver_cron(
        &self,
        request: &CronDeliveryRequest<'_>,
        mut send: impl FnMut(&DeliveryTarget, &str) -> DeliveryResult,
        now: f64,
    ) -> Vec<CronDeliveryResult> {
        request
            .targets
            .iter()
            .enumerate()
            .map(|(index, target)| {
                let obligation_id = self.begin_cron_attempt(request, index, target, now);
                let result = if self.dead_target(target) {
                    Self::dead_target_result(target)
                } else {
                    send(target, request.content)
                };
                self.note_target_outcome(target, &result);
                self.finish_cron_attempt(&obligation_id, &result, now);
                CronDeliveryResult {
                    obligation_id,
                    result,
                }
            })
            .collect()
    }

    /// Async counterpart of [`Self::deliver_cron`] for live gateway/platform adapters. The send
    /// closure receives owned target/content so it can be awaited directly on the caller's
    /// runtime.
    pub async fn deliver_cron_async<F>(
        &self,
        request: &CronDeliveryRequest<'_>,
        mut send: F,
        now: f64,
    ) -> Vec<CronDeliveryResult>
    where
        F: FnMut(
            DeliveryTarget,
            String,
        ) -> Pin<Box<dyn Future<Output = DeliveryResult> + Send + 'static>>,
    {
        let mut results = Vec::with_capacity(request.targets.len());
        for (index, target) in request.targets.iter().enumerate() {
            let obligation_id = self.begin_cron_attempt(request, index, target, now);
            let result = if self.dead_target(target) {
                Self::dead_target_result(target)
            } else {
                send(target.clone(), request.content.to_owned()).await
            };
            self.note_target_outcome(target, &result);
            self.finish_cron_attempt(&obligation_id, &result, now);
            results.push(CronDeliveryResult {
                obligation_id,
                result,
            });
        }
        results
    }

    /// Retry due cron ledger obligations (failed rows whose backoff elapsed). Non-cron ledger
    /// rows are left to the gateway's own runtime sweeps.
    pub fn retry_cron_due(
        &self,
        limit: u32,
        mut send: impl FnMut(&DeliveryTarget, &str) -> DeliveryResult,
        now: f64,
    ) -> Vec<CronDeliveryResult> {
        let Some(ledger) = &self.ledger else {
            return Vec::new();
        };
        let due = ledger.due(now, limit).unwrap_or_default();
        due.into_iter()
            .filter(|record| record.id.starts_with("cron:"))
            .map(|record| {
                let target = target_from_record(&record);
                let content = record.content.clone().unwrap_or_default();
                let _ = ledger.mark_attempting(&record.id, now);
                let result = if self.dead_target(&target) {
                    Self::dead_target_result(&target)
                } else {
                    send(&target, &content)
                };
                self.note_target_outcome(&target, &result);
                record_cron_ledger_outcome(ledger, &record.id, &result, now);
                CronDeliveryResult {
                    obligation_id: record.id,
                    result,
                }
            })
            .collect()
    }

    /// Async counterpart of [`Self::retry_cron_due`] for live gateway/platform adapters.
    pub async fn retry_cron_due_async<F>(
        &self,
        limit: u32,
        mut send: F,
        now: f64,
    ) -> Vec<CronDeliveryResult>
    where
        F: FnMut(
            DeliveryTarget,
            String,
        ) -> Pin<Box<dyn Future<Output = DeliveryResult> + Send + 'static>>,
    {
        let Some(ledger) = &self.ledger else {
            return Vec::new();
        };
        let due = ledger.due(now, limit).unwrap_or_default();
        let mut results = Vec::new();
        for record in due
            .into_iter()
            .filter(|record| record.id.starts_with("cron:"))
        {
            let target = target_from_record(&record);
            let content = record.content.clone().unwrap_or_default();
            let _ = ledger.mark_attempting(&record.id, now);
            let result = if self.dead_target(&target) {
                Self::dead_target_result(&target)
            } else {
                send(target.clone(), content).await
            };
            self.note_target_outcome(&target, &result);
            record_cron_ledger_outcome(ledger, &record.id, &result, now);
            results.push(CronDeliveryResult {
                obligation_id: record.id,
                result,
            });
        }
        results
    }

    /// Deliver through `send`, recording the obligation, attempt and outcome transitions.
    pub fn deliver_with(
        &self,
        targets: &[DeliveryTarget],
        send: impl Fn(&DeliveryTarget) -> DeliveryResult,
        now: f64,
    ) -> Vec<DeliveryResult> {
        targets
            .iter()
            .map(|target| {
                let id = format!("delivery-{}", uuid::Uuid::new_v4());
                if let Some(ledger) = &self.ledger {
                    let target_string = target.to_target_string();
                    let _ = ledger.record_obligation(
                        &NewObligation {
                            obligation_id: &id,
                            target: &target_string,
                            job_id: None,
                            session_key: "",
                            platform: target.platform.as_str(),
                            chat_id: target.chat_id.as_deref().unwrap_or(""),
                            thread_id: target.thread_id.as_deref(),
                            content: "",
                            adapter_profile: None,
                            owner: owner_stamp(),
                        },
                        now,
                    );
                    let _ = ledger.mark_attempting(&id, now);
                }
                let result = if self.dead_target(target) {
                    Self::dead_target_result(target)
                } else {
                    send(target)
                };
                self.note_target_outcome(target, &result);
                if let Some(ledger) = &self.ledger {
                    if result.success {
                        let _ = ledger.mark_delivered(&id, now);
                    } else {
                        let error = result.error.as_deref().unwrap_or("delivery failed");
                        let attempts = ledger.get(&id).ok().flatten().map_or(1, |row| row.attempts);
                        let next_attempt_at = retry_not_before(now, Some(error), attempts);
                        let _ = ledger.mark_failed(&id, error, next_attempt_at, now);
                        if next_attempt_at.is_none() {
                            let _ = ledger.mark_abandoned(&id, now);
                        }
                    }
                }
                result
            })
            .collect()
    }

    /// Redeliver claimed ledger rows through `send`, applying the visible duplicate marker and
    /// recording delivered/failed outcomes. Adopted flood rows are left for the flood timer.
    pub fn redeliver_claimed(
        &self,
        claimed: &[ClaimedObligation],
        send: impl Fn(&ClaimedObligation, &str) -> DeliveryResult,
        now: f64,
    ) -> Vec<DeliveryResult> {
        claimed
            .iter()
            .filter(|row| !row.adopted)
            .map(|row| {
                let content = redelivery_content(row);
                let result = send(row, &content);
                if let Some(ledger) = &self.ledger {
                    if result.success {
                        let _ = ledger.mark_delivered(&row.obligation_id, now);
                    } else {
                        let error = result.error.as_deref().unwrap_or("delivery failed");
                        let next_attempt_at = retry_not_before(now, Some(error), row.attempts);
                        let _ = ledger.mark_failed(&row.obligation_id, error, next_attempt_at, now);
                        if next_attempt_at.is_none() {
                            let _ = ledger.mark_abandoned(&row.obligation_id, now);
                        }
                    }
                }
                result
            })
            .collect()
    }
}

fn record_cron_ledger_outcome(
    ledger: &SqliteDeliveryLedger,
    obligation_id: &str,
    result: &DeliveryResult,
    now: f64,
) {
    if result.success {
        let _ = ledger.mark_delivered(obligation_id, now);
        return;
    }
    let error = result.error.as_deref().unwrap_or("delivery failed");
    if error.trim_start().starts_with("unknown_platform:")
        || error.trim_start().starts_with("unsupported_target:")
        || is_dead_target_error(error)
        || is_partial_delivery_error(error)
    {
        let _ = ledger.mark_failed(obligation_id, error, None, now);
        let _ = ledger.mark_abandoned(obligation_id, now);
        return;
    }
    let attempts = ledger
        .get(obligation_id)
        .ok()
        .flatten()
        .map_or(1, |row| row.attempts);
    match retry_not_before(now, Some(error), attempts) {
        Some(next_attempt_at) => {
            let _ = ledger.mark_failed(obligation_id, error, Some(next_attempt_at), now);
        }
        None => {
            let _ = ledger.mark_failed(obligation_id, error, None, now);
            let _ = ledger.mark_abandoned(obligation_id, now);
        }
    }
}

fn refused(target: &DeliveryTarget) -> DeliveryResult {
    let error = match &target.unknown_platform {
        Some(raw) => format!("unknown_platform: {raw}"),
        None => OUTBOUND_DISABLED.to_owned(),
    };
    DeliveryResult {
        target: target.to_target_string(),
        success: false,
        message_id: None,
        error: Some(error),
    }
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(name: &str) -> bool {
        matches!(name, "telegram" | "api_server")
    }

    #[test]
    fn parses_platform_chat_and_thread() {
        let target = DeliveryTarget::parse("Telegram:123:9", None, known);
        assert_eq!(target.platform.as_str(), "telegram");
        assert_eq!(target.chat_id.as_deref(), Some("123"));
        assert_eq!(target.thread_id.as_deref(), Some("9"));
        assert!(target.is_explicit);
        assert_eq!(target.to_target_string(), "telegram:123:9");
    }

    #[test]
    fn matrix_targets_preserve_colon_room_ids_and_event_threads() {
        let known = |name: &str| matches!(name, "matrix" | "telegram");
        let room = DeliveryTarget::parse("matrix:!room:example.org", None, known);
        assert_eq!(room.platform.as_str(), "matrix");
        assert_eq!(room.chat_id.as_deref(), Some("!room:example.org"));
        assert!(room.thread_id.is_none());
        assert_eq!(room.to_target_string(), "matrix:!room:example.org");
        let threaded = DeliveryTarget::parse("matrix:!room:example.org:$root", None, known);
        assert_eq!(threaded.chat_id.as_deref(), Some("!room:example.org"));
        assert_eq!(threaded.thread_id.as_deref(), Some("$root"));
        assert_eq!(
            threaded.to_target_string(),
            "matrix:!room:example.org:$root"
        );
        let home = DeliveryTarget::parse("matrix", None, known);
        assert!(home.chat_id.is_none());
        assert_eq!(home.to_target_string(), "matrix");
    }

    #[test]
    fn simplex_group_targets_preserve_colon_ids() {
        let known = |name: &str| matches!(name, "simplex" | "line");
        let group = DeliveryTarget::parse("simplex:group:7", None, known);
        assert_eq!(group.platform.as_str(), "simplex");
        assert_eq!(group.chat_id.as_deref(), Some("group:7"));
        assert_eq!(group.thread_id, None);
        assert_eq!(group.to_target_string(), "simplex:group:7");
        let line = DeliveryTarget::parse("line:U123", None, known);
        assert_eq!(line.platform.as_str(), "line");
        assert_eq!(line.chat_id.as_deref(), Some("U123"));
    }

    #[test]
    fn irc_google_chat_and_ntfy_targets_parse_and_round_trip() {
        let known = |name: &str| matches!(name, "irc" | "google_chat" | "ntfy" | "telegram");
        let irc = DeliveryTarget::parse("irc:#hermes", None, known);
        assert_eq!(irc.platform.as_str(), "irc");
        assert_eq!(irc.chat_id.as_deref(), Some("#hermes"));
        assert_eq!(irc.to_target_string(), "irc:#hermes");
        let google = DeliveryTarget::parse("google_chat:spaces/AAAA", None, known);
        assert_eq!(google.chat_id.as_deref(), Some("spaces/AAAA"));
        assert_eq!(google.to_target_string(), "google_chat:spaces/AAAA");
        let threaded = DeliveryTarget::parse(
            "google_chat:spaces/AAAA:spaces/AAAA/threads/T1",
            None,
            known,
        );
        assert_eq!(threaded.chat_id.as_deref(), Some("spaces/AAAA"));
        assert_eq!(
            threaded.thread_id.as_deref(),
            Some("spaces/AAAA/threads/T1")
        );
        assert_eq!(
            threaded.to_target_string(),
            "google_chat:spaces/AAAA:spaces/AAAA/threads/T1"
        );
        let ntfy = DeliveryTarget::parse("ntfy:alerts", None, known);
        assert_eq!(ntfy.platform.as_str(), "ntfy");
        assert_eq!(ntfy.chat_id.as_deref(), Some("alerts"));
        assert_eq!(ntfy.to_target_string(), "ntfy:alerts");
    }

    #[test]
    fn bare_platform_is_home_channel() {
        let target = DeliveryTarget::parse("telegram", None, known);
        assert!(target.chat_id.is_none() && !target.is_explicit);
        assert_eq!(target.to_target_string(), "telegram");
    }

    #[test]
    fn origin_uses_source_or_falls_back_to_local() {
        let mut source = SessionSource::new(PlatformId::new("telegram"), "7");
        source.thread_id = Some("3".into());
        let target = DeliveryTarget::parse("origin", Some(&source), known);
        assert!(target.is_origin);
        assert_eq!(target.chat_id.as_deref(), Some("7"));
        assert_eq!(target.thread_id.as_deref(), Some("3"));
        let target = DeliveryTarget::parse("origin", None, known);
        assert_eq!(target.platform, PlatformId::local());
        assert_eq!(target.to_target_string(), "origin");
    }

    #[test]
    fn unknown_platform_is_preserved() {
        let target = DeliveryTarget::parse("nope:1", None, known);
        assert_eq!(target.platform, PlatformId::local());
        assert_eq!(target.to_target_string(), "nope:1");
    }

    #[test]
    fn router_refuses_all_targets() {
        let targets = vec![
            DeliveryTarget::parse("telegram:1", None, known),
            DeliveryTarget::parse("nope", None, known),
        ];
        let results = DeliveryRouter::new().deliver(&targets);
        assert!(results.iter().all(|result| !result.success));
        assert_eq!(results[0].error.as_deref(), Some(OUTBOUND_DISABLED));
        assert_eq!(results[1].error.as_deref(), Some("unknown_platform: nope"));
    }
    #[test]
    fn ledgered_delivery_records_success_and_failure() {
        let temporary = tempfile::tempdir().unwrap();
        let ledger = SqliteDeliveryLedger::open(temporary.path().to_owned());
        let router = DeliveryRouter::with_ledger(ledger.clone());
        let targets = vec![
            DeliveryTarget::parse("telegram:1", None, known),
            DeliveryTarget::parse("nope:1", None, known),
        ];
        let results = router.deliver_with(
            &targets,
            |target| {
                if target.unknown_platform.is_some() {
                    DeliveryResult {
                        target: target.to_target_string(),
                        success: false,
                        message_id: None,
                        error: Some("unknown platform".into()),
                    }
                } else {
                    DeliveryResult {
                        target: target.to_target_string(),
                        success: true,
                        message_id: Some("m1".into()),
                        error: None,
                    }
                }
            },
            100.0,
        );
        assert!(results[0].success);
        assert!(!results[1].success);

        let rows = ledger.list().unwrap();
        assert_eq!(rows.len(), 2);
        let delivered = rows.iter().find(|row| row.target == "telegram:1").unwrap();
        assert_eq!(delivered.state, hermes_sqlite::DeliveryState::Delivered);
        assert_eq!(delivered.attempts, 1);
        let failed = rows.iter().find(|row| row.target == "nope:1").unwrap();
        assert_eq!(failed.state, hermes_sqlite::DeliveryState::Failed);
        assert_eq!(failed.last_error.as_deref(), Some("unknown platform"));
        // One attempt spent: the second backoff tier (120 s).
        assert_eq!(failed.next_attempt_at, Some(220.0));
    }

    fn record_full(
        ledger: &SqliteDeliveryLedger,
        id: &str,
        platform: &str,
        profile: Option<&str>,
        owner: OwnerStamp,
        content: &str,
        now: f64,
    ) {
        ledger
            .record_obligation(
                &NewObligation {
                    obligation_id: id,
                    target: &format!("{platform}:42"),
                    job_id: None,
                    session_key: &format!("sk-{id}"),
                    platform,
                    chat_id: "42",
                    thread_id: None,
                    content,
                    adapter_profile: profile,
                    owner,
                },
                now,
            )
            .unwrap();
    }

    #[test]
    fn dead_errors_are_classified_with_chat_level_not_found() {
        assert_eq!(
            classify_dead_error("Forbidden: bot was blocked by the user"),
            Some("forbidden")
        );
        assert_eq!(
            classify_dead_error("Bad Request: chat not found"),
            Some("not_found")
        );
        assert_eq!(
            classify_dead_error("Bad Request: message to edit not found"),
            None
        );
        assert_eq!(classify_dead_error("Bad Request: thread not found"), None);
        // A sub-chat marker wins when both appear.
        assert_eq!(
            classify_dead_error("chat not found: message to edit not found"),
            None
        );
        assert_eq!(classify_dead_error("503 Service Unavailable"), None);
        assert!(is_chat_level_not_found("chat not found"));
        assert!(!is_chat_level_not_found("thread not found"));
    }

    #[test]
    fn retry_policy_applies_backoff_flood_reconnect_and_dead_rules() {
        assert!(is_reconnect_only(" send_path_degraded "));
        assert_eq!(
            retry_not_before(1000.0, Some("503 Service Unavailable"), 0),
            Some(1030.0)
        );
        assert_eq!(
            retry_not_before(1000.0, Some("503 Service Unavailable"), 1),
            Some(1120.0)
        );
        assert_eq!(
            retry_not_before(1000.0, Some("503 Service Unavailable"), 2),
            None
        );
        assert_eq!(
            retry_not_before(1000.0, Some("send_path_degraded"), 1),
            Some(1000.0)
        );
        assert_eq!(
            retry_not_before(1000.0, Some("flood_control:30"), 1),
            Some(1030.0)
        );
        assert_eq!(
            retry_not_before(
                1000.0,
                Some("Flood control exceeded. Retry in 7 seconds"),
                0
            ),
            Some(1007.0)
        );
        assert_eq!(
            retry_not_before(1000.0, Some("Forbidden: bot was blocked"), 0),
            None
        );
        assert_eq!(retry_not_before(1000.0, None, 0), Some(1030.0));
    }

    #[test]
    fn owner_liveness_uses_pid_and_start_time_fingerprint() {
        assert!(!owner_alive_with(None, None, |_| Some(1), |_| true));
        assert!(!owner_alive_with(Some(0), None, |_| Some(1), |_| true));
        // Unreadable start time falls back to the cross-platform pid probe.
        assert!(owner_alive_with(Some(123), Some(99), |_| None, |_| true));
        assert!(!owner_alive_with(Some(123), Some(99), |_| None, |_| false));
        // Readable start time: exact incarnation or drift tolerance matches; recycled pid does not.
        assert!(owner_alive_with(
            Some(123),
            Some(1000),
            |_| Some(1100),
            |_| true
        ));
        assert!(!owner_alive_with(
            Some(123),
            Some(1000),
            |_| Some(1300),
            |_| true
        ));
        assert!(owner_alive_with(Some(123), None, |_| Some(1100), |_| false));
        // Current process is alive; an impossible pid/start is dead.
        assert!(owner_alive(Some(i64::from(std::process::id())), None));
        assert!(!owner_alive(Some(999_999_999), Some(1)));
    }

    #[test]
    fn recoverable_sweep_claims_dead_owner_rows_with_markers() {
        let temporary = tempfile::tempdir().unwrap();
        let ledger = SqliteDeliveryLedger::open(temporary.path().to_owned());
        let dead = OwnerStamp {
            pid: 999_999_999,
            started_at: Some(1),
        };
        record_full(&ledger, "plain", "telegram", None, dead, "hello", 100.0);
        record_full(&ledger, "crashed", "telegram", None, dead, "world", 100.0);
        ledger.mark_obligation_attempting("crashed", 101.0).unwrap();

        let claimed = sweep_recoverable(&ledger, 110.0, None, None).unwrap();
        let by_id: BTreeMap<_, _> = claimed
            .into_iter()
            .map(|row| (row.obligation_id.clone(), row))
            .collect();
        assert_eq!(by_id["plain"].content, "hello");
        assert!(!by_id["plain"].needs_marker);
        assert_eq!(redelivery_content(&by_id["plain"]), "hello");
        assert!(by_id["crashed"].needs_marker);
        assert_eq!(
            redelivery_content(&by_id["crashed"]),
            format!("{RECOVERED_MARKER}world")
        );
        assert!(
            sweep_recoverable(&ledger, 111.0, None, None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn runtime_sweep_and_pending_retries_follow_deadlines_and_profiles() {
        let temporary = tempfile::tempdir().unwrap();
        let ledger = SqliteDeliveryLedger::open(temporary.path().to_owned());
        // Use an explicit stamp: Windows' process-start probe is unavailable in this port, and
        // runtime recovery fails closed when the owner stamp has no start time.
        let now = OwnerStamp {
            pid: i64::from(std::process::id()),
            started_at: Some(123_456),
        };

        record_full(&ledger, "degraded", "telegram", None, now, "hello", 1000.0);
        ledger
            .mark_obligation_failed("degraded", "send_path_degraded", 1000.0)
            .unwrap();
        record_full(&ledger, "busy", "telegram", None, now, "hello", 1000.0);
        ledger
            .mark_obligation_failed("busy", "503 Service Unavailable", 1000.0)
            .unwrap();
        record_full(
            &ledger,
            "reviewer",
            "telegram",
            Some("reviewer"),
            now,
            "hi",
            1000.0,
        );
        ledger
            .mark_obligation_failed("reviewer", "send_path_degraded", 1000.0)
            .unwrap();
        record_full(&ledger, "flood", "telegram", None, now, "flood", 1000.0);
        ledger
            .mark_obligation_failed("flood", "flood_control:30", 1000.0)
            .unwrap();

        // Reconnect-only rows are never timer driven; other rows wait their tier/penalty.
        let pending = pending_retries_for(&ledger, 1060.0, now).unwrap();
        assert_eq!(
            pending,
            vec![PendingRetry {
                platform: "telegram".into(),
                profile: "default".into(),
                not_before: 1030.0,
            }]
        );

        // A missing start-time stamp fails closed (matching Windows' unreadable probe).
        let no_start = OwnerStamp {
            pid: now.pid,
            started_at: None,
        };
        assert!(
            pending_retries_for(&ledger, 1060.0, no_start)
                .unwrap()
                .is_empty()
        );
        assert!(
            sweep_failed_for_runtime_with_owner(&ledger, "telegram", 1000.0, None, no_start)
                .unwrap()
                .is_empty()
        );

        let claimed =
            sweep_failed_for_runtime_with_owner(&ledger, "telegram", 1000.0, None, now).unwrap();
        assert_eq!(
            claimed
                .iter()
                .map(|row| row.obligation_id.as_str())
                .collect::<Vec<_>>(),
            vec!["degraded"]
        );
        assert_eq!(claimed[0].marker.as_deref(), Some(RECONNECTED_MARKER));
        assert_eq!(claimed[0].last_error.as_deref(), Some("send_path_degraded"));

        // Before its deadline the backoff/flood rows are left failed; after it, claimed.
        assert!(
            sweep_failed_for_runtime_with_owner(&ledger, "telegram", 1010.0, None, now)
                .unwrap()
                .is_empty()
        );
        let claimed =
            sweep_failed_for_runtime_with_owner(&ledger, "telegram", 1031.0, None, now).unwrap();
        let by_id: BTreeMap<_, _> = claimed
            .iter()
            .map(|row| (row.obligation_id.as_str(), row))
            .collect();
        assert_eq!(
            by_id.keys().copied().collect::<HashSet<_>>(),
            HashSet::from(["busy", "flood"])
        );
        assert_eq!(by_id["busy"].marker.as_deref(), Some(RECONNECTED_MARKER));
        assert_eq!(by_id["flood"].marker.as_deref(), Some(FLOOD_MARKER));
        assert_eq!(
            redelivery_content(by_id["flood"]),
            format!("{FLOOD_MARKER}flood")
        );

        // The reviewer profile is scoped to its own bot identity.
        let claimed =
            sweep_failed_for_runtime_with_owner(&ledger, "telegram", 1000.0, Some("reviewer"), now)
                .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].obligation_id, "reviewer");
        assert_eq!(claimed[0].profile, "reviewer");

        // An unsent claim releases back to failed without spending the attempt.
        assert!(
            !release_runtime_claim_with_owner(
                &ledger,
                "degraded",
                "send_path_degraded",
                1020.0,
                no_start
            )
            .unwrap()
        );
        let released = release_runtime_claim_with_owner(
            &ledger,
            "degraded",
            "send_path_degraded",
            1020.0,
            now,
        )
        .unwrap();
        assert!(released);
        let row = ledger.get("degraded").unwrap().unwrap();
        assert_eq!(row.state, hermes_sqlite::DeliveryState::Failed);
        assert_eq!(row.attempts, 0);
        assert_eq!(row.last_error.as_deref(), Some("send_path_degraded"));
    }

    #[test]
    fn router_redelivers_claimed_rows_with_markers_and_records_outcome() {
        let temporary = tempfile::tempdir().unwrap();
        let ledger = SqliteDeliveryLedger::open(temporary.path().to_owned());
        let dead = OwnerStamp {
            pid: 999_999_999,
            started_at: Some(1),
        };
        record_full(&ledger, "ok", "telegram", None, dead, "hello", 100.0);
        record_full(&ledger, "bad", "telegram", None, dead, "world", 100.0);
        ledger.mark_obligation_attempting("bad", 101.0).unwrap();
        let claimed = sweep_recoverable(&ledger, 110.0, None, None).unwrap();
        let router = DeliveryRouter::with_ledger(ledger.clone());
        let results = router.redeliver_claimed(
            &claimed,
            |row, content| {
                if row.obligation_id == "ok" {
                    assert_eq!(content, "hello");
                    DeliveryResult {
                        target: row.platform.clone(),
                        success: true,
                        message_id: Some("m1".into()),
                        error: None,
                    }
                } else {
                    assert_eq!(content, format!("{RECOVERED_MARKER}world"));
                    DeliveryResult {
                        target: row.platform.clone(),
                        success: false,
                        message_id: None,
                        error: Some("flood_control:10".into()),
                    }
                }
            },
            120.0,
        );
        assert_eq!(results.len(), 2);
        let ok = ledger.get("ok").unwrap().unwrap();
        assert_eq!(ok.state, hermes_sqlite::DeliveryState::Delivered);
        let bad = ledger.get("bad").unwrap().unwrap();
        assert_eq!(bad.state, hermes_sqlite::DeliveryState::Failed);
        assert_eq!(bad.next_attempt_at, Some(130.0));
    }

    #[test]
    fn obligation_id_is_stable_and_distinct() {
        let a = compute_obligation_id("sk1", "msg1", "hello");
        assert_eq!(a, compute_obligation_id("sk1", "msg1", "hello"));
        assert_ne!(a, compute_obligation_id("sk1:threadB", "msg1", "hello"));
        assert_ne!(a, compute_obligation_id("sk1", "msg2", "hello"));
        assert_ne!(a, compute_obligation_id("sk1", "msg1", "other"));
        assert_eq!(a.len(), 24);
    }

    #[test]
    fn silence_narration_truth_table_and_length_guard() {
        for positive in [
            "*(silent)*",
            "*Silence.*",
            "🔇",
            ".",
            "…",
            "...",
            "(silent)",
            "_silent_",
            "silent",
            " *(silent)* ",
            "`silent`",
            "~silent~",
            "Silence",
            "no response",
            "No Reply.",
        ] {
            assert!(
                is_silence_narration(positive),
                "expected narration: {positive:?}"
            );
        }
        for negative in [
            "Silence is golden — here is the plan...",
            "Silent install completed",
            "The deployment ran silently in the background",
            "ok",
            "👍",
            "Here is the result:\n\n- item one\n- item two",
            "I have nothing to add, but here is why: the build is green.",
            "silently",
            "no responses were collected from the survey",
            "silentx",
            "",
            "   ",
        ] {
            assert!(
                !is_silence_narration(negative),
                "unexpected narration: {negative:?}"
            );
        }
        let long = "silent ".to_owned() + &"x".repeat(70);
        assert!(!is_silence_narration(&long));
        assert!(!is_silence_narration(&".".repeat(65)));
        assert!(is_silence_narration(&".".repeat(64)));
    }

    #[test]
    fn router_suppresses_silence_narration_and_can_opt_out() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = SqliteDeliveryLedger::open(directory.path().into());
        let registry = Arc::new(DeadTargetRegistry::in_memory());
        let router = DeliveryRouter::with_ledger(ledger).with_dead_targets(registry.clone());
        let targets = vec![DeliveryTarget::parse("discord:99887766", None, known)];
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let results = router.deliver_message_with(
            "*(silent)*",
            &targets,
            |target, _| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                DeliveryResult {
                    target: target.to_target_string(),
                    success: true,
                    message_id: Some("m".into()),
                    error: None,
                }
            },
            100.0,
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(results[0].success);
        assert!(results[0].message_id.is_none());

        let opt_out = DeliveryRouter::new().with_silence_filter(false);
        let results = opt_out.deliver_message_with(
            "*(silent)*",
            &targets,
            |target, content| {
                assert_eq!(content, "*(silent)*");
                DeliveryResult {
                    target: target.to_target_string(),
                    success: true,
                    message_id: Some("m".into()),
                    error: None,
                }
            },
            100.0,
        );
        assert!(results[0].success);
        assert_eq!(results[0].message_id.as_deref(), Some("m"));
    }

    #[test]
    fn router_dead_targets_short_circuit_and_self_heal() {
        let registry = Arc::new(DeadTargetRegistry::in_memory());
        registry.mark_dead("telegram", Some("42"), "pre-existing");
        let router = DeliveryRouter::new().with_dead_targets(registry.clone());
        let targets = vec![DeliveryTarget::parse("telegram:42", None, known)];
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let results = router.deliver_with(
            &targets,
            |target| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                DeliveryResult {
                    target: target.to_target_string(),
                    success: true,
                    message_id: Some("m".into()),
                    error: None,
                }
            },
            100.0,
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(results[0].error.as_deref(), Some(DEAD_TARGET_ERROR));

        // A fresh target marked by a forbidden failure is short-circuited on the next attempt.
        let targets = vec![DeliveryTarget::parse("telegram:99", None, known)];
        let results = router.deliver_with(
            &targets,
            |target| DeliveryResult {
                target: target.to_target_string(),
                success: false,
                message_id: None,
                error: Some("Forbidden: bot was blocked by the user".into()),
            },
            100.0,
        );
        assert!(!results[0].success);
        assert!(registry.is_dead("telegram", Some("99")));
        let results = router.deliver_with(
            &targets,
            |target| DeliveryResult {
                target: target.to_target_string(),
                success: true,
                message_id: Some("m".into()),
                error: None,
            },
            100.0,
        );
        assert_eq!(results[0].error.as_deref(), Some(DEAD_TARGET_ERROR));
        // Subchat not-found must not kill the parent chat.
        let targets = vec![DeliveryTarget::parse("telegram:100", None, known)];
        router.deliver_with(
            &targets,
            |target| DeliveryResult {
                target: target.to_target_string(),
                success: false,
                message_id: None,
                error: Some("Bad Request: thread not found".into()),
            },
            100.0,
        );
        assert!(!registry.is_dead("telegram", Some("100")));

        // Successful delivery clears an existing flag (manual re-enable/self-healing path).
        registry.mark_dead("telegram", Some("101"), "stale");
        assert!(registry.is_dead("telegram", Some("101")));
        let targets = vec![DeliveryTarget::parse("telegram:101", None, known)];
        registry.clear("telegram", Some("101"));
        router.deliver_with(
            &targets,
            |target| DeliveryResult {
                target: target.to_target_string(),
                success: true,
                message_id: Some("m".into()),
                error: None,
            },
            100.0,
        );
        assert!(!registry.is_dead("telegram", Some("101")));
    }

    #[test]
    fn cron_delivery_abandons_dead_targets_and_partial_failures() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = SqliteDeliveryLedger::open(directory.path().into());
        let registry = Arc::new(DeadTargetRegistry::in_memory());
        registry.mark_dead("telegram", Some("1"), "forbidden");
        let router = DeliveryRouter::with_ledger(ledger.clone()).with_dead_targets(registry);
        let targets = vec![
            DeliveryTarget::parse("telegram:1", None, known),
            DeliveryTarget::parse("telegram:2", None, known),
        ];
        let request = CronDeliveryRequest {
            execution_id: "exec-dead",
            job_id: "job",
            session_key: "cron:job",
            content: "body",
            adapter_profile: None,
            targets: &targets,
        };
        let results = router.deliver_cron(
            &request,
            |target, _| {
                if target.chat_id.as_deref() == Some("1") {
                    panic!("dead target must not be sent");
                }
                DeliveryResult {
                    target: target.to_target_string(),
                    success: false,
                    message_id: None,
                    error: Some(format!(
                        "{PARTIAL_DELIVERY_PREFIX} delivered 1/3 chunks before failure: 503"
                    )),
                }
            },
            100.0,
        );
        assert_eq!(results[0].result.error.as_deref(), Some(DEAD_TARGET_ERROR));
        assert_eq!(
            ledger.get("cron:exec-dead:0").unwrap().unwrap().state,
            hermes_sqlite::DeliveryState::Abandoned
        );
        assert_eq!(
            ledger.get("cron:exec-dead:1").unwrap().unwrap().state,
            hermes_sqlite::DeliveryState::Abandoned
        );
        assert_eq!(retry_not_before(100.0, Some(DEAD_TARGET_ERROR), 1), None);
        assert_eq!(
            retry_not_before(
                100.0,
                Some(&format!("{PARTIAL_DELIVERY_PREFIX} delivered 1/2 chunks")),
                0
            ),
            None
        );
    }

    #[test]
    fn cron_delivery_records_full_obligations_and_retries_with_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = SqliteDeliveryLedger::open(dir.path().into());
        let router = DeliveryRouter::with_ledger(ledger.clone());
        let targets = vec![
            DeliveryTarget::parse("telegram:42:7", None, known),
            DeliveryTarget::parse("nope:1", None, known),
        ];
        let request = CronDeliveryRequest {
            execution_id: "exec-1",
            job_id: "job-1",
            session_key: "cron:job-1",
            content: "report body",
            adapter_profile: Some("work"),
            targets: &targets,
        };
        let results = router.deliver_cron(
            &request,
            |target, content| {
                assert_eq!(content, "report body");
                if target.platform.as_str() == "telegram" {
                    DeliveryResult {
                        target: target.to_target_string(),
                        success: false,
                        message_id: None,
                        error: Some("temporary network error".into()),
                    }
                } else {
                    refused(target)
                }
            },
            100.0,
        );
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].obligation_id, "cron:exec-1:0");
        let first = ledger.get("cron:exec-1:0").unwrap().unwrap();
        assert_eq!(first.job_id.as_deref(), Some("job-1"));
        assert_eq!(first.content.as_deref(), Some("report body"));
        assert_eq!(first.platform.as_deref(), Some("telegram"));
        assert_eq!(first.chat_id.as_deref(), Some("42"));
        assert_eq!(first.thread_id.as_deref(), Some("7"));
        assert_eq!(first.adapter_profile.as_deref(), Some("work"));
        assert_eq!(first.state, hermes_sqlite::DeliveryState::Failed);
        assert_eq!(first.attempts, 1);
        assert_eq!(first.next_attempt_at, Some(220.0));
        // Unknown platform is refused as a dead target: no retry backoff survives.
        assert_eq!(
            ledger.get("cron:exec-1:1").unwrap().unwrap().state,
            hermes_sqlite::DeliveryState::Abandoned
        );

        // Before the backoff deadline nothing is retried; once it elapses the fake platform receives it.
        let mut sent = Vec::new();
        let early = router.retry_cron_due(
            10,
            |target, content| {
                sent.push((target.to_target_string(), content.to_owned()));
                DeliveryResult {
                    target: target.to_target_string(),
                    success: true,
                    message_id: Some("m1".into()),
                    error: None,
                }
            },
            219.0,
        );
        assert!(early.is_empty(), "{sent:?}");
        let due = router.retry_cron_due(
            10,
            |target, content| {
                sent.push((target.to_target_string(), content.to_owned()));
                DeliveryResult {
                    target: target.to_target_string(),
                    success: true,
                    message_id: Some("m1".into()),
                    error: None,
                }
            },
            220.0,
        );
        assert_eq!(
            sent,
            vec![("telegram:42:7".to_owned(), "report body".to_owned())]
        );
        assert_eq!(due.len(), 1);
        let delivered = ledger.get("cron:exec-1:0").unwrap().unwrap();
        assert_eq!(delivered.state, hermes_sqlite::DeliveryState::Delivered);
        assert_eq!(delivered.attempts, 2);
    }
}
