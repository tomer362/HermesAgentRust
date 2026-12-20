use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rusqlite::Connection;
use serde_json::json;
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

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn seed(state: &Path, jobs: serde_json::Value) -> PathBuf {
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

fn note_count(profile: &Path) -> i64 {
    let connection = Connection::open(profile.join("cron/notepad.db")).unwrap();
    connection
        .query_row("SELECT COUNT(*) FROM cron_notepad", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn set_get_list_and_delete_round_trip() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, json!([]));

    let empty = cli(&state, &["cron", "notepad", "job-1"]);
    assert!(empty.status.success());
    assert!(stdout(&empty).contains("Notepad for job job-1 is empty."));

    let set = cli(&state, &["cron", "notepad", "job-1", "set", "cursor", "42"]);
    assert!(set.status.success(), "{}", stderr(&set));
    assert!(stdout(&set).contains("Set notepad key 'cursor' for job job-1."));

    let second = cli(
        &state,
        &["cron", "notepad", "job-1", "set", "watermark", "2026-12-07"],
    );
    assert!(second.status.success(), "{}", stderr(&second));

    let get = cli(&state, &["cron", "notepad", "job-1", "get", "cursor"]);
    assert!(get.status.success());
    assert_eq!(stdout(&get).trim(), "42");

    let list = cli(&state, &["cron", "notepad", "job-1", "list"]);
    assert!(list.status.success());
    let text = stdout(&list);
    assert!(text.contains("  cursor = 42"), "{text}");
    assert!(text.contains("  watermark = 2026-12-07"), "{text}");
    assert!(text.contains("updated: "), "{text}");
    // Sorted by key.
    assert!(text.find("cursor").unwrap() < text.find("watermark").unwrap());

    let delete = cli(&state, &["cron", "notepad", "job-1", "delete", "cursor"]);
    assert!(delete.status.success());
    assert!(stdout(&delete).contains("Deleted notepad key 'cursor'"));
    assert_eq!(note_count(&profile), 1);

    let missing = cli(&state, &["cron", "notepad", "job-1", "delete", "cursor"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(stdout(&missing).contains("No notepad key 'cursor'"));

    let missing_get = cli(&state, &["cron", "notepad", "job-1", "get", "cursor"]);
    assert_eq!(missing_get.status.code(), Some(1));
}

#[test]
fn usage_errors_are_reported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, json!([]));

    let set_without_value = cli(&state, &["cron", "notepad", "job-1", "set", "key"]);
    assert!(!set_without_value.status.success());
    assert!(
        stdout(&set_without_value)
            .contains("Usage: hermes cron notepad <job_id> set <key> <value>")
    );

    let get_without_key = cli(&state, &["cron", "notepad", "job-1", "get"]);
    assert!(!get_without_key.status.success());
    assert!(stdout(&get_without_key).contains("Usage: hermes cron notepad <job_id> get <key>"));

    let empty_job = cli(&state, &["cron", "notepad", "", "list"]);
    assert!(!empty_job.status.success());
    assert!(stdout(&empty_job).contains("A job ID is required."));
}

#[test]
fn size_caps_reject_oversized_writes_and_leave_the_store_untouched() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, json!([]));

    let long_key = "k".repeat(129);
    let key_output = cli(
        &state,
        &["cron", "notepad", "job-1", "set", &long_key, "value"],
    );
    assert!(!key_output.status.success());
    assert!(stdout(&key_output).contains("Notepad error: key too long"));

    let large_value = "v".repeat(16 * 1024 + 1);
    let value_output = cli(
        &state,
        &["cron", "notepad", "job-1", "set", "big", &large_value],
    );
    assert!(!value_output.status.success());
    assert!(stdout(&value_output).contains("Notepad error: value too large"));

    let chunk = "x".repeat(16 * 1024);
    for key in ["a", "b", "c"] {
        let output = cli(&state, &["cron", "notepad", "job-1", "set", key, &chunk]);
        assert!(output.status.success(), "{}", stderr(&output));
    }
    let overflow = cli(&state, &["cron", "notepad", "job-1", "set", "d", &chunk]);
    assert!(!overflow.status.success());
    assert!(stdout(&overflow).contains("notepad full"));
    assert_eq!(note_count(&profile), 3);
}

#[test]
fn removing_a_job_clears_its_notepad() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        json!([{"id": "job-1", "name": "Doomed", "schedule": "30m"}]),
    );
    assert!(
        cli(&state, &["cron", "notepad", "job-1", "set", "cursor", "1"])
            .status
            .success()
    );
    assert!(
        cli(&state, &["cron", "notepad", "job-2", "set", "other", "2"])
            .status
            .success()
    );

    let removed = cli(&state, &["cron", "remove", "job-1"]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    let text = stdout(&removed);
    assert!(text.contains("Removed job: Doomed (job-1)"), "{text}");

    let connection = Connection::open(profile.join("cron/notepad.db")).unwrap();
    let remaining: Vec<String> = connection
        .prepare("SELECT job_id FROM cron_notepad ORDER BY job_id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    assert_eq!(remaining, vec!["job-2".to_owned()]);
}
