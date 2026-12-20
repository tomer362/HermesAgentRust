use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_sqlite::{CronOutcome, SqliteCronClaims};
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

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    profile
}

#[tokio::test]
async fn lists_claims_and_outcomes_newest_first() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let claims = SqliteCronClaims::open(profile.clone()).await.unwrap();
    claims
        .try_claim("job-1", "2026-12-08T10:00:00+00:00")
        .await
        .unwrap()
        .unwrap();
    let finished = claims
        .try_claim("job-2", "2026-12-08T11:00:00+00:00")
        .await
        .unwrap()
        .unwrap();
    claims
        .finish(&finished, CronOutcome::Succeeded)
        .await
        .unwrap();

    let output = cli(&state, &["cron", "runs"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("claimed    job=job-1"), "{text}");
    assert!(text.contains("succeeded  job=job-2"), "{text}");
    assert!(
        text.find("2026-12-08T11:00:00").unwrap() < text.find("2026-12-08T10:00:00").unwrap(),
        "{text}"
    );

    let filtered = stdout(&cli(&state, &["cron", "runs", "job-1"]));
    assert!(filtered.contains("job-1"), "{filtered}");
    assert!(!filtered.contains("job-2"), "{filtered}");

    let limited = stdout(&cli(&state, &["cron", "history", "--limit", "1"]));
    assert!(limited.contains("job-2"), "{limited}");
    assert!(!limited.contains("job-1"), "{limited}");
}

#[test]
fn missing_store_reports_no_attempts() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let output = cli(&state, &["cron", "runs"]);
    assert!(output.status.success());
    assert_eq!(stdout(&output), "No cron execution attempts recorded.\n");
    assert!(!state.join("profiles/coder/sessions.sqlite3").exists());
}

#[tokio::test]
async fn cancel_releases_the_claim_and_records_a_cancellation() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let claims = SqliteCronClaims::open(profile.clone()).await.unwrap();
    claims
        .try_claim("job-1", "2026-12-08T10:00:00+00:00")
        .await
        .unwrap()
        .unwrap();

    let output = cli(
        &state,
        &["cron", "cancel", "job-1", "--reason", "operator stop"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(
        text.contains("Cancel requested for job-1 (job-1)"),
        "{text}"
    );
    assert!(
        text.contains("  Execution: cron-") && text.contains("(pid None)"),
        "{text}"
    );

    let runs = stdout(&cli(&state, &["cron", "runs"]));
    assert!(runs.contains("cancelled  job=job-1"), "{runs}");
    assert!(runs.contains("reason=operator stop"), "{runs}");

    let unknown = cli(&state, &["cron", "cancel", "ghost"]);
    assert!(!unknown.status.success());
    assert!(
        stdout(&unknown).contains("Failed to cancel run: Job with ID or name 'ghost' not found.")
    );

    let again = cli(&state, &["cron", "cancel", "job-1"]);
    // Not in the job store and nothing in flight any more: upstream's not-found error.
    assert!(!again.status.success());
    assert!(
        stdout(&again).contains("Failed to cancel run: Job with ID or name 'job-1' not found.")
    );
}
