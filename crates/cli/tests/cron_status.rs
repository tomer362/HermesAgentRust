use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use chrono::{Duration, Utc};
use serde_json::{Value, json};
use tempfile::TempDir;

fn cli(state: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(["cron", "status"])
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn seed(state: &Path, jobs: Value) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(profile.join("cron")).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    std::fs::write(
        profile.join("cron/jobs.json"),
        serde_json::to_vec_pretty(&json!({"jobs": jobs})).unwrap(),
    )
    .unwrap();
    profile
}

fn stamp(after_seconds: i64) -> String {
    (Utc::now() + Duration::seconds(after_seconds)).to_rfc3339()
}

#[test]
fn empty_stores_report_no_active_jobs() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, json!([]));

    let output = cli(&state);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("0 due run(s) not fired"), "{text}");
    assert!(text.contains("No active jobs"), "{text}");
    assert!(text.contains("Gateway not running"), "{text}");
}

#[test]
fn healthy_jobs_report_the_earliest_next_run() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let soon = stamp(600);
    let later = stamp(3600);
    seed(
        &state,
        json!([
            {"id": "later", "name": "Later", "enabled": true, "next_run_at": later},
            {"id": "soon", "name": "Soon", "enabled": true, "next_run_at": soon},
            {"id": "off", "name": "Disabled", "enabled": false, "next_run_at": stamp(-7200)},
        ]),
    );

    let output = cli(&state);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("0 due run(s) not fired"), "{text}");
    assert!(text.contains("2 active job(s)"), "{text}");
    assert!(text.contains(&format!("Next run: {soon}")), "{text}");
    assert!(!text.contains("Disabled"), "{text}");
}

#[test]
fn overdue_jobs_are_called_out_with_lateness() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let overdue = stamp(-7200);
    seed(
        &state,
        json!([{"id": "job-1", "name": "Overdue", "enabled": true, "next_run_at": overdue}]),
    );

    let output = cli(&state);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("1 due run(s) not fired"), "{text}");
    assert!(text.contains("1 active job(s)"), "{text}");
    assert!(text.contains("is OVERDUE"), "{text}");
    assert!(text.contains("passed 2h ago"), "{text}");
    assert!(text.contains("is the scheduler running?"), "{text}");
}

#[test]
fn late_and_catch_up_dispatches_are_listed() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        json!([
            {
                "id": "job-1",
                "name": "Late",
                "enabled": true,
                "next_run_at": stamp(1800),
                "last_dispatch": {
                    "kind": "late",
                    "scheduled_at": stamp(-7500),
                    "dispatched_at": stamp(-7000),
                    "lateness_seconds": 7500
                }
            },
            {
                "id": "job-2",
                "name": "Catch up",
                "enabled": true,
                "next_run_at": stamp(3600),
                "last_dispatch": {
                    "kind": "catch_up",
                    "scheduled_at": stamp(-9000),
                    "dispatched_at": stamp(-8000),
                    "lateness_seconds": 9000
                }
            },
        ]),
    );

    let output = cli(&state);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("2 job(s) last fired late"), "{text}");
    assert!(text.contains("job-1  Late: late"), "{text}");
    assert!(text.contains("2h 5m late"), "{text}");
    assert!(
        text.contains("job-2  Catch up: catch-up after missed fire"),
        "{text}"
    );
    assert!(text.contains("2h 30m late"), "{text}");
}

#[test]
fn invalid_next_run_stamps_do_not_hide_the_active_count() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        json!([{"id": "job-1", "name": "Broken", "enabled": true, "next_run_at": "not a timestamp"}]),
    );

    let output = cli(&state);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("0 due run(s) not fired"), "{text}");
    assert!(text.contains("1 active job(s)"), "{text}");
    assert!(!text.contains("Next run:"), "{text}");
}

#[cfg(unix)]
#[test]
fn reports_paused_state_and_gateway_liveness() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, json!([]));

    std::fs::write(profile.join("ESTOP"), "{\"reason\":\"maintenance\"}").unwrap();
    let paused = stdout(&cli(&state));
    assert!(
        paused.contains("Hermes is paused (maintenance)"),
        "{paused}"
    );
    std::fs::remove_file(profile.join("ESTOP")).unwrap();

    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let pid = child.id();
    hermes_config::gateway_pid::write(&profile, pid).unwrap();
    let running = stdout(&cli(&state));
    assert!(
        running.contains(&format!("Gateway running (pid {pid}).")),
        "{running}"
    );
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn stale_code_yield_marker_is_reported_as_a_stale_gateway_warning() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, json!([]));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let cron = profile.join("cron");
    std::fs::create_dir_all(&cron).unwrap();
    std::fs::write(
        cron.join("ticker_heartbeat"),
        format!("{now} {}\n", std::process::id()),
    )
    .unwrap();
    std::fs::write(
        cron.join("ticker_last_error"),
        format!(
            "{now}\nCronTickYielded: Cron tick yielded to a fresh gateway process (stale code: booted on oldboot123, disk is at newdisk456)\n"
        ),
    )
    .unwrap();
    let text = stdout(&cli(&state));
    assert!(
        text.contains(
            "Gateway is running STALE code — its cron ticker yields every tick and fires NOTHING."
        ),
        "{text}"
    );
    assert!(
        text.contains("Booted on oldboot123, checkout is now at newdisk456"),
        "{text}"
    );
}
