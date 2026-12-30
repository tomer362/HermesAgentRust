//! Human-readable rendering of completion-queue events (`agent/completion_notices/rendering.py`)
//! into the `[IMPORTANT: ...]` / `[ASYNC DELEGATION ...]` text the CLI, gateway and TUI hand to
//! the model, plus compact UI display titles kept separate from the model payload.

use serde_json::Value;

pub const PROCESS_COMPLETE_DISPLAY_KIND: &str = "process_complete";
pub const HEARTBEAT_DISPLAY_KIND: &str = "hidden";
pub const HEARTBEAT_OUTPUT_CHARS: usize = 2000;

const DONE: [&str; 2] = ["completed", "success"];
const STOPPED: [&str; 2] = ["interrupted", "cancelled"];
const TRUNCATED_SUMMARY_NOTE: &str = "[TRUNCATED — subagent hit its iteration cap; the summary below may be incomplete. Verify before relying on it, or re-dispatch the unfinished part.]";
const MODEL_NOT_FOUND_PATTERNS: [&str; 3] =
    ["is not a valid model", "model not found", "model_not_found"];
const NON_RETRYABLE_REASONS: [&str; 15] = [
    "auth",
    "auth_permanent",
    "billing",
    "billing_unverified",
    "content_policy_blocked",
    "provider_policy_blocked",
    "data_policy_denied",
    "model_not_found",
    "format_error",
    "ssl_cert_verification",
    "context_overflow",
    "interpreter_shutdown",
    "upstream_blocked",
    "region_blocked",
    "guardrail_blocked",
];
const CONTENT_POLICY_RECOVERY: &str = "This model's provider refused the task (content_policy_blocked). The refusal is deterministic for that model, so do not re-dispatch it unchanged: re-dispatch it with delegate_task on a different model (another option/model), or tell the user it was refused.";

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn optional_text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn bool_field(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn number(value: &Value, key: &str) -> Option<f64> {
    value.get(key).and_then(Value::as_f64)
}

fn int_text(value: &Value, key: &str, default: &str) -> String {
    match value.get(key) {
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        _ => default.to_owned(),
    }
}

fn status_of(value: &Value) -> String {
    value
        .get("status")
        .and_then(Value::as_str)
        .filter(|status| !status.is_empty())
        .unwrap_or("completed")
        .to_owned()
}

fn short_command(command: &str) -> String {
    let normalized: Vec<&str> = command.split_whitespace().collect();
    let normalized = normalized.join(" ");
    if normalized.chars().count() > 80 {
        let short: String = normalized.chars().take(77).collect();
        format!("{short}...")
    } else {
        normalized
    }
}

fn short_title(title: &str) -> String {
    if title.chars().count() > 200 {
        let short: String = title.chars().take(197).collect();
        format!("{short}...")
    } else {
        title.to_owned()
    }
}

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn format_age(seconds: f64) -> String {
    if !seconds.is_finite() {
        return "?".to_owned();
    }
    let mut s = seconds.max(0.0) as i64;
    if s < 60 {
        return format!("{s}s");
    }
    let m = s / 60;
    s %= 60;
    if m < 60 {
        return if s > 0 {
            format!("{m}m{s}s")
        } else {
            format!("{m}m")
        };
    }
    let h = m / 60;
    let m = m % 60;
    if m > 0 {
        format!("{h}h{m}m")
    } else {
        format!("{h}h")
    }
}

fn is_truncated(entry: &Value) -> bool {
    bool_field(entry, "truncated") || text(entry, "exit_reason") == "max_iterations"
}

/// Raw child process noise, not a delegation or work-closeout deliverable.
pub fn is_child_process_notification(event: &Value) -> bool {
    if matches!(
        text(event, "type"),
        "async_delegation" | "async_delegation_work_closeout"
    ) {
        return false;
    }
    let owner = optional_text(event, "owner_task_id")
        .or_else(|| optional_text(event, "task_id"))
        .unwrap_or("");
    owner.starts_with("sa-")
}

/// Shared policy; callers own the owning profile scope. `surface_child` is
/// `delegation.surface_child_process_notifications` (default false).
pub fn should_surface_notification(event: &Value, surface_child: bool) -> bool {
    if !is_child_process_notification(event) {
        return true;
    }
    surface_child
}

pub fn diagnostic_process_event(event: &Value) -> bool {
    bool_field(event, "task_failure_notice")
        || matches!(
            text(event, "type"),
            "watch_disabled" | "watch_overflow_tripped" | "watch_overflow_released"
        )
}

/// True for an async delegation's final result with a failed child (any status other than done or
/// a requested stop). The early per-task notice is a diagnostic; the final result wakes.
pub fn delegation_wakes_parent(event: &Value) -> bool {
    if text(event, "type") != "async_delegation" || bool_field(event, "task_failure_notice") {
        return false;
    }
    if bool_field(event, "_sibling_failed") {
        return true;
    }
    if text(event, "role") == "cron_run" {
        return false;
    }
    let results: Vec<&Value> = match event.get("results") {
        Some(Value::Array(items)) => items.iter().filter(|item| item.is_object()).collect(),
        _ => Vec::new(),
    };
    let unit = if results.is_empty() {
        vec![event]
    } else {
        results
    };
    let stopped: &[&str] = if event.get("stalled_after_quiet_seconds").is_some() {
        &[]
    } else {
        &STOPPED
    };
    unit.iter().any(|result| {
        let status = optional_text(result, "status")
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if optional_text(result, "error").is_some() {
                    "failed".to_owned()
                } else {
                    "completed".to_owned()
                }
            });
        !DONE.contains(&status.as_str()) && !stopped.contains(&status.as_str())
    })
}

pub fn completion_resumes_parent(event: &Value) -> bool {
    match text(event, "type") {
        "async_delegation" => {
            if bool_field(event, "task_failure_notice") {
                return false;
            }
            bool_field(event, "_sibling_resumes") || text(event, "role") != "cron_run"
        }
        "completion" => true,
        _ => false,
    }
}

fn is_done(status: &str) -> bool {
    DONE.contains(&status)
}

fn is_zero_exit(exit_code: &Value) -> bool {
    exit_code.as_i64() == Some(0)
}

fn process_completion_outcome(reason: &str, exit_code: &Value) -> String {
    if reason == "killed" {
        return "Terminated".to_owned();
    }
    if reason == "lost" {
        return "Lost".to_owned();
    }
    if is_zero_exit(exit_code) {
        "Finished".to_owned()
    } else {
        "Failed".to_owned()
    }
}

/// Compact UI title for one or more process completions; the model text keeps the full output.
pub fn process_completion_display_text(events: &[Value]) -> String {
    if events.len() != 1 {
        return format!("{} Background Processes Finished", events.len());
    }
    let event = &events[0];
    let reason = event
        .get("completion_reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("exited");
    let exit_code = event
        .get("exit_code")
        .cloned()
        .unwrap_or_else(|| Value::String("?".into()));
    let outcome = process_completion_outcome(reason, &exit_code);
    let command = short_command(text(event, "command"));
    let zero = is_zero_exit(&exit_code);
    let detail = if reason != "killed" && reason != "lost" && !zero {
        format!(
            " (exit {})",
            exit_code
                .as_str()
                .map_or_else(|| exit_code.to_string(), str::to_owned)
        )
    } else {
        String::new()
    };
    if command.is_empty() {
        format!("Background Process {outcome}{detail}")
    } else {
        format!("Background Process {outcome}{detail}: {command}")
    }
}

/// Compact UI title for an async delegation completion; evidence stays in the model payload.
pub fn async_delegation_display_text(event: &Value) -> String {
    let raw_results = event.get("results");
    let mut results: Vec<&Value> = match raw_results {
        Some(Value::Array(items)) => items.iter().filter(|item| item.is_object()).collect(),
        _ => Vec::new(),
    };
    if results.is_empty() {
        results = vec![event];
    }
    let goals: Vec<&Value> = event
        .get("goals")
        .and_then(Value::as_array)
        .map(|items| items.iter().collect())
        .unwrap_or_default();
    let status_labels = [
        ("failed", "Failed"),
        ("error", "Failed"),
        ("cancelled", "Cancelled"),
        ("interrupted", "Interrupted"),
        ("timeout", "Timed Out"),
        ("stalled", "Stalled"),
        ("unknown", "Unknown"),
        ("rejected", "Failed"),
    ];
    let mut labels = Vec::new();
    let mut titles = Vec::new();
    for result in &results {
        let status = optional_text(result, "status")
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if optional_text(result, "error").is_some() {
                    "failed".to_owned()
                } else {
                    "completed".to_owned()
                }
            });
        let label = if is_done(&status) {
            if is_truncated(result) {
                "Incomplete"
            } else {
                "Completed"
            }
        } else {
            status_labels
                .iter()
                .find(|(name, _)| *name == status)
                .map_or("Incomplete", |(_, label)| label)
        };
        labels.push(label.to_owned());
        let index = result
            .get("task_index")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let goal = if index >= 0
            && (index as usize) < goals.len()
            && goals[index as usize].as_str().is_some()
        {
            goals[index as usize].as_str().unwrap_or("")
        } else {
            text(result, "goal")
        };
        let title = if goal.is_empty() {
            "Background task".to_owned()
        } else {
            normalize_whitespace(goal)
        };
        titles.push(title);
    }
    if results.len() == 1 {
        return format!("Subagent Task {}: {}", labels[0], short_title(&titles[0]));
    }
    let outcome = if labels.iter().all(|label| *label == labels[0]) {
        labels[0].clone()
    } else {
        "Finished with Issues".to_owned()
    };
    let group = normalize_whitespace(text(event, "group"));
    let title = if group.is_empty() {
        titles.join("; ")
    } else {
        group
    };
    format!(
        "Subagent Tasks {outcome}: {} ({} tasks)",
        short_title(&title),
        results.len()
    )
}

fn delegation_attribution_line(event: &Value) -> Option<String> {
    let task_id =
        optional_text(event, "owner_task_id").or_else(|| optional_text(event, "task_id"))?;
    if !task_id.starts_with("sa-") {
        return None;
    }
    Some(format!("Started by subagent {task_id} (delegate_task)."))
}

fn format_task_failure_notice(event: &Value, delegation_id: &str) -> String {
    let first = event
        .get("results")
        .and_then(Value::as_array)
        .and_then(|results| results.first())
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let goals = event.get("goals").and_then(Value::as_array);
    let idx = first.get("task_index").and_then(Value::as_u64).unwrap_or(0) as usize;
    let n = event
        .get("n_tasks")
        .and_then(Value::as_u64)
        .or_else(|| goals.map(|g| g.len() as u64))
        .unwrap_or(0);
    let goal = goals
        .and_then(|goals| goals.get(idx))
        .and_then(Value::as_str)
        .or_else(|| first.get("goal").and_then(Value::as_str))
        .unwrap_or("");
    let error: String = first
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .replace('\n', " ")
        .chars()
        .take(400)
        .collect();
    let status = optional_text(&first, "status").unwrap_or("?");
    let duration = int_text(&first, "duration_seconds", "?");
    let mut lines = vec![
        format!(
            "[ASYNC DELEGATION TASK FAILED — {delegation_id}, task {}/{}]",
            idx + 1,
            n
        ),
        "One subagent in a background fan-out you dispatched has failed while its siblings are still running. The batch's consolidated results will still arrive when the last sibling finishes; this is an early warning so you can re-dispatch or investigate now instead of then.".to_owned(),
    ];
    if !goal.is_empty() {
        lines.push(format!("Task: {goal}"));
    }
    let mut status_line = format!("Status: {status}   Duration: {duration}s");
    if !error.is_empty() {
        status_line.push_str(&format!("\nError: {error}"));
    }
    lines.push(status_line);
    if let Some(transcript) = optional_text(&first, "live_transcript") {
        lines.push(format!("Live transcript: {transcript}"));
    }
    lines.retain(|line| !line.is_empty());
    lines.join("\n")
}

fn recovery_lines(event: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let Some(status) = optional_text(event, "last_known_status") else {
        return lines;
    };
    lines.push(format!(
        "Last persisted unit status: {status} (before owner exit; not current liveness). Unrecorded outcomes remain unknown; inspect evidence before retrying side effects."
    ));
    let tails = event
        .get("transcript_tails")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(transcripts) = event.get("task_transcripts").and_then(Value::as_object) {
        for (index, path) in transcripts {
            if let Some(path) = path.as_str() {
                lines.push(format!(
                    "Task index {index} transcript (may be incomplete): {path}"
                ));
                if let Some(tail) = tails.get(index).and_then(Value::as_str)
                    && !tail.is_empty()
                {
                    lines.push(format!("--- last lines of task {index} transcript ---"));
                    lines.push(tail.to_owned());
                    lines.push("--- end ---".to_owned());
                }
            }
        }
    }
    if let Some(hint) = optional_text(event, "git_state_hint") {
        lines.push(format!("Owner working tree at recovery: {hint}"));
    }
    lines
}

fn has_fallback_chain(config: &Value) -> bool {
    ["fallback_providers", "fallback_models", "fallback_chain"]
        .iter()
        .any(|key| {
            config
                .get(*key)
                .and_then(Value::as_array)
                .is_some_and(|items| !items.is_empty())
        })
}

/// Config-level `model_not_found` notice lines, or `None` (fail-open) — once per batch.
/// Needs a model-not-found phrase AND the currently-configured model name in the same text,
/// so a stale task failing on a removed model is not mis-attributed to the config.
pub fn delegation_model_not_found_notice(
    results: &[Value],
    config: Option<&Value>,
) -> Option<Vec<String>> {
    let config = config?;
    let model = config.get("model").and_then(Value::as_str)?.to_lowercase();
    if model.is_empty() {
        return None;
    }
    let matched = results.iter().any(|result| {
        let combined = format!(
            "{} {}",
            result.get("error").and_then(Value::as_str).unwrap_or(""),
            result.get("summary").and_then(Value::as_str).unwrap_or(""),
        )
        .to_lowercase();
        combined.contains(&model)
            && MODEL_NOT_FOUND_PATTERNS
                .iter()
                .any(|pattern| combined.contains(pattern))
    });
    if !matched {
        return None;
    }
    let model = config.get("model").and_then(Value::as_str).unwrap_or("?");
    let provider = config
        .get("provider")
        .and_then(Value::as_str)
        .filter(|provider| !provider.is_empty())
        .unwrap_or("configured provider");
    let mut lines = vec![
        format!(
            "⚠ SUBAGENT MODEL REJECTED: the configured Subagent Model \"{model}\" was rejected by provider \"{provider}\" (HTTP 400: not a valid model ID)."
        ),
        "Every task in this batch failed for this reason before doing any work.".to_owned(),
        "Check Settings → Advanced → Subagent Model (or: hermes config get delegation.model)."
            .to_owned(),
    ];
    if !has_fallback_chain(config) {
        lines.push("No fallback chain is configured, so no failover was attempted.".to_owned());
    }
    Some(lines)
}

/// Blank + model-not-found notice block, or empty when the notice does not apply.
pub fn notice_lines(results: &[Value], config: Option<&Value>) -> Vec<String> {
    match delegation_model_not_found_notice(results, config) {
        Some(notice) => {
            let mut lines = vec![String::new()];
            lines.extend(notice);
            lines
        }
        None => Vec::new(),
    }
}

fn hhmm(timestamp: f64) -> String {
    chrono::DateTime::from_timestamp(timestamp as i64, 0)
        .map(|stamp| {
            stamp
                .with_timezone(&chrono::Local)
                .format("%H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "?".to_owned())
}

/// A mixed unit's line for a child `delegation.auto_resume` will continue; a give-up's
/// terminal failure carries its own reason in `error`.
pub fn auto_resume_lines(result: &Value) -> Vec<String> {
    let Some(subagent_id) = optional_text(result, "subagent_id") else {
        return Vec::new();
    };
    if bool_field(result, "auto_gave_up") {
        return match optional_text(result, "transcript_tail") {
            Some(tail) => vec![format!("Last transcript tail:\n{tail}")],
            None => vec![
                "Not resumed automatically any more; continue it by hand or re-dispatch it."
                    .to_owned(),
            ],
        };
    }
    let Some(auto) = result.get("auto_resume").filter(|value| value.is_object()) else {
        return Vec::new();
    };
    let when = match auto.get("at").and_then(Value::as_f64) {
        Some(at) => format!("at {}", hhmm(at)),
        None => "once the gateway is back up".to_owned(),
    };
    let attempt = auto.get("attempt").and_then(Value::as_u64).unwrap_or(1);
    let mut waiting = format!("waiting to resume {when} (attempt {attempt} of 2)");
    if let Some(gives_up_at) = auto.get("gives_up_at").and_then(Value::as_f64) {
        waiting.push_str(&format!("; gives up at {}", hhmm(gives_up_at)));
    }
    vec![format!(
        "Subagent {subagent_id} is {waiting}, on its own conversation and worktree. Do not re-dispatch it: its result, or one failure if it gives up, will arrive here. To cancel it, call delegate_task(action='stop', subagent_id='{subagent_id}')."
    )]
}

/// What the parent should do about a failed child, when its classified reason names a remedy.
pub fn failure_recovery_lines(result: &Value) -> Vec<String> {
    let Some(reason) = result.get("failure_reason").and_then(Value::as_str) else {
        return Vec::new();
    };
    if reason == "content_policy_blocked" {
        return vec![CONTENT_POLICY_RECOVERY.to_owned()];
    }
    if NON_RETRYABLE_REASONS.contains(&reason) && reason != "interpreter_shutdown" {
        return vec![format!(
            "This failure ({reason}) repeats for the same task on the same model and provider, so do not re-dispatch it unchanged: re-dispatch it with delegate_task on a different model or provider only if that avoids the cause, otherwise tell the user what failed."
        )];
    }
    Vec::new()
}

fn preamble(
    event: &Value,
    title: &str,
    intro: &str,
    completed_at: f64,
    with_goal: bool,
) -> Vec<String> {
    let mut lines = vec![title.to_owned(), intro.to_owned(), String::new()];
    if let Some(dispatched_at) = number(event, "dispatched_at") {
        let age = format_age(completed_at - dispatched_at);
        let ts = chrono::DateTime::from_timestamp(dispatched_at as i64, 0)
            .map(|stamp| {
                stamp
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            })
            .unwrap_or_else(|| "?".to_owned());
        lines.push(format!("Dispatched: {ts} ({age} ago)"));
    }
    if with_goal {
        lines.push(format!("Original goal: {}", text(event, "goal")));
    }
    if let Some(context) = optional_text(event, "context") {
        lines.push(format!("Context you provided: {context}"));
    }
    if let Some(toolsets) = event.get("toolsets").and_then(Value::as_array) {
        let names: Vec<&str> = toolsets.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            lines.push(format!("Toolsets: {}", names.join(", ")));
        }
    }
    let role = optional_text(event, "role").unwrap_or("leaf");
    let model = optional_text(event, "model")
        .map(|model| format!("   Model: {model}"))
        .unwrap_or_default();
    lines.push(format!("Role: {role}{model}"));
    lines
}

fn accounting_lines(result: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(handed) = result.get("handed_off_processes").and_then(Value::as_array) {
        for item in handed {
            let sid = text(item, "session_id");
            let command: String = text(item, "command").chars().take(120).collect();
            lines.push(format!(
                "Handed off to you: {sid} ({command}) — {}. You own it now; its completion notice will arrive here.",
                text(item, "note")
            ));
        }
    }
    if let Some(orphans) = result.get("orphaned_processes").and_then(Value::as_array)
        && !orphans.is_empty()
    {
        let detail: Vec<String> = orphans
            .iter()
            .map(|item| {
                let command: String = text(item, "command").chars().take(100).collect();
                format!(
                    "{} `{command}` ({}s)",
                    text(item, "session_id"),
                    int_text(item, "runtime_seconds", "?")
                )
            })
            .collect();
        lines.push(format!(
            "Child left {} background process(es) running that were TERMINATED with it (subagent process notices never reach you): {}. Re-launch in this session anything you still need.",
            orphans.len(),
            detail.join("; ")
        ));
    }
    if let Some(unread) = result.get("unread_completions").and_then(Value::as_array) {
        for item in unread {
            let command: String = text(item, "command").chars().take(100).collect();
            lines.push(format!(
                "Child's process {} `{command}` finished (exit code {}) but the child never read its result; output tail:\n{}",
                text(item, "session_id"),
                int_text(item, "exit_code", "?"),
                text(item, "output_tail")
            ));
        }
    }
    lines
}

fn format_batch_delegation(
    event: &Value,
    delegation_id: &str,
    completed_at: f64,
    config: Option<&Value>,
) -> String {
    let results: Vec<&Value> = event
        .get("results")
        .and_then(Value::as_array)
        .map(|items| items.iter().collect())
        .unwrap_or_default();
    let goals: Vec<&Value> = event
        .get("goals")
        .and_then(Value::as_array)
        .map(|items| items.iter().collect())
        .unwrap_or_default();
    let n = if goals.is_empty() {
        results.len()
    } else {
        goals.len()
    };
    let n_unit = if results.is_empty() {
        goals.len()
    } else {
        results.len()
    };
    let unit = if let Some(group) = optional_text(event, "group") {
        format!("group '{group}' ({n_unit} subagent(s))")
    } else {
        format!("{n_unit} subagent(s)")
    };
    let intro = format!(
        "A background fan-out unit you dispatched earlier — {unit} — has finished; its consolidated results are below. Any other units from the same delegate_task call report separately as they finish. You may have moved on since dispatching — act on these or re-dispatch if things have changed. If you are still waiting on siblings, end your turn after acting on this one."
    );
    let mut lines = preamble(
        event,
        &format!("[ASYNC DELEGATION BATCH COMPLETE — {delegation_id}]"),
        &intro,
        completed_at,
        false,
    );
    let total_duration = event
        .get("total_duration_seconds")
        .or_else(|| event.get("duration_seconds"))
        .map(|value| value.to_string())
        .unwrap_or_else(|| "?".into());
    if let Some(last) = lines.last_mut() {
        last.push_str(&format!("   Total duration: {total_duration}s"));
    }
    lines.extend(recovery_lines(event));
    if let Some(stalled) = number(event, "stalled_after_quiet_seconds")
        && results.iter().any(|result| {
            let status = text(result, "status");
            STOPPED.contains(&status)
        })
    {
        lines.push(format!(
            "The stall monitor stopped this unit after {stalled}s without progress: an interrupted task below was stuck, not stopped by you or the user."
        ));
    }
    if let Some(error) = optional_text(event, "error")
        && results.is_empty()
    {
        lines.push("--- ERROR ---".into());
        lines.push(format!("The batch did not complete successfully: {error}"));
        return lines.join("\n");
    }
    lines.extend(notice_lines(
        &results
            .iter()
            .map(|result| (*result).clone())
            .collect::<Vec<_>>(),
        config,
    ));
    let mut sorted = results.clone();
    sorted.sort_by_key(|result| {
        result
            .get("task_index")
            .and_then(Value::as_i64)
            .unwrap_or(0)
    });
    for result in sorted {
        let idx = result
            .get("task_index")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let truncated = is_truncated(result);
        let status = optional_text(result, "status").unwrap_or("?");
        let summary = optional_text(result, "summary");
        let error = optional_text(result, "error");
        let goal = goals
            .get(idx)
            .copied()
            .and_then(Value::as_str)
            .or_else(|| optional_text(result, "goal"))
            .unwrap_or("");
        let icon = if truncated {
            "⚠"
        } else if is_done(status) {
            "✓"
        } else {
            "✗"
        };
        let mut header = format!("--- {icon} TASK {}/{n}", idx + 1);
        if !goal.is_empty() {
            header.push_str(&format!(": {goal}"));
        }
        header.push_str(&format!("  (status={status}"));
        if let Some(api_calls) = result.get("api_calls").filter(|value| !value.is_null())
            && api_calls.as_u64().unwrap_or(0) > 0
        {
            header.push_str(&format!(", api_calls={api_calls}"));
        }
        if let Some(duration) = result
            .get("duration_seconds")
            .filter(|value| !value.is_null())
        {
            header.push_str(&format!(", {duration}s"));
        }
        if truncated {
            header.push_str(", TRUNCATED: hit max_iterations — work may be incomplete");
        }
        header.push_str(") ---");
        lines.push(String::new());
        lines.push(header);
        if is_done(status) && summary.is_some() {
            if truncated {
                lines.push(TRUNCATED_SUMMARY_NOTE.into());
            }
            if let Some(summary) = summary {
                lines.push(summary.to_owned());
            }
        } else if let Some(summary) = summary {
            if let Some(error) = error {
                lines.push(format!("({status}: {error})"));
            }
            lines.push("Partial output:".into());
            lines.push(summary.to_owned());
        } else {
            let error = error.map(|error| format!(": {error}")).unwrap_or_default();
            lines.push(format!("(no summary — status={status}{error})"));
        }
        if !is_done(status) {
            let auto = auto_resume_lines(result);
            if !auto.is_empty() {
                lines.extend(auto);
            } else {
                lines.extend(failure_recovery_lines(result));
            }
        }
        if let Some(transcript) = optional_text(result, "live_transcript") {
            lines.push(format!(
                "Full live transcript (complete tool/assistant trace): {transcript}"
            ));
        }
        lines.extend(accounting_lines(result));
    }
    lines.join("\n")
}

fn heartbeat_output_tail_impl(output: &str, omitted: u64) -> (String, u64) {
    let count = output.chars().count();
    if count > HEARTBEAT_OUTPUT_CHARS {
        let omitted = omitted.saturating_add((count - HEARTBEAT_OUTPUT_CHARS) as u64);
        let tail: String = output
            .chars()
            .skip(count - HEARTBEAT_OUTPUT_CHARS)
            .collect();
        (tail, omitted)
    } else {
        (output.to_owned(), omitted)
    }
}

pub fn heartbeat_output_tail(output: &str, omitted: u64) -> (String, u64) {
    heartbeat_output_tail_impl(output, omitted)
}

pub fn join_heartbeat_outputs(earlier: &Value, later: &Value) -> Value {
    let earlier_cut = earlier.get("omitted").and_then(Value::as_u64).unwrap_or(0);
    let earlier_text = text(earlier, "output");
    let later_cut = later.get("omitted").and_then(Value::as_u64).unwrap_or(0);
    let later_text = text(later, "output");
    let (output, omitted) = if later_cut > 0 {
        heartbeat_output_tail_impl(
            later_text,
            earlier_cut + earlier_text.chars().count() as u64 + later_cut,
        )
    } else {
        heartbeat_output_tail_impl(&format!("{earlier_text}{later_text}"), earlier_cut)
    };
    serde_json::json!({"output": output, "omitted": omitted})
}

pub fn heartbeat_output_text(event: &Value) -> String {
    let omitted = event.get("omitted").and_then(Value::as_u64).unwrap_or(0);
    let output = text(event, "output");
    if omitted > 0 {
        format!("...({omitted} earlier characters omitted)\n{output}")
    } else {
        output.to_owned()
    }
}

pub fn heartbeat_display_text(event: &Value) -> String {
    let command = short_command(text(event, "command"));
    let age = format_age(number(event, "elapsed").unwrap_or(0.0));
    if command.is_empty() {
        format!("Background Process Output after {age}")
    } else {
        format!("Background Process Output after {age}: {command}")
    }
}

/// Format a completion-queue event into an `[IMPORTANT: ...]` message.
pub fn format_async_delegation(event: &Value) -> String {
    format_async_delegation_with_config(event, None)
}

/// Render an async-delegation event with an explicit `delegation:` config block (model,
/// provider, fallback chain) for the config-level `model_not_found` notice.
pub fn format_async_delegation_with_config(event: &Value, config: Option<&Value>) -> String {
    let delegation_id = optional_text(event, "delegation_id").unwrap_or("unknown");
    let completed_at = number(event, "completed_at").unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64())
    });
    if bool_field(event, "task_failure_notice") {
        return format_task_failure_notice(event, delegation_id);
    }
    if bool_field(event, "is_batch") || event.get("results").is_some_and(Value::is_array) {
        return format_batch_delegation(event, delegation_id, completed_at, config);
    }
    let status = status_of(event);
    let summary = optional_text(event, "summary");
    let error = optional_text(event, "error");
    let truncated = is_truncated(event);
    let intro = "A background subagent you dispatched earlier has finished. You may have moved on since dispatching it; the full task source is below so you can act on the result or re-dispatch if things have changed.";
    let mut lines = preamble(
        event,
        &format!("[ASYNC DELEGATION COMPLETE — {delegation_id}]"),
        intro,
        completed_at,
        true,
    );
    let mut status_line = format!(
        "Status: {status}   Duration: {}s",
        int_text(event, "duration_seconds", "?")
    );
    if let Some(api_calls) = event.get("api_calls").filter(|value| !value.is_null()) {
        status_line = format!(
            "Status: {status}   API calls: {api_calls}   Duration: {}s",
            int_text(event, "duration_seconds", "?")
        );
    }
    if truncated {
        status_line.push_str(" [TRUNCATED: hit max_iterations — work may be incomplete]");
    }
    lines.extend(notice_lines(std::slice::from_ref(event), config));
    lines.push(status_line);
    lines.push("--- RESULT ---".into());
    if is_done(&status) && summary.is_some() {
        if truncated {
            lines.push(TRUNCATED_SUMMARY_NOTE.into());
        }
        if let Some(summary) = summary {
            lines.push(summary.to_owned());
        }
    } else {
        if status == "interrupted" {
            lines.push(match error {
                Some(error) if !error.is_empty() => {
                    format!("The subagent was interrupted before completing: {error}")
                }
                _ => "The subagent was interrupted before completing.".into(),
            });
        } else {
            let detail = error
                .filter(|error| !error.is_empty())
                .map(|error| format!("\n{error}"))
                .unwrap_or_default();
            lines.push(format!(
                "The subagent did not complete successfully (status={status}).{detail}"
            ));
            lines.extend(recovery_lines(event));
        }
        if let Some(summary) = summary {
            lines.push("Partial output:".into());
            lines.push(summary.to_owned());
        }
    }
    lines.join("\n")
}

/// Render a process/notification event with an explicit `delegation:` config block.
pub fn format_process_notification_with_config(
    event: &Value,
    config: Option<&Value>,
) -> Option<String> {
    let event_type = match event.get("type").and_then(Value::as_str) {
        Some(kind) if !kind.is_empty() => kind,
        _ => "completion",
    };
    if event_type == "async_delegation" {
        return Some(format_async_delegation_with_config(event, config));
    }
    format_process_notification(event)
}

pub fn format_process_notification(event: &Value) -> Option<String> {
    let event_type = match event.get("type").and_then(Value::as_str) {
        Some(kind) if !kind.is_empty() => kind,
        _ => "completion",
    };
    if matches!(
        event_type,
        "watch_disabled" | "watch_overflow_tripped" | "watch_overflow_released"
    ) {
        return Some(format!("[IMPORTANT: {}]", text(event, "message")));
    }
    if event_type == "async_delegation" {
        return Some(format_async_delegation(event));
    }
    let sid = optional_text(event, "session_id").unwrap_or("unknown");
    let cmd = optional_text(event, "command").unwrap_or("unknown");
    let attribution = if let Some(note) = optional_text(event, "handoff_note") {
        Some(format!(
            "Handed off to you by a subagent before it finished. Purpose: {note}"
        ))
    } else {
        delegation_attribution_line(event)
    };
    let attribution = attribution
        .map(|line| format!("{line}\n"))
        .unwrap_or_default();
    if event_type == "heartbeat" {
        let seq = int_text(event, "seq", "?");
        let age = format_age(number(event, "elapsed").unwrap_or(0.0));
        let interval = int_text(event, "interval", "?");
        return Some(format!(
            "[Background process {sid} heartbeat #{seq} — still running after {age} (next in {interval}s when there is new output; you will also be told when it exits).\n{attribution}Command: {cmd}\nOutput since last heartbeat:\n{}]",
            heartbeat_output_text(event)
        ));
    }
    if event_type == "watch_match" {
        let suppressed = event.get("suppressed").and_then(Value::as_u64).unwrap_or(0);
        let pattern = optional_text(event, "pattern").unwrap_or("?");
        let suffix = if suppressed > 0 {
            format!("\n({suppressed} earlier matches were suppressed by rate limit)")
        } else {
            String::new()
        };
        return Some(format!(
            "[IMPORTANT: Background process {sid} matched watch pattern \"{pattern}\".\n{attribution}Command: {cmd}\nMatched output:\n{}{suffix}]",
            text(event, "output")
        ));
    }
    let exit = event
        .get("exit_code")
        .cloned()
        .unwrap_or_else(|| Value::String("?".into()));
    let exit_text = exit
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| exit.to_string());
    let mut output = text(event, "output").to_owned();
    let signal = if matches!(exit.as_i64(), Some(-15) | Some(143)) {
        ", SIGTERM"
    } else {
        ""
    };
    if !attribution.is_empty() && output.chars().count() > 600 {
        let tail: String = output.chars().skip(output.chars().count() - 600).collect();
        output = format!(
            "...(output trimmed — subagent-owned process; see the delegation's live transcript for full output)\n{tail}"
        );
    } else if let Some(cut) = event.get("output_cut").and_then(Value::as_u64) {
        output = format!(
            "...(first {cut} characters cut — process(action=\"log\", session_id=\"{sid}\") has the full output)\n{output}"
        );
    }
    let reason = event
        .get("completion_reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("exited");
    let status = if reason == "killed" {
        format!(
            "terminated by {}",
            optional_text(event, "termination_source").unwrap_or("Hermes")
        )
    } else if reason == "lost" {
        "marked lost because the process backend disappeared".to_owned()
    } else if is_zero_exit(&exit) {
        "completed normally".to_owned()
    } else {
        "exited".to_owned()
    };
    Some(format!(
        "[IMPORTANT: Background process {sid} {status} (exit code {exit_text}{signal}).\n{attribution}Command: {cmd}\nOutput:\n{output}]"
    ))
}

/// Group consecutive completions only; watches and delegations are barriers.
pub fn group_process_notifications(
    notifications: Vec<(Value, String)>,
) -> Vec<Vec<(Value, String)>> {
    let mut groups = Vec::new();
    let mut batch = Vec::new();
    for (event, text) in notifications {
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty())
            .unwrap_or("completion");
        if kind == "completion" {
            batch.push((event, text));
        } else {
            if !batch.is_empty() {
                groups.push(std::mem::take(&mut batch));
            }
            groups.push(vec![(event, text)]);
        }
    }
    if !batch.is_empty() {
        groups.push(batch);
    }
    groups
}

/// Keep completion identity until the owning surface starts its turn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProcessNotificationBatch {
    pub notifications: Vec<(Value, String)>,
}

impl ProcessNotificationBatch {
    pub fn new(notifications: Vec<(Value, String)>) -> Self {
        Self { notifications }
    }

    fn live<F>(&self, is_consumed: &F) -> Vec<&(Value, String)>
    where
        F: Fn(&str) -> bool,
    {
        self.notifications
            .iter()
            .filter(|(event, _)| !is_consumed(text(event, "session_id")))
            .collect()
    }

    pub fn render<F>(&self, is_consumed: &F) -> Option<String>
    where
        F: Fn(&str) -> bool,
    {
        let messages: Vec<&str> = self
            .live(is_consumed)
            .into_iter()
            .map(|(_, text)| text.as_str())
            .collect();
        if messages.is_empty() {
            return None;
        }
        if messages.len() == 1 {
            return Some(messages[0].to_owned());
        }
        let header = format!(
            "[IMPORTANT: {} background processes completed. Treat these results as one batch and give one consolidated response; preserve failures and actionable results.]",
            messages.len()
        );
        Some(format!("{header}\n\n{}", messages.join("\n\n")))
    }

    pub fn display_text<F>(&self, is_consumed: &F) -> String
    where
        F: Fn(&str) -> bool,
    {
        let events: Vec<Value> = self
            .live(is_consumed)
            .into_iter()
            .map(|(event, _)| event.clone())
            .collect();
        process_completion_display_text(&events)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineNotification {
    pub text: String,
    pub display_text: String,
    pub display_kind: String,
    pub notification_category: String,
}

impl TimelineNotification {
    pub fn new(
        text: impl Into<String>,
        display_text: impl Into<String>,
        display_kind: impl Into<String>,
        notification_category: impl Into<String>,
    ) -> Self {
        Self {
            text: text.into(),
            display_text: display_text.into(),
            display_kind: display_kind.into(),
            notification_category: notification_category.into(),
        }
    }

    pub fn for_delegation(text: impl Into<String>, event: &Value) -> Self {
        let category = if diagnostic_process_event(event) {
            "diagnostic"
        } else {
            "result"
        };
        Self::new(
            text,
            async_delegation_display_text(event),
            "async_delegation_complete",
            category,
        )
    }

    pub fn for_process_completion(text: impl Into<String>, events: &[Value]) -> Self {
        Self::new(
            text,
            process_completion_display_text(events),
            PROCESS_COMPLETE_DISPLAY_KIND,
            "result",
        )
    }

    pub fn for_heartbeat(text: impl Into<String>, event: &Value) -> Self {
        Self::new(
            text,
            heartbeat_display_text(event),
            HEARTBEAT_DISPLAY_KIND,
            "result",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn completion(sid: &str, exit_code: i64) -> Value {
        json!({
            "type": "completion",
            "session_id": sid,
            "command": "cd /tmp && bash long-build.sh",
            "exit_code": exit_code,
            "completion_reason": "exited",
            "output": "web tsc=0\nSECRET_OUTPUT_LINE"
        })
    }

    #[test]
    fn process_completion_renders_full_output_and_compact_display_text() {
        let event = completion("proc_abc", 0);
        let message = format_process_notification(&event).unwrap();
        assert!(message.starts_with(
            "[IMPORTANT: Background process proc_abc completed normally (exit code 0)."
        ));
        assert!(message.contains("SECRET_OUTPUT_LINE"));
        assert!(message.ends_with(']'));

        let display = process_completion_display_text(&[event]);
        assert!(display.contains("long-build.sh"), "{display}");
        assert!(
            display.starts_with("Background Process Finished:"),
            "{display}"
        );
        assert!(!display.contains("SECRET_OUTPUT_LINE"));
        assert_eq!(
            process_completion_display_text(&[completion("a", 0), completion("b", 1)]),
            "2 Background Processes Finished"
        );
        assert!(process_completion_display_text(&[completion("x", 7)]).contains("(exit 7)"));
    }

    #[test]
    fn cut_output_points_at_the_log_and_says_so() {
        let base = json!({
            "type": "completion",
            "session_id": "proc_abc",
            "command": "hermes peer dm mini",
            "exit_code": 0,
            "output": "Reply from mini:\ntail"
        });
        let mut cut_event = base.as_object().cloned().unwrap_or_default();
        cut_event.insert("output_cut".into(), json!(3000));
        let cut = format_process_notification(&Value::Object(cut_event)).unwrap();
        assert!(cut.contains("3000") && cut.contains("proc_abc"));
        assert!(cut.ends_with("Reply from mini:\ntail]"));
        assert!(!format_process_notification(&base).unwrap().contains("cut"));
    }

    #[test]
    fn heartbeat_and_watch_events_render_and_tail_output() {
        let beat = json!({
            "type": "heartbeat", "session_id": "proc_hb", "command": "long-build.sh",
            "seq": 3, "elapsed": 422, "interval": 60,
            "output": format!("web tsc=0\n{}", "y".repeat(2100))
        });
        let rendered = format_process_notification(&beat).unwrap();
        assert!(rendered.contains("heartbeat #3"));
        assert!(rendered.contains("web tsc=0"));
        let display = heartbeat_display_text(&beat);
        assert!(display.contains("Background Process Output after 7m2s"));
        assert!(!display.contains("SECRET"));

        let matched = format_process_notification(&json!({
            "type": "watch_match", "session_id": "proc_w", "command": "tail -f app.log",
            "pattern": "ERROR", "output": "ERROR: disk full", "suppressed": 2
        }))
        .unwrap();
        assert!(matched.contains("matched watch pattern \"ERROR\""));
        assert!(matched.contains("2 earlier matches were suppressed"));
        assert_eq!(
            format_process_notification(&json!({
                "type": "watch_disabled", "message": "watch disabled (lifetime cap)"
            }))
            .unwrap(),
            "[IMPORTANT: watch disabled (lifetime cap)]"
        );

        let earlier = json!({"output": "abc", "omitted": 0});
        let later = json!({"output": "def", "omitted": 0});
        assert_eq!(
            join_heartbeat_outputs(&earlier, &later),
            json!({"output": "abcdef", "omitted": 0})
        );
        assert_eq!(heartbeat_output_tail("abcdef", 2), ("abcdef".to_owned(), 2));
        let long = "z".repeat(HEARTBEAT_OUTPUT_CHARS + 3);
        let (tail, omitted) = heartbeat_output_tail(&long, 1);
        assert_eq!(tail.chars().count(), HEARTBEAT_OUTPUT_CHARS);
        assert_eq!(omitted, 4);
        assert_eq!(
            heartbeat_output_text(&json!({"output": "tail", "omitted": 5})),
            "...(5 earlier characters omitted)\ntail"
        );
    }

    #[test]
    fn async_delegation_display_text_matches_surface_titles() {
        let grouped = json!({
            "group": "Review",
            "goals": ["First", "Second"],
            "results": [
                {"task_index": 0, "status": "completed"},
                {"task_index": 1, "status": "failed"}
            ]
        });
        assert_eq!(
            async_delegation_display_text(&grouped),
            "Subagent Tasks Finished with Issues: Review (2 tasks)"
        );
        let early = json!({
            "group": "Review",
            "goals": ["First", "Second"],
            "task_failure_notice": true,
            "results": [{"task_index": 1, "status": "failed"}]
        });
        assert_eq!(
            async_delegation_display_text(&early),
            "Subagent Task Failed: Second"
        );
        let mut completed = grouped.clone();
        completed["results"][1]["status"] = json!("completed");
        assert_eq!(
            async_delegation_display_text(&completed),
            "Subagent Tasks Completed: Review (2 tasks)"
        );
        assert_eq!(
            async_delegation_display_text(&json!({"goal": "Legacy task", "status": "timeout"})),
            "Subagent Task Timed Out: Legacy task"
        );
        assert!(
            async_delegation_display_text(&json!({"results": [], "error": "Worker crashed"}))
                .contains("Failed")
        );
    }

    #[test]
    fn async_delegation_formats_single_and_batch_events() {
        let single = json!({
            "type": "async_delegation",
            "delegation_id": "deleg_1",
            "goal": "audit",
            "status": "completed",
            "summary": "done",
            "api_calls": 3,
            "duration_seconds": 12,
            "dispatched_at": 1_700_000_000.0,
            "completed_at": 1_700_000_012.0,
            "model": "main-model"
        });
        let text = format_process_notification(&single).unwrap();
        assert!(text.starts_with("[ASYNC DELEGATION COMPLETE — deleg_1]"));
        assert!(text.contains("Original goal: audit"));
        assert!(text.contains("Status: completed   API calls: 3   Duration: 12s"));
        assert!(text.contains("--- RESULT ---\ndone"));

        let batch = json!({
            "type": "async_delegation",
            "delegation_id": "deleg_b",
            "is_batch": true,
            "goals": ["one", "two"],
            "results": [
                {"task_index": 0, "status": "completed", "summary": "ok", "api_calls": 2, "duration_seconds": 1},
                {"task_index": 1, "status": "failed", "error": "boom", "summary": "partial"}
            ],
            "total_duration_seconds": 3
        });
        let text = format_process_notification(&batch).unwrap();
        assert!(text.starts_with("[ASYNC DELEGATION BATCH COMPLETE — deleg_b]"));
        assert!(text.contains("2 subagent(s)"));
        assert!(text.contains("--- ✓ TASK 1/2: one"));
        assert!(text.contains("--- ✗ TASK 2/2: two"));
        assert!(text.contains("Partial output:\npartial"));
    }

    #[test]
    fn child_process_notifications_are_suppressed_unless_configured() {
        let child = json!({
            "type": "completion", "session_id": "proc_1", "owner_task_id": "sa-child-1",
            "command": "sleep", "exit_code": 0, "output": "done"
        });
        assert!(is_child_process_notification(&child));
        assert!(!should_surface_notification(&child, false));
        assert!(should_surface_notification(&child, true));
        let delegation = json!({"type": "async_delegation", "owner_task_id": "sa-child-1"});
        assert!(!is_child_process_notification(&delegation));
        assert!(should_surface_notification(&delegation, false));
        assert!(diagnostic_process_event(
            &json!({"task_failure_notice": true})
        ));
        assert!(!diagnostic_process_event(&child));
    }

    #[test]
    fn batches_group_consecutive_completions_and_respect_consumed() {
        let a = (completion("proc_a", 0), "A".to_owned());
        let b = (completion("proc_b", 0), "B".to_owned());
        let watch = (
            json!({"type": "watch_match", "session_id": "proc_w"}),
            "W".to_owned(),
        );
        let c = (completion("proc_c", 0), "C".to_owned());
        let groups =
            group_process_notifications(vec![a.clone(), b.clone(), watch.clone(), c.clone()]);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].len(), 2);
        assert_eq!(groups[1].len(), 1);
        assert_eq!(groups[2].len(), 1);

        let batch = ProcessNotificationBatch::new(vec![a, b]);
        assert_eq!(
            batch.render(&|_| false).unwrap(),
            "[IMPORTANT: 2 background processes completed. Treat these results as one batch and give one consolidated response; preserve failures and actionable results.]\n\nA\n\nB"
        );
        assert!(
            batch
                .render(&|sid| sid == "proc_a" || sid == "proc_b")
                .is_none()
        );
        assert_eq!(
            batch.display_text(&|sid| sid == "proc_a"),
            process_completion_display_text(&[completion("proc_b", 0)])
        );

        let notification =
            TimelineNotification::for_process_completion("A", &[completion("proc_a", 0)]);
        assert_eq!(notification.display_kind, PROCESS_COMPLETE_DISPLAY_KIND);
        assert_eq!(notification.notification_category, "result");
        let delegation = TimelineNotification::for_delegation(
            "text",
            &json!({"task_failure_notice": true, "results": [{"status": "failed"}]}),
        );
        assert_eq!(delegation.notification_category, "diagnostic");
        assert_eq!(delegation.display_kind, "async_delegation_complete");
    }

    #[test]
    fn wake_and_resume_policies_distinguish_delegation_final_and_process_exit() {
        let failed = json!({
            "type": "async_delegation", "delegation_id": "d1",
            "results": [{"status": "failed", "error": "boom"}]
        });
        assert!(delegation_wakes_parent(&failed));
        assert!(completion_resumes_parent(&failed));
        assert!(!delegation_wakes_parent(&json!({
            "type": "async_delegation", "task_failure_notice": true, "results": [{"status": "failed"}]
        })));
        assert!(!delegation_wakes_parent(&json!({
            "type": "async_delegation", "results": [{"status": "interrupted"}]
        })));
        assert!(!delegation_wakes_parent(&json!({
            "type": "async_delegation", "role": "cron_run", "results": [{"status": "failed"}]
        })));
        assert!(completion_resumes_parent(&json!({"type": "completion"})));
        assert!(!completion_resumes_parent(&json!({"type": "heartbeat"})));
        assert!(delegation_wakes_parent(&json!({
            "type": "async_delegation", "stalled_after_quiet_seconds": 30,
            "results": [{"status": "interrupted"}]
        })));
    }

    #[test]
    fn age_formatting_matches_upstream_examples() {
        assert_eq!(format_age(45.0), "45s");
        assert_eq!(format_age(18.0 * 60.0), "18m");
        assert_eq!(format_age(2.0 * 3600.0 + 3.0 * 60.0), "2h3m");
        assert_eq!(format_age(125.0), "2m5s");
        assert_eq!(format_age(f64::NAN), "?");
    }
    #[test]
    fn model_not_found_notice_emits_once_for_configured_model_and_fallback_chain() {
        let model = "upstage/solar-pro-4";
        let results = vec![
            json!({
                "task_index": 0, "status": "failed", "exit_reason": "error",
                "goal": "Create bridge module",
                "error": "HTTP 400: upstage/solar-pro-4 is not a valid model ID",
                "summary": "HTTP 400: upstage/solar-pro-4 is not a valid model ID",
            }),
            json!({"task_index": 1, "status": "completed", "goal": "B", "summary": "ok"}),
        ];
        let event = json!({
            "type": "async_delegation", "delegation_id": "deleg_97654", "is_batch": true,
            "results": results, "goals": ["Create bridge module", "B"], "status": "completed",
        });
        let config = json!({"model": model, "provider": "openrouter"});
        let text = format_async_delegation_with_config(&event, Some(&config));
        assert_eq!(text.matches("SUBAGENT MODEL REJECTED").count(), 1, "{text}");
        assert!(text.contains("upstage/solar-pro-4") && text.contains("openrouter"));
        assert!(text.contains("No fallback chain is configured"), "{text}");
        assert!(text.find("SUBAGENT MODEL REJECTED") < text.find("TASK 1/2"));

        let with_fallback = json!({
            "model": model, "provider": "openrouter",
            "fallback_providers": [{"provider": "openrouter", "model": "upstage/solar-pro4"}],
        });
        let text = format_async_delegation_with_config(&event, Some(&with_fallback));
        assert_eq!(text.matches("SUBAGENT MODEL REJECTED").count(), 1);
        assert!(!text.contains("No fallback chain is configured"), "{text}");

        let rate_limit = vec![json!({
            "task_index": 0, "status": "failed", "goal": "A", "error": "HTTP 429: rate limit exceeded"
        })];
        assert!(delegation_model_not_found_notice(&rate_limit, Some(&config)).is_none());
        let different = vec![json!({
            "task_index": 0, "status": "failed", "error": "HTTP 400: gpt-99 is not a valid model ID"
        })];
        assert!(delegation_model_not_found_notice(&different, Some(&config)).is_none());

        let single = json!({
            "type": "async_delegation", "delegation_id": "deleg_single", "goal": "task A",
            "model": model, "status": "failed",
            "error": "HTTP 400: upstage/solar-pro-4 is not a valid model ID",
            "summary": "HTTP 400: upstage/solar-pro-4 is not a valid model ID",
        });
        let text = format_process_notification_with_config(&single, Some(&config)).unwrap();
        assert_eq!(text.matches("SUBAGENT MODEL REJECTED").count(), 1, "{text}");
    }

    #[test]
    fn auto_resume_and_failure_recovery_rungs_render_on_failed_tasks() {
        let auto = json!({
            "subagent_id": "sa-1", "status": "failed",
            "auto_resume": {"at": 1_700_000_000.0, "attempt": 1, "gives_up_at": 1_700_003_600.0}
        });
        let lines = auto_resume_lines(&auto);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("Subagent sa-1 is waiting to resume at "));
        assert!(lines[0].contains("attempt 1 of 2") && lines[0].contains("gives up at"));
        assert!(auto_resume_lines(&json!({"status": "failed"})).is_empty());
        let gave_up = json!({
            "subagent_id": "sa-1", "auto_gave_up": true, "transcript_tail": "tail lines"
        });
        assert_eq!(
            auto_resume_lines(&gave_up),
            ["Last transcript tail:\ntail lines"]
        );
        assert_eq!(
            auto_resume_lines(&json!({"subagent_id": "sa-1", "auto_gave_up": true})),
            ["Not resumed automatically any more; continue it by hand or re-dispatch it."]
        );
        let policy = failure_recovery_lines(&json!({"failure_reason": "content_policy_blocked"}));
        assert!(policy[0].contains("do not re-dispatch it unchanged"));
        let auth = failure_recovery_lines(&json!({"failure_reason": "auth"}));
        assert!(auth[0].contains("This failure (auth) repeats"));
        assert!(
            failure_recovery_lines(&json!({"failure_reason": "interpreter_shutdown"})).is_empty()
        );
        assert!(failure_recovery_lines(&json!({})).is_empty());

        let event = json!({
            "type": "async_delegation", "delegation_id": "d2", "is_batch": true,
            "results": [
                {"task_index": 0, "status": "failed", "summary": "partial",
                 "failure_reason": "content_policy_blocked"},
                {"task_index": 1, "status": "failed", "subagent_id": "sa-2",
                 "auto_resume": {"attempt": 1}}
            ]
        });
        let text = format_async_delegation(&event);
        assert!(text.contains("content_policy_blocked"), "{text}");
        assert!(
            text.contains("Subagent sa-2 is waiting to resume once the gateway is back up"),
            "{text}"
        );
    }
}
