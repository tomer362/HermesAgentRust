use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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

fn seed(state: &Path, jobs: &str) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(profile.join("cron")).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    std::fs::write(profile.join("cron/jobs.json"), jobs).unwrap();
    profile
}

#[test]
fn remove_looks_jobs_up_by_id_or_name() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        r#"{"jobs":[{"id":"job-1","name":"First","schedule":"30m","enabled":true},{"id":"job-2","name":"Second","schedule":"1h","enabled":false}]}"#,
    );

    let removed = cli(&state, &["cron", "remove", "job-1"]);
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert!(stdout(&removed).contains("Removed job: First (job-1)"));
    let listed = stdout(&cli(&state, &["cron", "list", "--all"]));
    assert!(!listed.contains("job-1"), "{listed}");

    // Names match case-insensitively (upstream resolve_job_ref).
    let by_name = cli(&state, &["cron", "rm", "SECOND"]);
    assert!(by_name.status.success());
    assert!(stdout(&by_name).contains("Removed job: Second (SECOND)"));
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(profile.join("cron/jobs.json")).unwrap())
            .unwrap();
    assert!(stored["jobs"].as_array().unwrap().is_empty());
}

#[test]
fn ambiguous_names_are_errors_and_id_prefixes_are_not_matched() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        r#"[{"id":"alpha-123","name":"Twin","enabled":true},{"id":"alpha-456","name":"twin","enabled":true}]"#,
    );

    let ambiguous = cli(&state, &["cron", "remove", "TWIN"]);
    assert!(!ambiguous.status.success());
    let text = String::from_utf8_lossy(&ambiguous.stderr);
    assert!(text.contains("is ambiguous"), "{text}");
    assert!(text.contains("alpha-123, alpha-456"), "{text}");

    // Upstream has no ID-prefix lookup.
    let prefix = cli(&state, &["cron", "remove", "alpha"]);
    assert!(!prefix.status.success());
    assert!(String::from_utf8_lossy(&prefix.stderr).contains("not found"));

    let removed = cli(&state, &["cron", "remove", "alpha-456"]);
    assert!(removed.status.success());
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(profile.join("cron/jobs.json")).unwrap())
            .unwrap();
    assert_eq!(stored.as_array().unwrap().len(), 1);
    assert_eq!(stored[0]["id"], "alpha-123");

    std::fs::remove_file(profile.join("cron/jobs.json")).unwrap();
    let no_store = cli(&state, &["cron", "remove", "alpha-123"]);
    assert!(!no_store.status.success());
    assert!(String::from_utf8_lossy(&no_store.stderr).contains("no cron jobs store"));
}

#[test]
fn pause_and_resume_jobs() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        r#"{"jobs":[{"id":"pause-1","name":"Pausable","schedule":{"kind":"interval","minutes":30},"enabled":true,"state":"scheduled"}]}"#,
    );

    let paused = cli(&state, &["cron", "pause", "pause-1"]);
    assert!(
        paused.status.success(),
        "{}",
        String::from_utf8_lossy(&paused.stderr)
    );
    assert!(stdout(&paused).contains("Paused job: Pausable (pause-1)"));
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(profile.join("cron/jobs.json")).unwrap())
            .unwrap();
    assert_eq!(stored["jobs"][0]["enabled"], false);
    assert_eq!(stored["jobs"][0]["state"], "paused");
    assert!(stored["jobs"][0]["paused_at"].is_string());

    let resumed = cli(&state, &["cron", "resume", "pause-1"]);
    assert!(resumed.status.success());
    assert!(stdout(&resumed).contains("Resumed job: Pausable (pause-1)"));
    assert!(stdout(&resumed).contains("Next run: "));
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(profile.join("cron/jobs.json")).unwrap())
            .unwrap();
    assert_eq!(stored["jobs"][0]["enabled"], true);
    assert_eq!(stored["jobs"][0]["state"], "scheduled");
    assert!(stored["jobs"][0]["paused_at"].is_null());
    assert!(stored["jobs"][0]["next_run_at"].is_string());
}

#[test]
fn rearm_oneshot_jobs_with_at_and_run_now() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        r#"{"jobs":[
            {"id":"done","name":"Once","enabled":false,"state":"completed","schedule":{"kind":"once","run_at":"2000-01-01T10:00:00+00:00","display":"once at 2000-01-01 10:00"},"schedule_display":"once at 2000-01-01 10:00","repeat":{"times":1,"completed":1},"next_run_at":null},
            {"id":"now","name":"Now","enabled":false,"state":"completed","schedule":{"kind":"once","run_at":"2000-01-01T10:00:00+00:00","display":"once at 2000-01-01 10:00"},"schedule_display":"once at 2000-01-01 10:00","repeat":{"times":1,"completed":1},"next_run_at":null},
            {"id":"repeat","name":"Recurring","enabled":true,"state":"scheduled","schedule":{"kind":"interval","minutes":30},"schedule_display":"every 30m","repeat":{"times":null,"completed":0},"next_run_at":"2030-01-01T00:00:00+00:00"}
        ]}"#,
    );

    let output = cli(
        &state,
        &["cron", "resume", "done", "--at", "2030-01-01T10:00:00"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("Re-armed job: Once (done)"), "{text}");
    assert!(
        text.contains("Next run: 2030-01-01T10:00:00+00:00"),
        "{text}"
    );
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(profile.join("cron/jobs.json")).unwrap())
            .unwrap();
    let job = &stored["jobs"][0];
    assert_eq!(job["enabled"], true);
    assert_eq!(job["state"], "scheduled");
    assert_eq!(job["schedule"]["run_at"], "2030-01-01T10:00:00+00:00");
    assert_eq!(job["next_run_at"], "2030-01-01T10:00:00+00:00");
    assert_eq!(job["repeat"]["completed"], 0);

    let run_now = cli(&state, &["cron", "resume", "now", "--run-now"]);
    assert!(
        run_now.status.success(),
        "{}",
        String::from_utf8_lossy(&run_now.stderr)
    );
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(profile.join("cron/jobs.json")).unwrap())
            .unwrap();
    let next =
        chrono::DateTime::parse_from_rfc3339(stored["jobs"][1]["next_run_at"].as_str().unwrap())
            .unwrap();
    assert!(
        next.with_timezone(&chrono::Utc) >= chrono::Utc::now() - chrono::Duration::seconds(120)
    );

    let both = cli(
        &state,
        &[
            "cron",
            "resume",
            "done",
            "--at",
            "2030-01-01T10:00:00",
            "--run-now",
        ],
    );
    assert!(!both.status.success());
    assert!(String::from_utf8_lossy(&both.stderr).contains("exactly one of --at or --run-now"));

    let recurring = cli(
        &state,
        &["cron", "resume", "repeat", "--at", "2030-01-01T10:00:00"],
    );
    assert!(!recurring.status.success());
    assert!(String::from_utf8_lossy(&recurring.stderr).contains("re-arm is one-shot-only"));

    let past = cli(
        &state,
        &["cron", "resume", "done", "--at", "2000-01-01T10:00:00"],
    );
    assert!(!past.status.success());
    assert!(String::from_utf8_lossy(&past.stderr).contains("in the past and cannot be scheduled"));
}
