//! Kanban notifier tick: claim terminal task events per subscription, deliver text pings
//! through the platform bridge and upload staged artifacts.
//!
//! Upstream reference: `gateway/kanban_watchers.py`,
//! `gateway/kanban_watchers_notifier.py`, `hermes_cli/kanban_db_notify.py`.

use std::collections::HashMap;
use std::path::Path;

use hermes_sqlite::{Event, KanbanStore, NotifySub};
use hermes_tools::messaging::PlatformMessenger;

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

#[derive(Debug, Clone)]
pub struct NotifySettings {
    pub board: String,
    pub max_send_failures: u32,
    pub done_sub_retention_days: i64,
    pub gc_due: bool,
    pub notifier_profile: Option<String>,
    pub include_unowned: bool,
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
        }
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

fn format_event(sub: &NotifySub, event: &Event, title: &str) -> String {
    let id = &sub.task_id;
    match event.kind.as_str() {
        "completed" => {
            let summary = payload_str(event, "summary")
                .or_else(|| payload_str(event, "result"))
                .map(|value| first_line(value, 400));
            match summary {
                Some(summary) => format!("Kanban task {id} completed ({title})\n{summary}"),
                None => format!("Kanban task {id} completed ({title})"),
            }
        }
        "review_requested" => {
            let summary = payload_str(event, "summary").map(|value| first_line(value, 200));
            match summary {
                Some(summary) => format!("Kanban task {id} requested review ({title})\n{summary}"),
                None => format!("Kanban task {id} requested review ({title})"),
            }
        }
        "changes_requested" => {
            let reason = payload_str(event, "reason").unwrap_or("changes requested");
            let reviewer = payload_str(event, "reviewer")
                .map(|value| format!(" (reviewer: {value})"))
                .unwrap_or_default();
            format!("Kanban task {id} changes requested{reviewer}: {reason}")
        }
        "blocked" => {
            let reason = payload_str(event, "reason")
                .map(|value| format!(": {value}"))
                .unwrap_or_default();
            format!("Kanban task {id} blocked ({title}){reason}")
        }
        "block_loop_detected" => {
            let reason = payload_str(event, "reason")
                .map(|value| format!(": {value}"))
                .unwrap_or_default();
            format!("Kanban task {id} needs attention after repeated blocks ({title}){reason}")
        }
        "gave_up" => {
            let error = payload_str(event, "error")
                .map(|value| format!(": {value}"))
                .unwrap_or_default();
            format!("Kanban task {id} gave up after repeated failures ({title}){error}")
        }
        "timed_out" => format!("Kanban task {id} timed out ({title})"),
        "crashed" => format!("Kanban task {id} worker crashed ({title})"),
        "status" => {
            let status = payload_str(event, "status").unwrap_or("updated");
            format!("Kanban task {id} status changed to {status} ({title})")
        }
        "archived" => format!("Kanban task {id} archived ({title})"),
        "unblocked" => format!("Kanban task {id} unblocked ({title})"),
        other => format!("Kanban task {id} event {other} ({title})"),
    }
}

fn artifact_paths(event: &Event) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some(items) = event
        .payload
        .as_ref()
        .and_then(|payload| payload.get("artifacts"))
        .and_then(|value| value.as_array())
    {
        for item in items {
            if let Some(path) = item
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                && !paths.iter().any(|existing| existing == path)
            {
                paths.push(path.to_owned());
            }
        }
    }
    paths
}

fn is_notification_sendable(event: &Event) -> bool {
    !matches!(event.kind.as_str(), "archived" | "unblocked")
}

pub async fn notifier_tick(
    store: &KanbanStore,
    messenger: &dyn PlatformMessenger,
    settings: &NotifySettings,
    state: &mut NotifyState,
    now: i64,
) -> Result<NotifyReport, String> {
    let mut report = NotifyReport::default();
    if settings.gc_due {
        report.purged_subscriptions = store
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
        let title = store
            .task_for_dispatch(&settings.board, &sub.task_id)
            .map(|task| task.title.chars().take(120).collect::<String>())
            .unwrap_or_else(|_| sub.task_id.clone());
        let thread = Some(sub.thread_id.as_str()).filter(|value| !value.is_empty());
        let metadata = sub.delivery_metadata.as_ref();
        let mut rewind = false;
        for event in &claim.events {
            if !is_notification_sendable(event) {
                continue;
            }
            let body = format_event(&sub, event, &title);
            match messenger
                .send_notification(&sub.platform, &sub.chat_id, thread, &body, metadata)
                .await
            {
                Ok(_) => {
                    report.delivered += 1;
                    let _ = store.record_notify_ping(
                        &sub.task_id,
                        &sub.platform,
                        &sub.chat_id,
                        thread,
                        event.id,
                    );
                    state.failure_counts.remove(&key);
                    if matches!(event.kind.as_str(), "completed" | "review_requested") {
                        for path in artifact_paths(event) {
                            let path = Path::new(&path);
                            if !path.is_file() {
                                continue;
                            }
                            match messenger
                                .upload_artifact(
                                    &sub.platform,
                                    &sub.chat_id,
                                    thread,
                                    path,
                                    metadata,
                                )
                                .await
                            {
                                Ok(_) => report.uploaded_artifacts += 1,
                                Err(_) => report.failed_artifacts += 1,
                            }
                        }
                    }
                }
                Err(_) => {
                    report.failed += 1;
                    rewind = true;
                    let failures = state.failure_counts.entry(key.clone()).or_insert(0);
                    *failures += 1;
                    if *failures >= settings.max_send_failures.max(1) {
                        let _ = store.remove_notify_sub(
                            &sub.task_id,
                            &sub.platform,
                            &sub.chat_id,
                            thread,
                        );
                        state.failure_counts.remove(&key);
                        report.dropped_subscriptions += 1;
                    }
                    break;
                }
            }
        }
        if rewind {
            let _ = store.rewind_notify_cursor(
                &sub.task_id,
                &sub.platform,
                &sub.chat_id,
                thread,
                claim.new_cursor,
                claim.old_cursor,
            );
            continue;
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
        let archived = store
            .task_for_dispatch(&settings.board, &sub.task_id)
            .is_ok_and(|task| task.status == "archived");
        if archived {
            let _ = store.remove_notify_sub(&sub.task_id, &sub.platform, &sub.chat_id, thread);
        }
    }
    Ok(report)
}
