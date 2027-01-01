//! Kanban notifier tick: claim terminal task events per subscription, deliver text pings
//! through the platform bridge, wake creator sessions, upload staged artifacts and settle
//! per-subscription cursors.
//!
//! Upstream reference: `gateway/kanban_watchers.py`,
//! `gateway/kanban_watchers_notifier.py`, `hermes_cli/kanban_db_notify.py`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use hermes_sqlite::{Event, KanbanStore, NotifySub, Task};
use hermes_tools::messaging::{KanbanWakeRequest, PlatformMessenger};
use regex::Regex;
use serde_json::Value;

use crate::media::MediaPolicy;
use crate::profile_routing::ProfileRoute;

pub const TERMINAL_KINDS: &[&str] = &[
    "completed",
    "blocked",
    "gave_up",
    "crashed",
    "timed_out",
    "status",
    "archived",
    "unblocked",
    "block_loop_detected",
    "review_requested",
    "changes_requested",
];

pub const WAKE_KINDS: &[&str] = &[
    "completed",
    "gave_up",
    "crashed",
    "timed_out",
    "blocked",
    "review_requested",
    "changes_requested",
    "block_loop_detected",
];

pub const MAX_SEND_FAILURES: u32 = 12;

static LOCAL_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|[^\w:/])((?:/(?:Users|home|private|tmp|var|etc|workspace)/[^\s,;]+|[A-Za-z]:\\[^\s,;]+))",
    )
    .expect("local path regex")
});
static LOCAL_FILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|[^/:\w.])((?:~/|/|[A-Za-z]:[/\\])(?:[\w.\-]+[/\\])*[\w.\-]+\.(?:png|jpg|jpeg|gif|webp|svg|bmp|tiff|tif|mp4|mov|avi|mkv|webm|3gp|mp3|ogg|opus|wav|m4a|flac|pdf|txt|md|csv|json|zip|tar|gz|doc|docx|xls|xlsx|ppt|pptx))\b",
    )
    .expect("local file regex")
});

const THREAD_CHAT_TYPES: &[&str] = &["thread", "forum", "forum_post", "forum-post", "topic"];

#[derive(Debug, Clone)]
pub struct NotifySettings {
    pub board: String,
    pub max_send_failures: u32,
    pub done_sub_retention_days: i64,
    pub gc_due: bool,
    pub notifier_profile: Option<String>,
    pub include_unowned: bool,
    /// Enumerate every board row in the store instead of only `board` (multi-board ticks).
    pub all_boards: bool,
    /// Multiplexed gateway routing context. Empty defaults preserve standalone behavior.
    pub multiplex_profiles: bool,
    pub primary_profile: Option<String>,
    pub served_profiles: Vec<String>,
    pub profile_platforms: BTreeMap<String, Vec<String>>,
    pub routes: Vec<ProfileRoute>,
    /// Connected platform names; empty means "not filtered".
    pub active_platforms: Vec<String>,
    /// Platforms whose diagnostic/warning notifications are suppressed.
    pub suppressed_warning_platforms: Vec<String>,
    /// Native artifact delivery policy; `None` keeps the legacy path-only prefilter.
    pub media_policy: Option<MediaPolicy>,
}

impl Default for NotifySettings {
    fn default() -> Self {
        Self {
            board: hermes_sqlite::DEFAULT_BOARD.to_owned(),
            max_send_failures: MAX_SEND_FAILURES,
            done_sub_retention_days: 30,
            gc_due: false,
            notifier_profile: None,
            include_unowned: true,
            all_boards: false,
            multiplex_profiles: false,
            primary_profile: None,
            served_profiles: Vec::new(),
            profile_platforms: BTreeMap::new(),
            routes: Vec::new(),
            active_platforms: Vec::new(),
            suppressed_warning_platforms: Vec::new(),
            media_policy: None,
        }
    }
}

impl NotifySettings {
    pub fn warning_notifications_enabled(&self, platform: &str) -> bool {
        let platform = platform.trim().to_ascii_lowercase();
        !self
            .suppressed_warning_platforms
            .iter()
            .any(|entry| entry.trim().eq_ignore_ascii_case(&platform))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotifyReport {
    pub claimed_subscriptions: usize,
    pub claimed_events: usize,
    pub delivered: usize,
    pub failed: usize,
    pub uploaded_artifacts: usize,
    pub failed_artifacts: usize,
    pub purged_subscriptions: usize,
    pub dropped_subscriptions: usize,
    pub skipped_unauthorized: usize,
    pub suppressed_warnings: usize,
    pub wakes: usize,
    pub wake_failed: usize,
    pub skipped_media: usize,
}

#[derive(Debug, Clone, Default)]
pub struct NotifyState {
    pub failure_counts: HashMap<(String, String, String, String), u32>,
}

impl NotifyState {
    fn key(sub: &NotifySub) -> (String, String, String, String) {
        (
            sub.task_id.clone(),
            sub.platform.clone(),
            sub.chat_id.clone(),
            sub.thread_id.clone(),
        )
    }
}

fn first_line(value: &str, limit: usize) -> String {
    let line = value.trim().lines().next().unwrap_or_default().trim();
    line.chars().take(limit).collect()
}

fn payload_str<'a>(event: &'a Event, key: &str) -> Option<&'a str> {
    event
        .payload
        .as_ref()
        .and_then(|payload| payload.get(key))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Infrastructure attention is distinct from an explicit owner decision (upstream
/// `diagnostic_event`). Warning-notification suppression and wake splitting key off this.
pub fn diagnostic_event(event: &Event) -> bool {
    match event.kind.as_str() {
        "crashed" | "timed_out" | "gave_up" => true,
        "blocked" | "block_loop_detected" => payload_str(event, "kind") != Some("needs_input"),
        "status" => matches!(payload_str(event, "status"), Some("blocked" | "triage")),
        _ => false,
    }
}

/// Mobile-friendly review reason safe for external delivery: redact secrets and URLs with
/// credentials, collapse whitespace and scrub local filesystem paths before truncation.
pub fn safe_review_reason(value: Option<&str>, limit: usize) -> String {
    let raw = value.unwrap_or_default();
    let redacted = hermes_tools::redact::redact_sensitive_text(raw, true);
    let scrubbed = LOCAL_PATH_RE.replace_all(&redacted, "${1}[local path]");
    let mut collapsed = scrubbed.split_whitespace().collect::<Vec<_>>().join(" ");
    if limit == 0 {
        return String::new();
    }
    if collapsed.chars().count() > limit {
        collapsed = collapsed
            .chars()
            .take(limit.saturating_sub(1))
            .collect::<String>()
            .trim_end()
            .to_owned();
        collapsed.push('…');
    }
    collapsed
}

fn metadata_str<'a>(sub: &'a NotifySub, key: &str) -> Option<&'a str> {
    sub.delivery_metadata
        .as_ref()
        .and_then(|metadata| metadata.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn chat_type_of(sub: &NotifySub) -> String {
    metadata_str(sub, "chat_type")
        .map(str::to_owned)
        .or_else(|| {
            let value = sub.chat_type.trim();
            (!value.is_empty()).then(|| value.to_owned())
        })
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Authorize a durable subscription against connected adapters and multiplex profile routing.
/// Mirrors upstream `_adapter_for_subscription` / `_Collector._claim_for_sub`: fail closed when
/// a route pins the chat to another profile or the owning profile is not served.
pub fn subscription_authorized(sub: &NotifySub, settings: &NotifySettings) -> Result<(), String> {
    let platform = sub.platform.trim().to_ascii_lowercase();
    if platform.is_empty() {
        return Err("missing platform".to_owned());
    }
    if !settings.active_platforms.is_empty()
        && !settings
            .active_platforms
            .iter()
            .any(|entry| entry.trim().eq_ignore_ascii_case(&platform))
    {
        return Err("adapter_not_connected".to_owned());
    }
    if !settings.multiplex_profiles {
        return Ok(());
    }
    let primary = settings
        .primary_profile
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("default");
    let effective_profile = sub
        .notifier_profile
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            settings
                .notifier_profile
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or(primary);
    let guild = metadata_str(sub, "scope_id").or_else(|| metadata_str(sub, "guild_id"));
    let parent = metadata_str(sub, "parent_chat_id");
    let user_id = sub
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let stated_type = metadata_str(sub, "chat_type")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let thread_like =
        !sub.thread_id.trim().is_empty() || THREAD_CHAT_TYPES.contains(&chat_type_of(sub).as_str());
    let hosted_parent = if thread_like
        && !stated_type.is_empty()
        && !THREAD_CHAT_TYPES.contains(&stated_type.as_str())
    {
        Some(sub.chat_id.as_str())
    } else {
        None
    };
    let route_chat = Some(sub.chat_id.as_str());
    let route_thread = Some(sub.thread_id.as_str()).filter(|value| !value.is_empty());
    let route_parent = parent.or(hosted_parent);
    let matched = settings.routes.iter().find(|route| {
        route.matches(
            &platform,
            guild,
            route_chat,
            route_thread,
            route_parent,
            route.bot_profile.as_deref(),
            user_id,
        )
    });
    if let Some(route) = matched {
        if route.profile != effective_profile {
            return Err(format!("routed_to_profile:{}", route.profile));
        }
        let served = effective_profile == primary
            || settings
                .served_profiles
                .iter()
                .any(|entry| entry.trim() == effective_profile);
        if !served {
            return Err("profile_not_served".to_owned());
        }
        return Ok(());
    }
    if effective_profile == primary {
        return Ok(());
    }
    let own_adapter = settings
        .profile_platforms
        .get(effective_profile)
        .is_some_and(|platforms| {
            platforms
                .iter()
                .any(|entry| entry.trim().eq_ignore_ascii_case(&platform))
        });
    if own_adapter {
        return Ok(());
    }
    Err("no_matching_route".to_owned())
}

struct EventParts {
    message: Option<String>,
    wake_handoff: Option<String>,
    wake_review_detail: Option<String>,
}

fn format_event_parts(
    sub: &NotifySub,
    event: &Event,
    task: Option<&Task>,
    title: &str,
) -> EventParts {
    let id = &sub.task_id;
    match event.kind.as_str() {
        "completed" => {
            let payload_summary =
                payload_str(event, "summary").or_else(|| payload_str(event, "result"));
            let wake_handoff = payload_summary
                .map(|value| first_line(value, 200))
                .or_else(|| {
                    task.and_then(|task| task.result.as_deref())
                        .map(|value| first_line(value, 160))
                });
            let message = match payload_summary.map(|value| first_line(value, 400)) {
                Some(summary) => format!("Kanban task {id} completed ({title})\n{summary}"),
                None => format!("Kanban task {id} completed ({title})"),
            };
            EventParts {
                message: Some(message),
                wake_handoff,
                wake_review_detail: None,
            }
        }
        "review_requested" => {
            let summary = payload_str(event, "summary");
            let message = match summary.map(|value| first_line(value, 200)) {
                Some(summary) => format!("Kanban task {id} requested review ({title})\n{summary}"),
                None => format!("Kanban task {id} requested review ({title})"),
            };
            EventParts {
                message: Some(message),
                wake_handoff: summary.map(|value| first_line(value, 200)),
                wake_review_detail: None,
            }
        }
        "changes_requested" => {
            let reason = safe_review_reason(payload_str(event, "reason"), 160);
            let reason_text = if reason.is_empty() {
                "changes requested".to_owned()
            } else {
                reason.clone()
            };
            let reviewer = safe_review_reason(payload_str(event, "reviewer"), 48);
            let implementer = safe_review_reason(payload_str(event, "implementer"), 48);
            let mut provenance = String::new();
            if !reviewer.is_empty() {
                provenance.push_str(&format!(" (reviewer: {reviewer})"));
            }
            if !implementer.is_empty() {
                provenance.push_str(&format!(" (implementer: {implementer})"));
            }
            EventParts {
                message: Some(format!(
                    "Kanban task {id} changes requested{provenance}: {reason_text}"
                )),
                wake_handoff: None,
                wake_review_detail: Some(reason_text),
            }
        }
        "blocked" => {
            let reason = safe_review_reason(payload_str(event, "reason"), 160);
            let reason = if reason.is_empty() {
                String::new()
            } else {
                format!(": {reason}")
            };
            EventParts {
                message: Some(format!("Kanban task {id} blocked ({title}){reason}")),
                wake_handoff: None,
                wake_review_detail: None,
            }
        }
        "block_loop_detected" => {
            let kind = payload_str(event, "kind");
            let reason = safe_review_reason(payload_str(event, "reason"), 160);
            let recurrences = payload_str(event, "recurrences")
                .map(|value| format!(" recurrences={value}"))
                .unwrap_or_default();
            let reason = if reason.is_empty() {
                String::new()
            } else {
                format!(": {reason}")
            };
            let wording = if kind == Some("needs_input") {
                "needs owner input"
            } else {
                "needs attention"
            };
            EventParts {
                message: Some(format!(
                    "Kanban task {id} {wording} after repeated blocks ({title}){recurrences}{reason}"
                )),
                wake_handoff: None,
                wake_review_detail: None,
            }
        }
        "gave_up" => {
            let failures = payload_str(event, "failures");
            let error = safe_review_reason(payload_str(event, "error"), 160);
            let error = if error.is_empty() {
                String::new()
            } else {
                format!(": {error}")
            };
            let failures = failures
                .map(|value| format!(" ({value} failures)"))
                .unwrap_or_default();
            EventParts {
                message: Some(format!(
                    "Kanban task {id} gave up after repeated failures ({title}){failures}{error}"
                )),
                wake_handoff: None,
                wake_review_detail: None,
            }
        }
        "timed_out" => EventParts {
            message: Some(format!("Kanban task {id} timed out ({title})")),
            wake_handoff: None,
            wake_review_detail: None,
        },
        "crashed" => EventParts {
            message: Some(format!("Kanban task {id} worker crashed ({title})")),
            wake_handoff: None,
            wake_review_detail: None,
        },
        "status" => {
            let status = payload_str(event, "status").unwrap_or("updated");
            EventParts {
                message: Some(format!(
                    "Kanban task {id} status changed to {status} ({title})"
                )),
                wake_handoff: None,
                wake_review_detail: None,
            }
        }
        "archived" | "unblocked" => EventParts {
            message: None,
            wake_handoff: None,
            wake_review_detail: None,
        },
        other => EventParts {
            message: Some(format!("Kanban task {id} event {other} ({title})")),
            wake_handoff: None,
            wake_review_detail: None,
        },
    }
}

fn build_wake_text(
    sub: &NotifySub,
    events: &[&Event],
    task: Option<&Task>,
    title: &str,
    board: &str,
) -> (String, bool) {
    let wake_kinds: HashSet<&str> = events
        .iter()
        .map(|event| event.kind.as_str())
        .filter(|kind| WAKE_KINDS.contains(kind))
        .collect();
    let diagnostic = !wake_kinds.is_empty()
        && events
            .iter()
            .filter(|event| WAKE_KINDS.contains(&event.kind.as_str()))
            .all(|event| diagnostic_event(event));
    let statuses: Vec<&str> = WAKE_KINDS
        .iter()
        .copied()
        .filter(|kind| wake_kinds.contains(kind))
        .collect();
    let status = if statuses.is_empty() {
        "status update"
    } else {
        "wake"
    };
    let assignee = task.map(|task| task.assignee.as_str()).unwrap_or_default();
    let mut text = format!(
        "Kanban task {} {} ({title}; assignee: {assignee}; board: {board}); events: {}",
        sub.task_id,
        status,
        statuses.join(", ")
    );
    let mut handoff: Option<String> = None;
    let mut review_detail: Option<String> = None;
    for event in events {
        let parts = format_event_parts(sub, event, task, title);
        if let Some(value) = parts.wake_handoff {
            handoff = Some(value);
        }
        if let Some(value) = parts.wake_review_detail {
            review_detail = Some(value);
        }
    }
    if let Some(handoff) = handoff {
        text.push_str(&format!("\nWorker handoff: {handoff}"));
    }
    if let Some(detail) = review_detail {
        text.push_str(&format!("\nReview detail: {detail}"));
    }
    text.push_str(
        "\n\nAutomatic Kanban notification. Inspect the board for details before re-decomposing work already there.",
    );
    (text, diagnostic)
}

fn expand_tilde(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_default();
        if !home.is_empty() {
            return PathBuf::from(home)
                .join(rest)
                .to_string_lossy()
                .into_owned();
        }
    }
    raw.to_owned()
}

/// Extract bare local file paths with deliverable extensions from prose (upstream
/// `BasePlatformAdapter.extract_local_files`, bounded regex subset).
pub fn extract_local_files(content: &str) -> Vec<String> {
    let mut found = Vec::new();
    for capture in LOCAL_FILE_RE.captures_iter(content) {
        let Some(raw) = capture.get(1) else {
            continue;
        };
        let expanded = expand_tilde(raw.as_str());
        if Path::new(&expanded).is_file() && !found.iter().any(|existing| existing == &expanded) {
            found.push(expanded);
        }
    }
    found
}

fn event_artifact_paths(event: &Event, task: Option<&Task>) -> (Vec<String>, Vec<String>) {
    let mut raw_paths: Vec<String> = Vec::new();
    if let Some(items) = event
        .payload
        .as_ref()
        .and_then(|payload| payload.get("artifacts"))
        .and_then(Value::as_array)
    {
        for item in items {
            if let Some(path) = item
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                && !raw_paths.iter().any(|existing| existing == path)
            {
                raw_paths.push(path.to_owned());
            }
        }
    }
    let mut prose_paths: Vec<String> = Vec::new();
    if let Some(summary) = payload_str(event, "summary") {
        prose_paths.extend(extract_local_files(summary));
    }
    if let Some(result) = task.and_then(|task| task.result.as_deref()) {
        prose_paths.extend(extract_local_files(result));
    }
    let staged_names: HashSet<String> = raw_paths
        .iter()
        .filter_map(|path| {
            Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        })
        .collect();
    for path in prose_paths {
        if let Some(name) = Path::new(&path).file_name().and_then(|name| name.to_str())
            && staged_names.contains(name)
        {
            continue;
        }
        if !raw_paths.iter().any(|existing| existing == &path) {
            raw_paths.push(path);
        }
    }
    let mut candidates = Vec::new();
    let mut rejected = Vec::new();
    for raw in raw_paths {
        let expanded = expand_tilde(&raw);
        let path = Path::new(&expanded);
        if !path.is_file() {
            rejected.push(raw);
            continue;
        }
        if !candidates.iter().any(|existing| existing == &expanded) {
            candidates.push(expanded);
        }
    }
    (candidates, rejected)
}

fn filter_delivery_paths(
    candidates: Vec<String>,
    settings: &NotifySettings,
    now: i64,
) -> (Vec<PathBuf>, usize) {
    let mut accepted = Vec::new();
    let mut skipped = 0usize;
    for candidate in candidates {
        if let Some(policy) = settings.media_policy.as_ref() {
            match policy.validate(&candidate, now as f64) {
                Some(path) => accepted.push(path),
                None => skipped += 1,
            }
        } else {
            accepted.push(PathBuf::from(candidate));
        }
    }
    (accepted, skipped)
}

#[allow(clippy::too_many_arguments)]
async fn deliver_event_artifacts(
    messenger: &dyn PlatformMessenger,
    sub: &NotifySub,
    event: &Event,
    task: Option<&Task>,
    thread: Option<&str>,
    metadata: Option<&Value>,
    settings: &NotifySettings,
    now: i64,
    report: &mut NotifyReport,
) {
    if !matches!(event.kind.as_str(), "completed" | "review_requested") {
        return;
    }
    // Prefer the task attached to the notification (works across boards).
    let (candidates, _rejected) = event_artifact_paths(event, task);
    let (accepted, skipped) = filter_delivery_paths(candidates, settings, now);
    report.skipped_media += skipped;
    if accepted.is_empty() {
        return;
    }
    let results = messenger
        .upload_artifacts(&sub.platform, &sub.chat_id, thread, &accepted, metadata)
        .await;
    for result in results {
        match result {
            Ok(_) => report.uploaded_artifacts += 1,
            Err(_) => report.failed_artifacts += 1,
        }
    }
}

fn failure_bump(
    store: &KanbanStore,
    sub: &NotifySub,
    state: &mut NotifyState,
    settings: &NotifySettings,
    report: &mut NotifyReport,
) -> bool {
    let key = NotifyState::key(sub);
    let failures = state.failure_counts.entry(key.clone()).or_insert(0);
    *failures += 1;
    if *failures >= settings.max_send_failures.max(1) {
        let thread = Some(sub.thread_id.as_str()).filter(|value| !value.is_empty());
        let _ = store.remove_notify_sub(&sub.task_id, &sub.platform, &sub.chat_id, thread);
        state.failure_counts.remove(&key);
        report.dropped_subscriptions += 1;
        true
    } else {
        false
    }
}

async fn notifier_tick_for_store(
    store: &KanbanStore,
    board_hint: &str,
    settings: &NotifySettings,
    messenger: &dyn PlatformMessenger,
    state: &mut NotifyState,
    now: i64,
    report: &mut NotifyReport,
) -> Result<(), String> {
    if settings.gc_due {
        report.purged_subscriptions += store
            .purge_stale_done_notify_subs(settings.done_sub_retention_days, now)
            .map_err(|error| error.to_string())?;
    }
    let profiles = settings
        .notifier_profile
        .as_ref()
        .map(|profile| vec![profile.clone()]);
    let subs = store
        .list_notify_subs(None, profiles.as_deref(), settings.include_unowned)
        .map_err(|error| error.to_string())?;
    for sub in subs {
        if let Err(_reason) = subscription_authorized(&sub, settings) {
            report.skipped_unauthorized += 1;
            continue;
        }
        let claim = store
            .claim_unseen_events_for_sub(
                &sub.task_id,
                &sub.platform,
                &sub.chat_id,
                Some(sub.thread_id.as_str()).filter(|value| !value.is_empty()),
                Some(TERMINAL_KINDS),
            )
            .map_err(|error| error.to_string())?;
        if claim.events.is_empty() {
            continue;
        }
        report.claimed_subscriptions += 1;
        report.claimed_events += claim.events.len();
        let key = NotifyState::key(&sub);
        let task = store.task_for_notify(&sub.task_id).ok().flatten();
        let title = task
            .as_ref()
            .map(|task| task.title.chars().take(120).collect::<String>())
            .unwrap_or_else(|| sub.task_id.clone());
        let board = task
            .as_ref()
            .map(|task| task.board.clone())
            .unwrap_or_else(|| board_hint.to_owned());
        let thread = Some(sub.thread_id.as_str()).filter(|value| !value.is_empty());
        let metadata = sub.delivery_metadata.as_ref();
        let mode = sub.delivery_mode.as_str();
        let wake_agent = matches!(mode, "notify+wake" | "wake");
        let send_passive = mode != "wake";
        let is_push = messenger.supports_push(&sub.platform);
        let warnings_enabled = settings.warning_notifications_enabled(&sub.platform);

        let mut rewound = false;
        let mut dropped = false;
        for event in &claim.events {
            let parts = format_event_parts(&sub, event, task.as_ref(), &title);
            let Some(body) = parts.message else {
                continue;
            };
            if !send_passive {
                continue;
            }
            if !is_push && wake_agent {
                // Non-push adapters always report failure from send(): rely on wake self-post.
                continue;
            }
            let diagnostic = diagnostic_event(event);
            if diagnostic && !warnings_enabled {
                report.suppressed_warnings += 1;
                continue;
            }
            if event.id <= sub.last_ping_event_id {
                continue;
            }
            match messenger
                .send_notification(&sub.platform, &sub.chat_id, thread, &body, metadata)
                .await
            {
                Ok(_) => {
                    report.delivered += 1;
                    state.failure_counts.remove(&key);
                    let _ = store.record_notify_ping(
                        &sub.task_id,
                        &sub.platform,
                        &sub.chat_id,
                        thread,
                        event.id,
                    );
                    deliver_event_artifacts(
                        messenger,
                        &sub,
                        event,
                        task.as_ref(),
                        thread,
                        metadata,
                        settings,
                        now,
                        report,
                    )
                    .await;
                }
                Err(_) => {
                    report.failed += 1;
                    if failure_bump(store, &sub, state, settings, report) {
                        dropped = true;
                    } else {
                        rewound = true;
                    }
                    break;
                }
            }
        }
        if dropped || rewound {
            if rewound {
                let _ = store.rewind_notify_cursor(
                    &sub.task_id,
                    &sub.platform,
                    &sub.chat_id,
                    thread,
                    claim.new_cursor,
                    claim.old_cursor,
                );
            }
            continue;
        }
        if wake_agent {
            let events: Vec<&Event> = claim.events.iter().collect();
            let wake_events: Vec<&Event> = events
                .iter()
                .copied()
                .filter(|event| WAKE_KINDS.contains(&event.kind.as_str()))
                .collect();
            if !wake_events.is_empty() {
                let groups: Vec<Vec<&Event>> = if warnings_enabled {
                    vec![wake_events]
                } else {
                    let diagnostic: Vec<&Event> = wake_events
                        .iter()
                        .copied()
                        .filter(|event| diagnostic_event(event))
                        .collect();
                    let normal: Vec<&Event> = wake_events
                        .iter()
                        .copied()
                        .filter(|event| !diagnostic_event(event))
                        .collect();
                    [diagnostic, normal]
                        .into_iter()
                        .filter(|group| !group.is_empty())
                        .collect()
                };
                let session_key = if is_push {
                    task.as_ref()
                        .and_then(|task| task.session_id.clone())
                        .unwrap_or_default()
                } else {
                    let chat = sub.chat_id.trim();
                    if !chat.is_empty() {
                        chat.to_owned()
                    } else {
                        task.as_ref()
                            .and_then(|task| task.session_id.clone())
                            .unwrap_or_default()
                    }
                };
                let mut wake_failed = false;
                for group in groups {
                    let (text, diagnostic) =
                        build_wake_text(&sub, &group, task.as_ref(), &title, &board);
                    let request = KanbanWakeRequest {
                        platform: sub.platform.clone(),
                        chat_id: sub.chat_id.clone(),
                        thread_id: thread.map(str::to_owned),
                        session_key: session_key.clone(),
                        text,
                        diagnostic,
                        task_id: sub.task_id.clone(),
                        board: board.clone(),
                        profile: sub
                            .notifier_profile
                            .clone()
                            .or_else(|| settings.notifier_profile.clone()),
                        chat_type: metadata_str(&sub, "chat_type").map(str::to_owned).or_else(
                            || {
                                let value = sub.chat_type.trim();
                                (!value.is_empty()).then(|| value.to_owned())
                            },
                        ),
                        user_id: sub.user_id.clone(),
                        user_id_alt: sub.user_id_alt.clone(),
                        scope_id: metadata_str(&sub, "scope_id")
                            .or_else(|| metadata_str(&sub, "guild_id"))
                            .or_else(|| metadata_str(&sub, "slack_team_id"))
                            .or_else(|| metadata_str(&sub, "team_id"))
                            .map(str::to_owned),
                        parent_chat_id: metadata_str(&sub, "parent_chat_id").map(str::to_owned),
                    };
                    match messenger.wake_session(request).await {
                        Ok(()) => {
                            report.wakes += 1;
                            state.failure_counts.remove(&key);
                        }
                        Err(_) => {
                            report.wake_failed += 1;
                            if !failure_bump(store, &sub, state, settings, report) {
                                let _ = store.rewind_notify_cursor(
                                    &sub.task_id,
                                    &sub.platform,
                                    &sub.chat_id,
                                    thread,
                                    claim.new_cursor,
                                    claim.old_cursor,
                                );
                            }
                            wake_failed = true;
                            break;
                        }
                    }
                }
                if wake_failed {
                    continue;
                }
            }
        }
        store
            .advance_notify_cursor(
                &sub.task_id,
                &sub.platform,
                &sub.chat_id,
                thread,
                claim.new_cursor,
            )
            .map_err(|error| error.to_string())?;
        state.failure_counts.remove(&key);
        let archived = task.as_ref().is_some_and(|task| task.status == "archived")
            || store
                .task_for_notify(&sub.task_id)
                .ok()
                .flatten()
                .is_some_and(|task| task.status == "archived");
        if archived {
            let _ = store.remove_notify_sub(&sub.task_id, &sub.platform, &sub.chat_id, thread);
        }
    }
    Ok(())
}

/// Run one notifier tick for the configured board (single-store compatibility entry point).
pub async fn notifier_tick(
    store: &KanbanStore,
    messenger: &dyn PlatformMessenger,
    settings: &NotifySettings,
    state: &mut NotifyState,
    now: i64,
) -> Result<NotifyReport, String> {
    let mut report = NotifyReport::default();
    // One store holds every board row in this port, and subscriptions/events are keyed by
    // globally unique task id; task/board context is resolved per subscription, so polling
    // each board row separately would double-count claims. `all_boards` is enumerated through
    // the multi-store entry point (deduped by resolved DB path).
    let hint = if settings.all_boards {
        store
            .list_boards()
            .ok()
            .and_then(|boards| boards.into_iter().next().map(|board| board.slug))
            .unwrap_or_else(|| settings.board.clone())
    } else {
        settings.board.clone()
    };
    notifier_tick_for_store(store, &hint, settings, messenger, state, now, &mut report).await?;
    Ok(report)
}

/// Multi-board notifier tick: each distinct database is polled once (duplicate
/// slugs pinned to one DB are deduped by resolved path, matching upstream
/// `_Collector.collect`). Boards come from each store's enumeration unless
/// `all_boards` is disabled, in which case the supplied slug is used.
pub async fn notifier_tick_multi(
    stores: &[(&str, &KanbanStore)],
    messenger: &dyn PlatformMessenger,
    settings: &NotifySettings,
    state: &mut NotifyState,
    now: i64,
) -> Result<NotifyReport, String> {
    let mut report = NotifyReport::default();
    let mut seen_paths = HashSet::new();
    for (slug, store) in stores {
        let path_key =
            std::fs::canonicalize(store.path()).unwrap_or_else(|_| store.path().to_path_buf());
        if !seen_paths.insert(path_key) {
            continue;
        }
        let hint = if settings.all_boards {
            store
                .list_boards()
                .ok()
                .and_then(|boards| boards.into_iter().next().map(|board| board.slug))
                .unwrap_or_else(|| (*slug).to_owned())
        } else {
            (*slug).to_owned()
        };
        notifier_tick_for_store(store, &hint, settings, messenger, state, now, &mut report).await?;
    }
    Ok(report)
}
