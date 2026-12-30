//! `hermes cron doctor` — read-only health checks over the profile's active cron jobs.
//!
//! Ports the local inspection slice of upstream `hermes_cli/cron.py::cron_doctor`: last-run and
//! delivery failures, dispatch lateness, missed fires, missing/overdue `next_run_at`, no-agent
//! scripts without a script, script/workdir presence, invalid timezones, unusable
//! `grace_minutes` and the cron-store write probe. Gateway liveness, quota holds and incident
//! records remain gaps.

use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde_json::Value;

use crate::cron_list::read_jobs;

const OVERDUE_GRACE_SECONDS: i64 = 15 * 60;

fn text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

pub(crate) fn short_reason(reason: &str) -> String {
    let first = reason.lines().next().unwrap_or_default();
    let collapsed = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        "no details".to_owned()
    } else if collapsed.chars().count() > 120 {
        format!("{}…", collapsed.chars().take(119).collect::<String>())
    } else {
        collapsed
    }
}

pub(crate) fn format_lateness(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as i64;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    let hours = minutes / 60;
    let days = hours / 24;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours % 24 > 0 {
        parts.push(format!("{}h", hours % 24));
    }
    if days == 0 && minutes % 60 > 0 {
        parts.push(format!("{}m", minutes % 60));
    }
    if parts.is_empty() {
        "0m".to_owned()
    } else {
        parts.join(" ")
    }
}

fn dispatch_kind_label(kind: &str) -> Option<&'static str> {
    match kind {
        "catch_up" => Some("catch-up after missed fire"),
        "late" => Some("late"),
        _ => None,
    }
}

pub(crate) fn overdue_seconds(next_run: &str) -> Option<i64> {
    let at = DateTime::parse_from_rfc3339(next_run).ok()?;
    Some(
        Utc::now()
            .signed_duration_since(at.with_timezone(&Utc))
            .num_seconds(),
    )
}

fn overdue_issue(next_run: &str) -> String {
    let Some(overdue) = overdue_seconds(next_run) else {
        return format!("next_run_at is not a valid timestamp: {next_run:?}");
    };
    if overdue <= OVERDUE_GRACE_SECONDS {
        return String::new();
    }
    let amount = if overdue >= 3600 {
        format!("{:.1}h", overdue as f64 / 3600.0)
    } else {
        format!("{}m", overdue / 60)
    };
    format!("next_run_at is {amount} overdue — job is not firing (is the scheduler running?)")
}

fn script_health(root: &Path, script: &str) -> Option<String> {
    let scripts_dir = root.join("scripts");
    let raw = Path::new(script);
    let path = if raw.is_absolute() {
        raw.to_owned()
    } else {
        scripts_dir.join(raw)
    };
    let resolved = path.canonicalize().unwrap_or(path.clone());
    let scripts_dir = scripts_dir
        .canonicalize()
        .unwrap_or_else(|_| scripts_dir.to_owned());
    if !resolved.starts_with(&scripts_dir) {
        return Some(format!(
            "script resolves outside {}: {script:?}",
            scripts_dir.display()
        ));
    }
    if !resolved.exists() {
        return Some(format!("script not found: {}", resolved.display()));
    }
    if !resolved.is_file() {
        return Some(format!("script path is not a file: {}", resolved.display()));
    }
    None
}

fn grace_issue(value: &Value) -> Option<String> {
    let minutes = match value {
        Value::Null => return None,
        Value::Bool(_) => {
            return Some(
                "grace_minutes is unusable (must be a whole number of minutes, not a boolean)"
                    .to_owned(),
            );
        }
        Value::String(text) => {
            if text.trim().is_empty() {
                return None;
            }
            text.trim().parse::<i64>().ok()
        }
        Value::Number(number) => number.as_i64(),
        _ => None,
    };
    match minutes {
        Some(minutes) if (0..=24 * 60).contains(&minutes) => None,
        Some(minutes) => Some(format!(
            "grace_minutes is unusable (must be between 0 and 1440, got {minutes})"
        )),
        None => Some("grace_minutes is unusable (must be a whole number of minutes)".to_owned()),
    }
}

fn issues_for_job(root: &Path, job: &Value) -> Vec<String> {
    let mut issues = Vec::new();
    let object = job.as_object();
    let last_status = text(object.and_then(|object| object.get("last_status")))
        .unwrap_or_default()
        .to_lowercase();
    if !last_status.is_empty()
        && !matches!(
            last_status.as_str(),
            "ok" | "delivery_failed" | "delivery_queued"
        )
    {
        let error = text(object.and_then(|object| object.get("last_error")))
            .unwrap_or_else(|| "unknown error".to_owned());
        issues.push(format!("last run failed: {error}"));
    }
    if let Some(error) = text(object.and_then(|object| object.get("last_delivery_error"))) {
        let id =
            text(object.and_then(|object| object.get("id"))).unwrap_or_else(|| "<id>".to_owned());
        issues.push(format!(
            "last run finished but the result was not delivered ({}). Check the target with `hermes cron status` or change it with `hermes cron edit {id} --deliver <target>`.",
            short_reason(&error)
        ));
    }
    if let Some(unverified) = object.and_then(|object| object.get("last_delivery_unverified"))
        && !unverified.is_null()
    {
        let targets = match unverified {
            Value::Array(items) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| item.to_string())
                })
                .collect::<Vec<_>>()
                .join(", "),
            other => other.to_string(),
        };
        issues.push(format!(
            "last delivery unverified (adapter acked without evidence): {targets}"
        ));
    }
    if let Some(dispatch) = object
        .and_then(|object| object.get("last_dispatch"))
        .and_then(Value::as_object)
        && let Some(kind) = text(dispatch.get("kind")).and_then(|kind| dispatch_kind_label(&kind))
    {
        let scheduled = text(dispatch.get("scheduled_at")).unwrap_or_else(|| "?".to_owned());
        let lateness = dispatch
            .get("lateness_seconds")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        issues.push(format!(
            "last fire was {kind} (scheduled {scheduled}, {} late). This warning clears at the next on-time fire.",
            format_lateness(lateness)
        ));
    }
    if let Some(fire_error) = object
        .and_then(|object| object.get("last_fire_error"))
        .and_then(Value::as_object)
        && let Some(detail) = text(fire_error.get("detail"))
    {
        let at = text(fire_error.get("at")).unwrap_or_else(|| "?".to_owned());
        let id =
            text(object.and_then(|object| object.get("id"))).unwrap_or_else(|| "<id>".to_owned());
        issues.push(format!(
            "missed scheduled fire at {at}: {}. The messaging gateway was unreachable. Run `hermes gateway restart`, then `hermes cron run {id}` to run it now.",
            short_reason(&detail)
        ));
    }
    let enabled = object
        .and_then(|object| object.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let state = text(object.and_then(|object| object.get("state"))).unwrap_or_default();
    if enabled && !matches!(state.as_str(), "paused" | "completed") {
        match text(object.and_then(|object| object.get("next_run_at"))) {
            Some(next_run) => {
                let issue = overdue_issue(&next_run);
                if !issue.is_empty() {
                    issues.push(issue);
                }
            }
            None => issues.push("active job has no next_run_at".to_owned()),
        }
    }
    let no_agent = object
        .and_then(|object| object.get("no_agent"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let script = text(object.and_then(|object| object.get("script"))).unwrap_or_default();
    if no_agent && script.is_empty() {
        issues.push("no-agent job has no script".to_owned());
    }
    if !script.is_empty()
        && let Some(issue) = script_health(root, &script)
    {
        issues.push(issue);
    }
    if let Some(workdir) = text(object.and_then(|object| object.get("workdir")))
        && !Path::new(&workdir).exists()
    {
        issues.push(format!("workdir not found: {workdir}"));
    }
    if let Some(timezone) = text(object.and_then(|object| object.get("timezone")))
        && timezone.parse::<Tz>().is_err()
    {
        issues.push(format!(
            "timezone {timezone:?} is not a valid IANA zone; the job falls back to the profile timezone"
        ));
    }
    if let Some(grace) = object.and_then(|object| object.get("grace_minutes")) {
        match grace_issue(grace) {
            Some(issue) => issues.push(issue),
            None if object
                .and_then(|object| object.get("schedule"))
                .and_then(|schedule| schedule.get("kind"))
                .and_then(Value::as_str)
                != Some("cron") =>
            {
                issues.push("grace_minutes has no effect on a non-cron schedule".to_owned());
            }
            None => {}
        }
    }
    issues
}

/// Run read-only checks. Returns true when at least one issue was found.
pub fn doctor(root: &Path) -> Result<bool> {
    doctor_with_store_probe(root, hermes_runtime::cron_store_health::probe_store)
}

/// Deterministic-probe variant: `probe` checks the profile's cron directory for writability.
pub fn doctor_with_store_probe(
    root: &Path,
    probe: impl Fn(&Path) -> Option<String>,
) -> Result<bool> {
    let cron_dir = root.join("cron");
    let store_error = probe(&cron_dir);
    let jobs = read_jobs(root)?
        .into_iter()
        .filter(|job| job.get("enabled").and_then(Value::as_bool).unwrap_or(true))
        .collect::<Vec<_>>();
    let findings = jobs
        .iter()
        .filter_map(|job| {
            let issues = issues_for_job(root, job);
            (!issues.is_empty()).then_some((job, issues))
        })
        .collect::<Vec<_>>();
    if findings.is_empty() && store_error.is_none() {
        println!("✓ Cron doctor found no issues");
        if jobs.is_empty() {
            println!("  No active jobs configured.");
        } else {
            println!("  Checked {} active job(s).", jobs.len());
        }
        return Ok(false);
    }
    let issue_count = findings
        .iter()
        .map(|(_, issues)| issues.len())
        .sum::<usize>()
        + usize::from(store_error.is_some());
    println!(
        "Cron doctor found {issue_count} issue(s) across {} job(s):\n",
        findings.len()
    );
    if let Some(error) = store_error {
        let fields = hermes_runtime::cron_store_health::report_fields(
            &cron_dir.to_string_lossy(),
            &error,
            None,
            None,
        );
        println!("  Cron store {} is unwritable", cron_dir.display());
        println!("    - {error}");
        if let Some(fix) = fields["fix"].as_str() {
            println!("    Fix: {fix}");
        }
        println!();
    }
    for (job, issues) in findings {
        let id = text(job.get("id")).unwrap_or_else(|| "?".to_owned());
        let name = text(job.get("name")).unwrap_or_else(|| "(unnamed)".to_owned());
        println!("  {id} {name}");
        for issue in issues {
            println!("    - {issue}");
        }
    }
    println!("\nReview the findings above, then run `hermes cron doctor` again.");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwritable_store_probe_is_reported_even_without_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("coder");
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::write(root.join("cron/jobs.json"), "{\"jobs\":[]}\n").unwrap();
        let found = doctor_with_store_probe(&root, |cron_dir| {
            Some(format!(
                "OS error 28: No space left on device ({})",
                cron_dir.display()
            ))
        })
        .unwrap();
        assert!(found);
        let healthy = doctor_with_store_probe(&root, |_| None).unwrap();
        assert!(!healthy);
    }
}
