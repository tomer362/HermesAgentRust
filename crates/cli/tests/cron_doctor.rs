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
        .args(["cron", "doctor"])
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

fn healthy_job(id: &str) -> Value {
    json!({
        "id": id,
        "name": "Healthy",
        "enabled": true,
        "state": "scheduled",
        "schedule": {"kind": "interval", "minutes": 30},
        "next_run_at": stamp(1800),
        "last_status": "ok",
    })
}

#[test]
fn healthy_and_empty_stores_report_no_issues() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, json!([healthy_job("job-1")]));

    let output = cli(&state);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("✓ Cron doctor found no issues"), "{text}");
    assert!(text.contains("Checked 1 active job(s)."), "{text}");

    std::fs::write(
        state.join("profiles/coder/cron/jobs.json"),
        r#"{"jobs":[]}"#,
    )
    .unwrap();
    let empty = cli(&state);
    assert!(empty.status.success());
    assert!(stdout(&empty).contains("No active jobs configured."));
}

#[test]
fn failures_delivery_and_overdue_runs_are_reported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let mut job = healthy_job("job-1");
    job["last_status"] = json!("error");
    job["last_error"] = json!("model exploded");
    job["last_delivery_error"] = json!("telegram send failed\nretry later");
    job["last_delivery_unverified"] = json!(["telegram:42"]);
    job["next_run_at"] = json!(stamp(-7200));
    job["last_dispatch"] =
        json!({"kind": "late", "scheduled_at": stamp(0), "lateness_seconds": 7500});
    seed(&state, json!([job]));

    let output = cli(&state);
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("Cron doctor found 5 issue(s)"), "{text}");
    assert!(text.contains("last run failed: model exploded"), "{text}");
    assert!(
        text.contains("result was not delivered (telegram send failed)"),
        "{text}"
    );
    assert!(
        text.contains("adapter acked without evidence): telegram:42"),
        "{text}"
    );
    assert!(text.contains("last fire was late"), "{text}");
    assert!(text.contains("2h 5m late"), "{text}");
    assert!(text.contains("next_run_at is 2.0h overdue"), "{text}");
    assert!(text.contains("hermes cron edit job-1 --deliver"), "{text}");
}

#[test]
fn missing_next_run_missed_fire_and_scripts_are_reported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        json!([
            {
                "id": "job-1",
                "name": "No next run",
                "enabled": true,
                "state": "scheduled",
                "schedule": {"kind": "interval", "minutes": 30},
            },
            {
                "id": "job-2",
                "name": "No agent",
                "enabled": true,
                "state": "scheduled",
                "schedule": {"kind": "interval", "minutes": 30},
                "next_run_at": stamp(1800),
                "no_agent": true,
            },
            {
                "id": "job-3",
                "name": "Script",
                "enabled": true,
                "state": "scheduled",
                "schedule": {"kind": "interval", "minutes": 30},
                "next_run_at": stamp(1800),
                "script": "missing.sh",
            },
            {
                "id": "job-4",
                "name": "Escape",
                "enabled": true,
                "state": "scheduled",
                "schedule": {"kind": "interval", "minutes": 30},
                "next_run_at": stamp(1800),
                "script": "../outside.sh",
            },
            {
                "id": "job-5",
                "name": "Fire",
                "enabled": true,
                "state": "scheduled",
                "schedule": {"kind": "interval", "minutes": 30},
                "next_run_at": stamp(1800),
                "last_fire_error": {"at": stamp(0), "detail": "gateway down\nretry"},
            },
        ]),
    );
    std::fs::create_dir_all(profile.join("scripts")).unwrap();
    std::fs::write(profile.join("outside.sh"), "#!/bin/sh\n").unwrap();

    let output = cli(&state);
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("active job has no next_run_at"), "{text}");
    assert!(text.contains("no-agent job has no script"), "{text}");
    assert!(text.contains("script not found:"), "{text}");
    assert!(text.contains("script resolves outside"), "{text}");
    assert!(text.contains("missed scheduled fire at"), "{text}");
    assert!(text.contains("hermes gateway restart"), "{text}");
}

#[test]
fn healthy_scripts_and_disabled_jobs_are_skipped() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        json!([
            {
                "id": "job-1",
                "name": "Script",
                "enabled": true,
                "state": "scheduled",
                "schedule": {"kind": "interval", "minutes": 30},
                "next_run_at": stamp(1800),
                "script": "ok.sh",
            },
            {
                "id": "job-2",
                "name": "Disabled",
                "enabled": false,
                "state": "paused",
                "schedule": {"kind": "interval", "minutes": 30},
                "no_agent": true,
            },
        ]),
    );
    std::fs::create_dir_all(profile.join("scripts")).unwrap();
    std::fs::write(profile.join("scripts/ok.sh"), "#!/bin/sh\necho ok\n").unwrap();

    let output = cli(&state);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("✓ Cron doctor found no issues"), "{text}");
    assert!(text.contains("Checked 1 active job(s)."), "{text}");
    assert!(!text.contains("Disabled"), "{text}");
}

#[test]
fn timezone_workdir_and_grace_values_are_checked() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        json!([
            {
                "id": "job-1",
                "name": "Zone",
                "enabled": true,
                "state": "scheduled",
                "schedule": {"kind": "cron", "expr": "0 9 * * *"},
                "next_run_at": stamp(1800),
                "timezone": "Mars/Olympus",
            },
            {
                "id": "job-2",
                "name": "Workdir",
                "enabled": true,
                "state": "scheduled",
                "schedule": {"kind": "interval", "minutes": 30},
                "next_run_at": stamp(1800),
                "workdir": "/definitely/missing/path",
            },
            {
                "id": "job-3",
                "name": "Grace",
                "enabled": true,
                "state": "scheduled",
                "schedule": {"kind": "interval", "minutes": 30},
                "next_run_at": stamp(1800),
                "grace_minutes": 5000,
            },
            {
                "id": "job-4",
                "name": "Grace off cron",
                "enabled": true,
                "state": "scheduled",
                "schedule": {"kind": "interval", "minutes": 30},
                "next_run_at": stamp(1800),
                "grace_minutes": 5,
            },
        ]),
    );

    let output = cli(&state);
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(text.contains("not a valid IANA zone"), "{text}");
    assert!(text.contains("workdir not found"), "{text}");
    assert!(text.contains("must be between 0 and 1440"), "{text}");
    assert!(text.contains("no effect on a non-cron schedule"), "{text}");
}

#[test]
fn invalid_next_run_timestamps_are_reported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let mut job = healthy_job("job-1");
    job["next_run_at"] = json!("not a timestamp");
    seed(&state, json!([job]));

    let output = cli(&state);
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).contains("next_run_at is not a valid timestamp"));
}
