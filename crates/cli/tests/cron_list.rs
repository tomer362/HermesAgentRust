use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use chrono::{Duration, Utc};
use serde_json::{Value, json};
use tempfile::TempDir;

fn cli(state: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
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
fn rows_include_repeat_deliver_and_optional_fields() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        json!([{
            "id": "job-1",
            "name": "Report",
            "enabled": true,
            "state": "scheduled",
            "schedule_display": "every 30m",
            "next_run_at": stamp(1800),
            "repeat": {"times": 5, "completed": 2},
            "deliver": "telegram:42",
            "skills": ["alpha", "beta"],
            "script": "run.sh",
            "monitor_script": "monitor.sh",
            "no_agent": true,
            "timezone": "America/Toronto",
            "grace_minutes": 5,
            "workdir": "/tmp/work",
            "interpreter": "/usr/bin/python3",
            "last_run_at": stamp(-1800),
            "last_status": "ok",
        }]),
    );

    let output = cli(&state, &["cron", "list"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("job-1 [active]"), "{text}");
    assert!(text.contains("Name:      Report"), "{text}");
    assert!(text.contains("Schedule:  every 30m"), "{text}");
    assert!(text.contains("Repeat:    2/5"), "{text}");
    assert!(text.contains("Deliver:   telegram:42"), "{text}");
    assert!(text.contains("Skills:    alpha, beta"), "{text}");
    assert!(text.contains("Script:    run.sh"), "{text}");
    assert!(
        text.contains("Monitor:   monitor.sh (agent runs only on output change)"),
        "{text}"
    );
    assert!(
        text.contains("Mode:      no-agent (script stdout delivered directly)"),
        "{text}"
    );
    assert!(text.contains("Timezone:  America/Toronto"), "{text}");
    assert!(text.contains("Grace:     5 min"), "{text}");
    assert!(text.contains("Workdir:   /tmp/work"), "{text}");
    assert!(text.contains("Python:    /usr/bin/python3"), "{text}");
    assert!(text.contains("Last run:"), "{text}");
    assert!(text.contains("ok"), "{text}");
}

#[test]
fn forever_repeat_and_overdue_rows_are_rendered() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        json!([
            {
                "id": "job-1",
                "name": "Overdue",
                "enabled": true,
                "state": "scheduled",
                "schedule_display": "every 30m",
                "next_run_at": stamp(-7200),
                "repeat": {"times": null, "completed": 0},
            },
            {
                "id": "job-2",
                "name": "Paused overdue",
                "enabled": false,
                "state": "paused",
                "schedule_display": "every 30m",
                "next_run_at": stamp(-7200),
            },
        ]),
    );

    let text = stdout(&cli(&state, &["cron", "list"]));
    assert!(text.contains("Repeat:    ∞"), "{text}");
    assert!(text.contains("Overdue:"), "{text}");
    assert!(text.contains("2h ago — the job has not fired"), "{text}");
    assert!(text.contains("job-2 [paused]"), "{text}");
    let paused_section = text.split("job-2 [paused]").nth(1).unwrap();
    assert!(paused_section.contains("Next run:"), "{paused_section}");
    assert!(!paused_section.contains("Overdue:"), "{paused_section}");
}

#[test]
fn last_run_dispatch_and_execution_rows_are_rendered() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        json!([
            {
                "id": "job-1",
                "name": "Delivery failed",
                "enabled": true,
                "schedule_display": "30m",
                "next_run_at": stamp(1800),
                "last_run_at": stamp(-1800),
                "last_status": "delivery_failed",
                "last_delivery_error": "telegram send failed\nretry",
                "last_dispatch": {
                    "kind": "late",
                    "scheduled_at": stamp(-7500),
                    "dispatched_at": stamp(-7000),
                    "lateness_seconds": 7500
                },
                "latest_execution": {"status": "ok", "id": "exec-1"}
            },
            {
                "id": "job-2",
                "name": "Erroring",
                "enabled": true,
                "schedule_display": "30m",
                "next_run_at": stamp(1800),
                "last_run_at": stamp(-1800),
                "last_status": "error",
                "last_error": "model exploded",
                "failure_streak": 3,
                "last_dispatch": {
                    "kind": "on_time",
                    "scheduled_at": stamp(-1800),
                    "dispatched_at": stamp(-1800),
                    "lateness_seconds": 0
                }
            },
        ]),
    );

    let text = stdout(&cli(&state, &["cron", "list"]));
    assert!(
        text.contains("ran, but the result was not delivered (telegram send failed)"),
        "{text}"
    );
    assert!(text.contains("⚠ late: scheduled"), "{text}");
    assert!(text.contains("2h 5m late"), "{text}");
    assert!(text.contains("Execution: ok  exec-1"), "{text}");
    assert!(
        text.contains("error: model exploded  (3 failures in a row)"),
        "{text}"
    );
    assert!(text.contains("on time (scheduled"), "{text}");
}

#[test]
fn delivery_and_fire_warnings_are_printed() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        json!([{
            "id": "job-1",
            "name": "Warned",
            "enabled": true,
            "schedule_display": "30m",
            "next_run_at": stamp(1800),
            "last_delivery_queued": "telegram:42",
            "last_delivery_unverified": ["telegram:42", "discord:7"],
            "last_fire_error": {"at": stamp(0), "detail": "gateway down\nretry"},
        }]),
    );

    let text = stdout(&cli(&state, &["cron", "list"]));
    assert!(
        text.contains("Delivery still in progress (the result was handed off but not confirmed yet): telegram:42"),
        "{text}"
    );
    assert!(
        text.contains("Delivery UNVERIFIED: adapter acked telegram:42, discord:7"),
        "{text}"
    );
    assert!(text.contains("missed scheduled fire at"), "{text}");
    assert!(text.contains("hermes gateway restart"), "{text}");
}

#[test]
fn json_output_includes_the_extended_fields() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        json!([{
            "id": "job-1",
            "name": "Report",
            "enabled": true,
            "state": "scheduled",
            "schedule_display": "every 30m",
            "next_run_at": stamp(1800),
            "repeat": {"times": 5, "completed": 2},
            "deliver": "local",
            "skills": ["alpha"],
            "last_status": "ok",
        }]),
    );

    let output = cli(&state, &["cron", "list", "--json"]);
    assert!(output.status.success());
    let jobs: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    let job = &jobs[0];
    assert_eq!(job["id"], "job-1");
    assert_eq!(job["repeat_times"], 5);
    assert_eq!(job["repeat_completed"], 2);
    assert_eq!(job["deliver"], "local");
    assert_eq!(job["skills"], json!(["alpha"]));
    assert_eq!(job["last_status"], "ok");
}

#[test]
fn all_flag_includes_disabled_jobs() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        json!([{
            "id": "job-1",
            "name": "Off",
            "enabled": false,
            "state": "scheduled",
            "schedule_display": "30m",
        }]),
    );

    let default = stdout(&cli(&state, &["cron", "list"]));
    assert!(!default.contains("job-1"), "{default}");
    let all = stdout(&cli(&state, &["cron", "list", "--all"]));
    assert!(all.contains("job-1 [disabled]"), "{all}");
}

#[cfg(unix)]
#[test]
fn warns_when_no_gateway_runs_and_reports_the_pause() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        json!([{"id": "job-1", "name": "Report", "enabled": true, "next_run_at": stamp(1800)}]),
    );

    let idle = stdout(&cli(&state, &["cron", "list"]));
    assert!(
        idle.contains("No gateway appears to be running for profile 'coder'"),
        "{idle}"
    );

    std::fs::write(profile.join("ESTOP"), "{\"reason\":\"maintenance\"}").unwrap();
    let paused = stdout(&cli(&state, &["cron", "list"]));
    assert!(
        paused.contains("Hermes is paused (maintenance)"),
        "{paused}"
    );
    std::fs::remove_file(profile.join("ESTOP")).unwrap();

    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let pid = child.id();
    hermes_config::gateway_pid::write(&profile, pid).unwrap();
    let running = stdout(&cli(&state, &["cron", "list"]));
    assert!(
        !running.contains("No gateway appears to be running"),
        "{running}"
    );
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn json_projection_normalizes_missing_next_run_and_effective_state() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        json!([
            {"id": "missing", "name": "Missing", "enabled": true, "state": "paused"},
            {"id": "null", "name": "Null", "enabled": true, "next_run_at": null},
        ]),
    );
    let output = cli(&state, &["cron", "list", "--json"]);
    assert!(output.status.success());
    let jobs: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(jobs[0]["state"], "scheduled");
    assert_eq!(jobs[0]["next_run_at"], "?");
    assert_eq!(jobs[1]["next_run_at"], "?");
}
