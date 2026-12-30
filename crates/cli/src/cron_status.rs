//! `hermes cron status` — local scheduler view over the profile's active jobs.
//!
//! Ports the store/overdue slice of upstream `hermes_cli/cron.py::cron_status`: due-run count,
//! the active-job summary with the earliest next run (or an overdue warning), and late/catch-up
//! dispatches. Gateway pid liveness, the emergency-stop sentinel, store write-probe warnings and
//! ticker heartbeat/success/error markers are reported; external providers remain gaps.

use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::cron_doctor::{format_lateness, overdue_seconds};
use crate::cron_list::read_jobs;

const OVERDUE_GRACE_SECONDS: i64 = 15 * 60;

fn text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn active_jobs(root: &Path) -> Result<Vec<Value>> {
    Ok(read_jobs(root)?
        .into_iter()
        .filter(|job| job.get("enabled").and_then(Value::as_bool).unwrap_or(true))
        .collect())
}

/// Print the local cron status. Returns an error only when the store cannot be read.
pub fn status(root: &Path) -> Result<()> {
    println!();
    if let Some(report) = hermes_runtime::cron_store_health::probe_report(&root.join("cron")) {
        let error = report["error"]
            .as_str()
            .unwrap_or("store write probe failed");
        println!("  ⚠ Cron store is unwritable: {error}");
        if let Some(fix) = report["fix"].as_str() {
            println!("    Fix: {fix}");
        }
        println!();
    }
    let jobs = match active_jobs(root) {
        Ok(jobs) => jobs,
        Err(error) => {
            println!("  Jobs could not be read: {error:#}");
            println!();
            return Ok(());
        }
    };
    let overdue = jobs
        .iter()
        .filter(|job| {
            text(job.get("next_run_at"))
                .and_then(|next| overdue_seconds(&next))
                .is_some_and(|seconds| seconds > 0)
        })
        .count();
    println!("  {overdue} due run(s) not fired");
    println!();
    if let Some(reply) = hermes_config::estop::paused_reply(root) {
        println!("  {reply}");
    } else if let Some(pid) = hermes_config::gateway_pid::read(root)
        && hermes_config::gateway_pid::alive(&pid)
    {
        println!("  Gateway running (pid {}).", pid.pid);
    } else {
        println!("  Gateway not running; run `hermes gateway start` to fire jobs.");
    }
    let now = chrono::Utc::now().timestamp() as f64
        + f64::from(chrono::Utc::now().timestamp_subsec_millis()) / 1000.0;
    let mut last_error: Option<String> = None;
    if let Some(age) = hermes_gateway::cron_ticker::ticker_heartbeat_age(root, now) {
        let writer = if hermes_gateway::cron_ticker::ticker_heartbeat_writer_alive(root) {
            "writer alive"
        } else {
            "writer not alive"
        };
        match hermes_gateway::cron_ticker::ticker_success_age(root, now) {
            Some(success_age) => println!(
                "  Cron ticker heartbeat {:.0}s ago ({writer}); last success {:.0}s ago.",
                age, success_age
            ),
            None => println!(
                "  Cron ticker heartbeat {:.0}s ago ({writer}); no successful tick recorded.",
                age
            ),
        }
        last_error = hermes_gateway::cron_ticker::ticker_last_error(root);
    } else if hermes_gateway::cron_ticker::ticker_success_age(root, now).is_none() {
        last_error = hermes_gateway::cron_ticker::ticker_last_error(root);
    }
    if let Some(error) = last_error {
        if let Some((boot, disk)) = hermes_gateway::cron_ticker::stale_code_yield_labels(&error) {
            println!(
                "  ⚠ Gateway is running STALE code — its cron ticker yields every tick and fires NOTHING."
            );
            println!(
                "  Booted on {boot}, checkout is now at {disk} (the code was updated under the running gateway)."
            );
            println!("  Restart it onto the new code: `hermes gateway restart`.");
        } else {
            println!("  Last cron tick error: {error}");
        }
    }
    println!();
    print_summary(&jobs);
    println!();
    Ok(())
}

fn print_summary(jobs: &[Value]) {
    if jobs.is_empty() {
        println!("  No active jobs");
        return;
    }
    let mut next_runs = jobs
        .iter()
        .filter_map(|job| {
            let stamp = text(job.get("next_run_at"))?;
            let instant = DateTime::parse_from_rfc3339(&stamp)
                .ok()?
                .with_timezone(&Utc);
            Some((instant, stamp))
        })
        .collect::<Vec<_>>();
    println!("  {} active job(s)", jobs.len());
    if !next_runs.is_empty() {
        next_runs.sort_by_key(|(instant, _)| *instant);
        let (_, earliest) = &next_runs[0];
        match overdue_seconds(earliest) {
            Some(seconds) if seconds > OVERDUE_GRACE_SECONDS => println!(
                "  ⚠ Next run {earliest} is OVERDUE — passed {} ago but the job has not fired (is the scheduler running?)",
                format_lateness(seconds as f64)
            ),
            _ => println!("  Next run: {earliest}"),
        }
    }
    let late = jobs
        .iter()
        .filter(|job| {
            job.get("last_dispatch")
                .and_then(Value::as_object)
                .and_then(|dispatch| dispatch.get("kind"))
                .and_then(Value::as_str)
                .is_some_and(|kind| matches!(kind, "late" | "catch_up"))
        })
        .collect::<Vec<_>>();
    if !late.is_empty() {
        println!();
        println!("  ⚠ {} job(s) last fired late:", late.len());
        for job in late {
            let dispatch = job["last_dispatch"].as_object().unwrap();
            let kind = match dispatch.get("kind").and_then(Value::as_str) {
                Some("catch_up") => "catch-up after missed fire",
                _ => "late",
            };
            let id = text(job.get("id")).unwrap_or_else(|| "?".to_owned());
            let name = text(job.get("name")).unwrap_or_else(|| "(unnamed)".to_owned());
            let scheduled = text(dispatch.get("scheduled_at")).unwrap_or_else(|| "?".to_owned());
            let dispatched = text(dispatch.get("dispatched_at")).unwrap_or_else(|| "?".to_owned());
            let lateness = dispatch
                .get("lateness_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            println!(
                "    {id}  {name}: {kind}, scheduled {scheduled}, ran {dispatched} ({} late)",
                format_lateness(lateness)
            );
        }
    }
}
