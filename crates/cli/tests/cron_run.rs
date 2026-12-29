use serde_json::json;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn cli(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(root)
        .args(args)
        .output()
        .unwrap()
}
fn prepare(root: &Path, job: serde_json::Value) {
    fs::create_dir_all(root.join("cron")).unwrap();
    fs::write(
        root.join("cron/jobs.json"),
        json!({"jobs": [job]}).to_string(),
    )
    .unwrap();
    fs::write(
        root.join("fixture.json"),
        r#"[{"reply":{"type":"text","chunks":["done"]}}]"#,
    )
    .unwrap();
}
fn one_shot() -> serde_json::Value {
    json!({"id":"job", "name":"Hello Job", "prompt":"hello", "enabled":true, "state":"scheduled", "repeat":{"times":1,"completed":0}, "schedule":{"kind":"once", "run_at":"2030-01-01T10:00:00Z"}, "next_run_at":"2030-01-01T12:00:00+02:00"})
}
fn due_one_shot() -> serde_json::Value {
    let mut job = one_shot();
    job["schedule"] = json!({"kind":"once", "run_at":"2020-01-01T10:00:00Z"});
    job["next_run_at"] = json!("2020-01-01T10:00:00+00:00");
    job
}
fn run_args<'a>(root: &'a Path, id: &'a str, fixture: &'a str) -> Vec<&'a str> {
    let _ = root;
    vec![
        "cron",
        "run",
        id,
        "--fixture",
        fixture,
        "--confirm-python-scheduler-stopped",
    ]
}
fn stored(root: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(root.join("cron/jobs.json")).unwrap()).unwrap()
}
#[test]
fn run_before_the_slot_is_an_extra_fire_that_keeps_the_slot_and_budget() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    prepare(root, one_shot());
    let fixture = root.join("fixture.json");
    let fixture = fixture.to_str().unwrap();
    let first = cli(root, &run_args(root, "job", fixture));
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let text = String::from_utf8_lossy(&first.stdout).into_owned();
    assert!(text.contains("Triggered job: Hello Job (job)"), "{text}");
    assert!(text.contains("Ran now: succeeded."), "{text}");
    assert!(text.ends_with("done\n"), "{text}");
    let job = &stored(root)["jobs"][0];
    assert!(job["last_run_at"].is_string());
    assert_eq!(job["last_status"], "ok");
    // Upstream extra_fire: the pending one-shot slot and repeat budget are untouched.
    assert_eq!(job["state"], "scheduled");
    assert_eq!(job["next_run_at"], "2030-01-01T12:00:00+02:00");
    assert_eq!(job["repeat"]["completed"], 0);
    // A manual run is repeatable (each gets its own occurrence).
    fs::write(
        root.join("fixture.json"),
        r#"[{"reply":{"type":"text","chunks":["again"]}}]"#,
    )
    .unwrap();
    assert!(cli(root, &run_args(root, "job", fixture)).status.success());
    let outcome = cli(root, &["cron", "outcome", "job"]);
    assert!(String::from_utf8_lossy(&outcome.stdout).contains("outcome: succeeded"));
}

#[test]
fn run_of_a_due_one_shot_is_the_occurrence_and_completes_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    prepare(root, due_one_shot());
    let fixture = root.join("fixture.json");
    let fixture = fixture.to_str().unwrap();
    // Looked up by case-insensitive name.
    let result = cli(root, &run_args(root, "hello job", fixture));
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let job = &stored(root)["jobs"][0];
    assert_eq!(job["state"], "completed");
    assert!(job["next_run_at"].is_null());
    assert_eq!(job["enabled"], false);
    assert_eq!(job["repeat"]["completed"], 1);
    // A completed job is not runnable (enabled=false): refused with upstream's message.
    let again = cli(root, &run_args(root, "job", fixture));
    assert!(again.status.success());
    assert!(
        String::from_utf8_lossy(&again.stdout)
            .contains("Job is paused/disabled; resume it before running.")
    );
}

#[test]
fn run_of_a_job_without_next_run_at_runs_and_advances_the_record() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut job = one_shot();
    job["schedule"] = json!({"kind":"interval", "minutes":10});
    job["repeat"] = json!({"times":null,"completed":0});
    job["next_run_at"] = serde_json::Value::Null;
    prepare(root, job);
    let fixture = root.join("fixture.json");
    let result = cli(root, &run_args(root, "job", fixture.to_str().unwrap()));
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let job = &stored(root)["jobs"][0];
    assert!(job["next_run_at"].is_string(), "{job}");
    assert_eq!(job["repeat"]["completed"], 1);
    assert_eq!(job["state"], "scheduled");
}

#[test]
fn paused_jobs_are_refused_with_upstreams_message_and_no_session() {
    // cron/constants.py NOT_RUNNABLE_ERROR: every manual-run surface refuses a paused job.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut job = one_shot();
    job["enabled"] = json!(false);
    job["state"] = json!("paused");
    job["paused_at"] = json!("2026-01-01T00:00:00Z");
    prepare(root, job);
    let fixture = root.join("fixture.json");
    let result = cli(root, &run_args(root, "job", fixture.to_str().unwrap()));
    assert!(result.status.success());
    let text = String::from_utf8_lossy(&result.stdout).into_owned();
    assert!(
        text.contains("Job is paused/disabled; resume it before running."),
        "{text}"
    );
    assert!(!root.join("sessions.sqlite3").exists());
    assert_eq!(stored(root)["jobs"][0]["state"], "paused");
}

#[test]
fn unsupported_jobs_fail_before_claim_with_a_clear_message() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (field, value, message) in [
        ("script", json!("danger.sh"), "runs a script"),
        ("skills", json!(["shell"]), "attaches skills"),
        ("no_agent", json!(true), "no-agent script job"),
        ("model", json!("pinned"), "pins a model"),
        ("deliver", json!("origin"), "unsupported job field: deliver"),
        ("mystery", json!(1), "unsupported job field: mystery"),
    ] {
        let mut job = one_shot();
        job[field] = value;
        prepare(root, job);
        let fixture = root.join("fixture.json");
        let output = cli(root, &run_args(root, "job", fixture.to_str().unwrap()));
        assert!(!output.status.success(), "accepted {field}");
        let err = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(err.contains(message), "{field}: {err}");
        assert!(
            !root.join("sessions.sqlite3").exists(),
            "claimed before rejecting {field}"
        );
    }
    // The defaults `cron create` writes are accepted.
    let mut job = one_shot();
    job["skills"] = json!([]);
    job["no_agent"] = json!(false);
    job["model"] = serde_json::Value::Null;
    prepare(root, job);
    let fixture = root.join("fixture.json");
    assert!(
        cli(root, &run_args(root, "job", fixture.to_str().unwrap()))
            .status
            .success()
    );
}

#[test]
fn failed_run_is_recorded_opens_an_incident_and_a_later_success_resolves_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut job = one_shot();
    job["schedule"] = json!({"kind":"interval", "minutes":10});
    job["repeat"] = json!({"times":null,"completed":0});
    prepare(root, job);
    let fixture = root.join("fixture.json");
    let fixture_str = fixture.to_str().unwrap();
    fs::write(&fixture, "[]").unwrap();
    let failed = cli(root, &run_args(root, "job", fixture_str));
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stdout).contains("Ran now: failed."));
    let job = &stored(root)["jobs"][0];
    assert_eq!(job["last_status"], "error");
    assert_eq!(job["failure_streak"], 1);
    assert!(job["last_failure"]["detail"].is_string());
    let incidents = String::from_utf8_lossy(&cli(root, &["cron", "incidents"]).stdout).into_owned();
    assert!(incidents.contains("Cron Failure Incidents"), "{incidents}");
    assert!(incidents.contains("detected"), "{incidents}");
    assert!(incidents.contains("Job:"), "{incidents}");

    fs::write(
        &fixture,
        r#"[{"reply":{"type":"text","chunks":["fixed"]}}]"#,
    )
    .unwrap();
    assert!(
        cli(root, &run_args(root, "job", fixture_str))
            .status
            .success()
    );
    let incidents =
        String::from_utf8_lossy(&cli(root, &["cron", "incidents", "--state", "resolved"]).stdout)
            .into_owned();
    assert!(incidents.contains("resolved"), "{incidents}");
    assert_eq!(stored(root)["jobs"][0]["failure_streak"], 0);
}

#[tokio::test]
async fn recovery_requires_exact_token_and_stopped_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    prepare(root, one_shot());
    let store = hermes_sqlite::SqliteCronClaims::open(root.into())
        .await
        .unwrap();
    let claim = store
        .try_claim("job", "2030-01-01T10:00:00+00:00")
        .await
        .unwrap()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&cli(root, &["cron", "claim", "job"]).stdout)
            .contains(&claim.token)
    );
    assert!(
        !cli(
            root,
            &[
                "cron",
                "resolve",
                "job",
                "--token",
                &claim.token,
                "--outcome",
                "failed"
            ]
        )
        .status
        .success()
    );
    assert!(
        !cli(
            root,
            &[
                "cron",
                "resolve",
                "job",
                "--token",
                "wrong",
                "--outcome",
                "failed",
                "--confirm-stopped"
            ]
        )
        .status
        .success()
    );
    assert!(
        cli(
            root,
            &[
                "cron",
                "resolve",
                "job",
                "--token",
                &claim.token,
                "--outcome",
                "failed",
                "--confirm-stopped"
            ]
        )
        .status
        .success()
    );
    assert_eq!(
        store.outcome("job", &claim.occurrence).await.unwrap(),
        Some(hermes_sqlite::CronOutcome::Failed)
    );
}

#[test]
fn python_created_job_runs_and_non_default_fields_fail_closed() {
    // Generated by pinned cron.jobs.create_job("Fixture prompt", "every 10m").
    let stored_fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/python_cron_job.json")).unwrap();
    let original = stored_fixture["jobs"][0].clone();
    let id = original["id"].as_str().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    prepare(root, original.clone());
    let fixture = root.join("fixture.json");
    let result = cli(root, &run_args(root, id, fixture.to_str().unwrap()));
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    for (field, value) in [
        ("skills", json!(["shell"])),
        ("no_agent", json!(true)),
        ("deliver", json!("origin")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut job = original.clone();
        job[field] = value;
        prepare(root, job);
        let fixture = root.join("fixture.json");
        let result = cli(root, &run_args(root, id, fixture.to_str().unwrap()));
        assert!(!result.status.success(), "accepted {field}");
        assert!(
            !root.join("sessions.sqlite3").exists(),
            "claimed before rejecting {field}"
        );
    }
}

#[test]
fn outcome_can_inspect_a_historical_occurrence_after_the_job_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    prepare(root, due_one_shot());
    let fixture = root.join("fixture.json");
    assert!(
        cli(root, &run_args(root, "job", fixture.to_str().unwrap()))
            .status
            .success()
    );
    assert!(
        String::from_utf8_lossy(&cli(root, &["cron", "outcome", "job"]).stdout)
            .contains("outcome: succeeded")
    );
    fs::remove_file(root.join("cron/jobs.json")).unwrap();
    let history = cli(root, &["cron", "runs", "job"]);
    let text = String::from_utf8_lossy(&history.stdout).into_owned();
    assert!(text.contains("succeeded"), "{text}");
}

#[test]
fn session_setup_failure_releases_claim_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    prepare(root, one_shot());
    fs::write(root.join("locks"), "not a directory").unwrap();
    let fixture = root.join("fixture.json");
    let result = cli(
        root,
        &[
            "cron",
            "run",
            "job",
            "--fixture",
            fixture.to_str().unwrap(),
            "--confirm-python-scheduler-stopped",
        ],
    );
    assert!(
        !result.status.success()
            || String::from_utf8_lossy(&result.stdout).contains("could not be dispatched")
    );
    let claim = cli(root, &["cron", "claim", "job"]);
    assert!(String::from_utf8_lossy(&claim.stdout).contains("No outstanding claim"));
    fs::remove_file(root.join("locks")).unwrap();
    assert!(
        cli(
            root,
            &[
                "cron",
                "run",
                "job",
                "--fixture",
                fixture.to_str().unwrap(),
                "--confirm-python-scheduler-stopped"
            ]
        )
        .status
        .success()
    );
}

#[test]
fn numeric_cron_occurrence_is_verified_before_claim() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("config.yaml"), "timezone: UTC\n").unwrap();
    let mut job = one_shot();
    job["schedule"] = json!({"kind":"cron", "expr":"0 12 * * *"});
    job["next_run_at"] = json!("2030-01-01T12:00:00Z");
    prepare(root, job.clone());
    let fixture = root.join("fixture.json");
    let args = run_args(root, "job", fixture.to_str().unwrap());
    let run = cli(root, &args);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(
        String::from_utf8_lossy(&run.stdout).ends_with("done\n"),
        "{}",
        String::from_utf8_lossy(&run.stdout)
    );

    for (expr, next_run, timezone) in [
        ("0 13 * * *", "2030-01-01T12:00:00Z", Some("UTC")),
        ("0 12 * * *", "2030-01-01T12:00:30Z", Some("UTC")),
        ("0 12 * * *", "2030-01-01T12:00:00Z", None),
        (
            "0 9 * * 1-5",
            "2030-01-06T09:00:00-05:00",
            Some("America/New_York"),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        if timezone.is_some() {
            fs::write(root.join("config.yaml"), "timezone: UTC\n").unwrap();
        }
        let mut invalid = one_shot();
        invalid["schedule"] = json!({"kind":"cron", "expr":expr});
        invalid["next_run_at"] = json!(next_run);
        if let Some(timezone) = timezone {
            invalid["timezone"] = json!(timezone);
        }
        prepare(root, invalid);
        let fixture = root.join("fixture.json");
        let result = cli(root, &run_args(root, "job", fixture.to_str().unwrap()));
        assert!(
            !result.status.success(),
            "accepted {expr} at {next_run}: {}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(!root.join("sessions.sqlite3").exists());
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut pinned = one_shot();
    pinned["schedule"] = json!({"kind":"cron", "expr":"0 9 * * 1-5"});
    pinned["timezone"] = json!("America/New_York");
    pinned["next_run_at"] = json!("2030-01-07T09:00:00-05:00");
    prepare(root, pinned);
    let fixture = root.join("fixture.json");
    let run = cli(root, &run_args(root, "job", fixture.to_str().unwrap()));
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
}
