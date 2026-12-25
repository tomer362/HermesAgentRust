use hermes_sqlite::{CronOutcome, SqliteCronClaims};
use serde_json::{Value, json};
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
fn prepare(root: &Path, jobs: Vec<Value>) -> String {
    fs::create_dir_all(root.join("cron")).unwrap();
    fs::write(root.join("config.yaml"), "timezone: UTC\n").unwrap();
    fs::write(
        root.join("cron/jobs.json"),
        json!({"jobs": jobs}).to_string(),
    )
    .unwrap();
    let fixture = root.join("fixture.json");
    fs::write(&fixture, r#"[{"reply":{"type":"text","chunks":["done"]}}]"#).unwrap();
    fixture.to_str().unwrap().to_owned()
}
fn tick(root: &Path, fixture: &str, now: &str) -> String {
    let out = cli(
        root,
        &[
            "cron",
            "tick",
            "--enable-scheduler-tick",
            "--confirm-python-scheduler-stopped",
            "--fixture",
            fixture,
            "--now",
            now,
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}
fn jobs(root: &Path) -> Vec<Value> {
    let v: Value = serde_json::from_slice(&fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
    v["jobs"].as_array().unwrap().clone()
}
fn interval(next: &str) -> Value {
    json!({"id":"j","prompt":"hi","enabled":true,"state":"scheduled",
        "schedule":{"kind":"interval","minutes":60},"next_run_at":next})
}

#[test]
fn disabled_without_explicit_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let f = prepare(dir.path(), vec![interval("2030-01-01T10:00:00+00:00")]);
    let out = cli(
        dir.path(),
        &[
            "cron",
            "tick",
            "--fixture",
            &f,
            "--now",
            "2030-01-01T10:00:00Z",
        ],
    );
    assert!(!out.status.success());
    assert!(!dir.path().join("sessions.sqlite3").exists());
}

#[tokio::test]
async fn due_interval_runs_advances_and_is_not_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let f = prepare(root, vec![interval("2030-01-01T10:00:00+00:00")]);
    assert!(tick(root, &f, "2030-01-01T09:59:00Z").is_empty());
    let out = tick(root, &f, "2030-01-01T10:01:00Z");
    assert!(
        out.contains("j: ran 2030-01-01T10:00:00+00:00: succeeded"),
        "{out}"
    );
    let job = &jobs(root)[0];
    assert_eq!(job["next_run_at"], "2030-01-01T11:01:00+00:00");
    assert_eq!(job["last_status"], "ok");
    assert_eq!(job["last_dispatch"]["kind"], "on_time");
    let log = fs::read_to_string(root.join("logs").join("agent.log")).unwrap();
    assert!(
        log.contains("INFO cron.scheduler: Running job 'j' (ID: j)"),
        "{log}"
    );
    assert!(
        log.contains("INFO cron.scheduler: Job 'j' completed successfully"),
        "{log}"
    );
    let claims = SqliteCronClaims::open(root.into()).await.unwrap();
    assert!(claims.get("j").await.unwrap().is_none());
    assert_eq!(
        claims
            .outcome("j", "2030-01-01T10:00:00+00:00")
            .await
            .unwrap(),
        Some(CronOutcome::Succeeded)
    );
    assert!(tick(root, &f, "2030-01-01T10:02:00Z").is_empty());
}

#[test]
fn one_shot_completes_and_late_one_shot_is_retired_unless_catch_up() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let once = |id: &str, at: &str, catch_up: Option<bool>| {
        let mut j = json!({"id":id,"prompt":"hi","enabled":true,
            "schedule":{"kind":"once","run_at":at},"next_run_at":at});
        if let Some(c) = catch_up {
            j["catch_up"] = json!(c);
        }
        j
    };
    let f = prepare(
        root,
        vec![
            once("a", "2030-01-01T10:00:00+00:00", None),
            once("b", "2030-01-01T09:00:00+00:00", None),
            once("c", "2030-01-01T09:00:00+00:00", Some(true)),
        ],
    );
    let out = tick(root, &f, "2030-01-01T10:02:00Z");
    assert!(out.contains("a: ran"), "{out}");
    assert!(
        out.contains("b: one-shot") && out.contains("retired without running"),
        "{out}"
    );
    assert!(out.contains("c: ran"), "{out}");
    let all = jobs(root);
    for j in &all {
        assert_eq!(j["state"], "completed");
        assert_eq!(j["enabled"], false);
        assert!(j["next_run_at"].is_null());
    }
    assert_eq!(all[1]["last_status"], "missed");
    assert!(tick(root, &f, "2030-01-01T10:03:00Z").is_empty());
}

#[test]
fn missed_recurring_skips_without_catch_up_and_runs_once_with_it() {
    for catch_up in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut job = interval("2030-01-01T06:00:00+00:00");
        job["catch_up"] = json!(catch_up);
        let f = prepare(root, vec![job]);
        let out = tick(root, &f, "2030-01-01T10:00:00Z");
        let stored = &jobs(root)[0];
        if catch_up {
            assert!(out.contains("j: ran"), "{out}");
            assert_eq!(stored["last_dispatch"]["kind"], "catch_up");
        } else {
            assert!(out.contains("catch-up off, skipped"), "{out}");
            assert!(stored["last_run_at"].is_null());
        }
        assert_eq!(stored["next_run_at"], "2030-01-01T11:00:00+00:00");
    }
}

#[test]
fn profile_catch_up_missed_controls_only_the_recurring_default() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let default = interval("2030-01-01T06:00:00+00:00");
    let mut opted_in = interval("2030-01-01T06:00:00+00:00");
    opted_in["id"] = json!("opted-in");
    opted_in["catch_up"] = json!(true);
    let mut opted_out = interval("2030-01-01T06:00:00+00:00");
    opted_out["id"] = json!("opted-out");
    opted_out["catch_up"] = json!(false);
    let mut grace_limited = interval("2030-01-01T06:00:00+00:00");
    grace_limited["id"] = json!("grace");
    grace_limited["grace_minutes"] = json!(1);
    let f = prepare(root, vec![default, opted_in, opted_out, grace_limited]);
    fs::write(
        root.join("config.yaml"),
        "timezone: UTC\ncron:\n  catch_up_missed: false\n",
    )
    .unwrap();

    let out = tick(root, &f, "2030-01-01T10:00:00Z");
    assert!(
        out.contains("j: missed") && out.contains("catch-up off, skipped"),
        "{out}"
    );
    assert!(out.contains("opted-in: ran"), "{out}");
    assert!(out.contains("opted-out: missed"), "{out}");
    assert!(out.contains("grace: missed"), "{out}");
    let stored = jobs(root);
    for id in ["j", "opted-out", "grace"] {
        let job = stored.iter().find(|job| job["id"] == id).unwrap();
        assert!(job["last_run_at"].is_null(), "{id}: {job}");
        assert_eq!(job["next_run_at"], "2030-01-01T11:00:00+00:00");
    }
    let job = stored.iter().find(|job| job["id"] == "opted-in").unwrap();
    assert_eq!(job["last_status"], "ok");
}

#[test]
fn failed_turn_is_recorded_and_streak_counts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let f = prepare(root, vec![interval("2030-01-01T10:00:00+00:00")]);
    fs::write(&f, "[]").unwrap();
    let out = tick(root, &f, "2030-01-01T10:00:00Z");
    assert!(out.contains("failed"), "{out}");
    let job = &jobs(root)[0];
    assert_eq!(job["last_status"], "error");
    assert_eq!(job["failure_streak"], 1);
    assert_eq!(job["next_run_at"], "2030-01-01T11:00:00+00:00");
}

#[test]
fn cron_job_runs_on_lattice_and_reanchors_off_lattice() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let job = json!({"id":"c","prompt":"hi","enabled":true,
        "schedule":{"kind":"cron","expr":"0 * * * *"},"next_run_at":"2030-01-01T10:30:00+00:00"});
    let f = prepare(root, vec![job]);
    let out = tick(root, &f, "2030-01-01T10:31:00Z");
    assert!(out.contains("re-anchored"), "{out}");
    assert_eq!(jobs(root)[0]["next_run_at"], "2030-01-01T11:00:00+00:00");
    let out = tick(root, &f, "2030-01-01T11:00:30Z");
    assert!(out.contains("c: ran"), "{out}");
    assert_eq!(jobs(root)[0]["next_run_at"], "2030-01-01T12:00:00+00:00");
}

#[tokio::test]
async fn stale_claims_are_recovered_and_fresh_ones_block() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let f = prepare(root, vec![interval("2030-01-01T10:00:00+00:00")]);
    let claims = SqliteCronClaims::open(root.into()).await.unwrap();
    let now = chrono::DateTime::parse_from_rfc3339("2030-01-01T10:10:00Z")
        .unwrap()
        .timestamp();
    claims
        .try_claim_at("j", "2030-01-01T10:00:00+00:00", now - 60)
        .await
        .unwrap()
        .unwrap();
    let out = tick(root, &f, "2030-01-01T10:10:00Z");
    assert!(out.contains("claimed by another run"), "{out}");
    assert!(jobs(root)[0]["last_run_at"].is_null());
    // Past the TTL the claim is recovered; the dead occurrence is fenced failed, never replayed.
    let out = tick(root, &f, "2030-01-01T10:45:00Z");
    assert!(out.contains("recovered stale claim"), "{out}");
    assert!(out.contains("already finished; advanced"), "{out}");
    assert_eq!(
        claims
            .outcome("j", "2030-01-01T10:00:00+00:00")
            .await
            .unwrap(),
        Some(CronOutcome::Failed)
    );
    assert!(claims.get("j").await.unwrap().is_none());
    assert_eq!(jobs(root)[0]["next_run_at"], "2030-01-01T11:45:00+00:00");
}

#[test]
fn unsupported_job_is_contained_and_siblings_still_run() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut bad = interval("2030-01-01T10:00:00+00:00");
    bad["id"] = json!("bad");
    bad["script"] = json!("danger.sh");
    let f = prepare(root, vec![bad, interval("2030-01-01T10:00:00+00:00")]);
    let out = tick(root, &f, "2030-01-01T10:00:00Z");
    assert!(
        out.contains("bad: skipped: job runs a script, which the Rust scheduler cannot run"),
        "{out}"
    );
    assert!(out.contains("j: ran"), "{out}");
}

fn manual_run(root: &Path, fixture: &str, id: &str) -> Output {
    cli(
        root,
        &[
            "cron",
            "run",
            id,
            "--fixture",
            fixture,
            "--confirm-python-scheduler-stopped",
        ],
    )
}

#[test]
fn manual_run_accepts_tick_written_fields_and_refuses_retired_one_shot() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut failing = interval("2030-01-01T10:00:00+00:00");
    failing["id"] = json!("f");
    failing["repeat"] = json!({"times": 5, "completed": 0});
    let once = json!({"id":"o","prompt":"hi","enabled":true,
        "schedule":{"kind":"once","run_at":"2030-01-01T10:00:00+00:00"},
        "next_run_at":"2030-01-01T10:00:00+00:00"});
    let f = prepare(
        root,
        vec![interval("2030-01-01T10:00:00+00:00"), failing, once],
    );
    let good = root.join("good.json");
    fs::copy(&f, &good).unwrap();
    // A failing tick (empty script) leaves failure fields on the jobs.
    fs::write(&f, "[]").unwrap();
    tick(root, &f, "2030-01-01T10:00:00Z");
    let stored = jobs(root);
    assert_eq!(stored[0]["last_status"], "error");
    assert_eq!(stored[2]["state"], "completed");
    assert!(stored[0]["last_failure"].is_object());
    assert!(stored[0]["last_dispatch"].is_object());
    for id in ["j", "f"] {
        let out = manual_run(root, good.to_str().unwrap(), id);
        assert!(
            out.status.success(),
            "{id}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(text.contains("Ran now: succeeded."), "{text}");
        assert!(text.ends_with("done\n"), "{text}");
    }
    let out = manual_run(root, good.to_str().unwrap(), "o");
    // A retired (completed, disabled) job is not runnable: upstream NOT_RUNNABLE_ERROR.
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .contains("Job is paused/disabled; resume it before running.")
    );
}
