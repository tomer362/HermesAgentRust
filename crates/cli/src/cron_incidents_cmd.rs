//! `hermes cron incidents` and the scheduler-side incident hooks.
//!
//! Ports `hermes_cli/cron.py::cron_incidents` (lines 364-401) over `hermes_sqlite`'s port of
//! `cron/incidents.py`, plus the scheduler helpers `_upsert_incident_for_failure`,
//! `_resolve_incidents_for_recovered_job` and `_mark_incident_alerted`
//! (`cron/scheduler.py:359-404`). Incidents live in `<profile>/cron/executions.db`.
use std::path::Path;

use anyhow::{Context, Result};
use clap::ValueEnum;

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum IncidentAction {
    List,
    Ack,
}

fn cron_dir(root: &Path) -> std::path::PathBuf {
    root.join("cron")
}

/// Force-redact text that will be persisted (upstream `_redact_error`, `incidents.py:128`).
fn redact(text: &str) -> String {
    let redacted: Vec<String> = text
        .split('\n')
        .map(|line| {
            let line = hermes_tools::redact::file_line(line).into_owned();
            mask_url_password(&line)
        })
        .collect();
    redacted.join("\n")
}

fn mask_url_password(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(tail.len());
        let authority = &tail[..end];
        match authority.rfind('@') {
            Some(pos) if authority[..pos].contains(':') => {
                let user = authority[..pos].split(':').next().unwrap_or("");
                out.push_str(&format!("{user}:***{}", &authority[pos..]));
            }
            _ => out.push_str(authority),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// Upstream `_repeat_alert_withheld` cooldown, `cron.failure_repeat_alert_hours` default 6.
pub(crate) const DEFAULT_FAILURE_REPEAT_ALERT_HOURS: f64 = 6.0;

fn stamp(now: chrono::DateTime<chrono::Utc>) -> String {
    now.to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}

fn repeat_alert_withheld(
    incident: &hermes_sqlite::Incident,
    now: chrono::DateTime<chrono::Utc>,
    repeat_alert_hours: f64,
) -> bool {
    if repeat_alert_hours <= 0.0 {
        return false;
    }
    let Some(alerted) = incident.alerted_at.as_deref() else {
        // A pre-migration row (state alerted, no alerted_at) delivers rather than swallowing
        // the alert; the next alert re-stamps the window.
        return false;
    };
    let Ok(alerted) = chrono::DateTime::parse_from_rfc3339(alerted) else {
        return false;
    };
    let elapsed = (now - alerted.with_timezone(&chrono::Utc)).num_seconds() as f64;
    elapsed < repeat_alert_hours * 3600.0
}

/// Upstream `_upsert_incident_for_failure`: record the failure; returns `(withheld, incident_id)`.
/// Store errors never fail the run (upstream logs at debug and delivers as if none existed).
pub fn record_failure(root: &Path, job_id: &str, error: &str) -> (bool, Option<String>) {
    record_failure_at(
        root,
        job_id,
        error,
        chrono::Utc::now(),
        DEFAULT_FAILURE_REPEAT_ALERT_HOURS,
    )
}

/// Deterministic-clock variant honoring `cron.failure_repeat_alert_hours` (`<= 0` re-alerts on
/// every failing run, a missing/unparseable `alerted_at` delivers, and `closed` always wins).
pub fn record_failure_at(
    root: &Path,
    job_id: &str,
    error: &str,
    now: chrono::DateTime<chrono::Utc>,
    repeat_alert_hours: f64,
) -> (bool, Option<String>) {
    let dir = cron_dir(root);
    let stored = redact(error);
    let Ok((id, _new)) =
        hermes_sqlite::upsert_incident_at(&dir, job_id, error, &stored, None, None, &stamp(now))
    else {
        return (false, None);
    };
    let incident = hermes_sqlite::get_incident(&dir, &id).ok().flatten();
    let withheld = incident.is_some_and(|incident| {
        incident.state == "closed"
            || (incident.state == "alerted"
                && repeat_alert_withheld(&incident, now, repeat_alert_hours))
    });
    (withheld, Some(id))
}

/// Upstream `_resolve_incidents_for_recovered_job` (never touches an operator `closed` ack).
pub fn record_recovery(root: &Path, job_id: &str) {
    record_recovery_at(root, job_id, chrono::Utc::now());
}

/// Deterministic-clock recovery hook (`close_incidents_for_recovered_job` at `now`).
pub fn record_recovery_at(root: &Path, job_id: &str, now: chrono::DateTime<chrono::Utc>) {
    let _ =
        hermes_sqlite::close_incidents_for_recovered_job_at(&cron_dir(root), job_id, &stamp(now));
}

/// Upstream `_mark_incident_alerted`: a failure notice actually left the process. No-op for a
/// missing/closed incident (never resurrects an operator ack); best-effort like upstream.
#[allow(dead_code)]
pub fn mark_incident_alerted(root: &Path, incident_id: Option<&str>) {
    mark_incident_alerted_at(root, incident_id, chrono::Utc::now());
}

/// Deterministic-clock [`mark_incident_alerted`].
pub fn mark_incident_alerted_at(
    root: &Path,
    incident_id: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) {
    let Some(incident_id) = incident_id.filter(|id| !id.is_empty()) else {
        return;
    };
    let _ =
        hermes_sqlite::set_incident_state_at(&cron_dir(root), incident_id, "alerted", &stamp(now));
}

/// Retry-delivery variant of [`mark_incident_alerted_at`]: a ledger retry that finally sent an
/// earlier failure notice books open incidents `alerted` but leaves `resolved`/`closed` rows
/// untouched. Returns whether an incident row was updated.
pub fn mark_incident_alerted_from_retry_at(
    root: &Path,
    incident_id: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let Some(incident_id) = incident_id.filter(|id| !id.is_empty()) else {
        return false;
    };
    hermes_sqlite::alert_open_incident_at(&cron_dir(root), incident_id, &stamp(now))
        .unwrap_or(false)
}

fn banner(title: &str) {
    let rule = "─".repeat(73);
    println!();
    println!("┌{rule}┐");
    println!("│{}{title:<48}│", " ".repeat(25));
    println!("└{rule}┘");
    println!();
}

/// Returns false for a usage error (exit code 1).
pub fn run(
    root: &Path,
    action: IncidentAction,
    incident_id: Option<&str>,
    state: Option<&str>,
) -> Result<bool> {
    let dir = cron_dir(root);
    if matches!(action, IncidentAction::Ack) {
        let Some(id) = incident_id else {
            println!("✗ Incident ID required: hermes cron incidents ack <incident_id>");
            return Ok(false);
        };
        if hermes_sqlite::ack_incident(&dir, id)
            .map_err(anyhow::Error::from_boxed)
            .context("acknowledge cron incident")?
        {
            println!("✓ Incident {id} acknowledged (closed).");
        } else {
            println!("Incident {id} not found or already closed.");
        }
        return Ok(true);
    }
    let incidents = hermes_sqlite::list_incidents(&dir, state)
        .map_err(anyhow::Error::from_boxed)
        .context("list cron incidents")?;
    if incidents.is_empty() {
        println!("No cron failure incidents recorded.");
        if let Some(state) = state {
            println!("  (filtered by state '{state}')");
        }
        return Ok(true);
    }
    banner("Cron Failure Incidents");
    for incident in &incidents {
        let error = incident
            .error
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let error = if error.chars().count() > 160 {
            format!(
                "{}...",
                error.chars().take(157).collect::<String>().trim_end()
            )
        } else {
            error
        };
        println!("  {}  {}", incident.id, incident.state);
        let mut rows = vec![
            ("Job", incident.job_id.clone()),
            ("Type", incident.failure_type.clone()),
            ("First seen", incident.first_seen_at.clone()),
            ("Last seen", incident.last_seen_at.clone()),
            ("Error", error),
        ];
        if let Some(output) = incident.output_file.as_deref().filter(|o| !o.is_empty()) {
            rows.push(("Output", output.to_owned()));
        }
        for (label, value) in rows {
            println!("    {:<12}{value}", format!("{label}:"));
        }
        println!();
    }
    println!(
        "  {} incident(s)  |  ack one with: hermes cron incidents ack <id>",
        incidents.len()
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};

    #[test]
    fn masks_url_passwords() {
        assert_eq!(
            mask_url_password("fetch https://bob:hunter2@host/x failed"),
            "fetch https://bob:***@host/x failed"
        );
    }

    #[test]
    fn failure_alert_cooldown_respects_config_opt_out_legacy_rows_and_ack() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let t0 = chrono::DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let (withheld, incident) = record_failure_at(root, "job1", "boom", t0, 6.0);
        assert!(!withheld);
        let incident = incident.unwrap();
        mark_incident_alerted_at(root, Some(&incident), t0);
        let stored = hermes_sqlite::get_incident(&root.join("cron"), &incident)
            .unwrap()
            .unwrap();
        assert_eq!(stored.state, "alerted");
        assert!(
            stored
                .alerted_at
                .as_deref()
                .unwrap()
                .starts_with("2030-01-01T10:00:00")
        );

        // Inside the cooldown: withheld. At/past six hours: a reminder is due.
        assert!(record_failure_at(root, "job1", "boom", t0 + Duration::hours(5), 6.0).0);
        assert!(!record_failure_at(root, "job1", "boom", t0 + Duration::hours(6), 6.0).0);
        let at_boundary = t0 + Duration::hours(6);
        mark_incident_alerted_at(root, Some(&incident), at_boundary);
        assert!(record_failure_at(root, "job1", "boom", t0 + Duration::hours(7), 6.0).0);

        // `0` restores per-run alerts.
        assert!(!record_failure_at(root, "job1", "boom", t0 + Duration::hours(7), 0.0).0);

        // A pre-migration `alerted` row with no `alerted_at` delivers.
        let connection = rusqlite::Connection::open(root.join("cron/executions.db")).unwrap();
        connection
            .execute(
                "UPDATE cron_incidents SET alerted_at=NULL WHERE id=?1",
                [&incident],
            )
            .unwrap();
        assert!(!record_failure_at(root, "job1", "boom", t0 + Duration::hours(8), 6.0).0);

        // A success resolves an alerted incident; the same error re-opens as detected.
        record_recovery_at(root, "job1", t0 + Duration::hours(9));
        let resolved = hermes_sqlite::get_incident(&root.join("cron"), &incident)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.state, "resolved");
        let (withheld, reopened) =
            record_failure_at(root, "job1", "boom", t0 + Duration::hours(10), 6.0);
        assert!(!withheld);
        assert_eq!(reopened.as_deref(), Some(incident.as_str()));
        let reopened = hermes_sqlite::get_incident(&root.join("cron"), &incident)
            .unwrap()
            .unwrap();
        assert_eq!(reopened.state, "detected");
        assert!(reopened.alerted_at.is_none());

        // Operator ack always wins and marking alerted never resurrects it.
        assert!(hermes_sqlite::ack_incident(&root.join("cron"), &incident).unwrap());
        assert!(record_failure_at(root, "job1", "boom", t0 + Duration::hours(11), 0.0).0);
        mark_incident_alerted_at(root, Some(&incident), t0 + Duration::hours(12));
        assert_eq!(
            hermes_sqlite::get_incident(&root.join("cron"), &incident)
                .unwrap()
                .unwrap()
                .state,
            "closed"
        );
        mark_incident_alerted_at(root, None, t0);
        mark_incident_alerted_at(root, Some("nonexistent"), t0);
    }
}
