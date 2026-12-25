use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(profile.join("cron")).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    std::fs::write(
        profile.join("cron/jobs.json"),
        json!({"jobs": [{
            "id": "jobabcdef12", "name": "flaky", "prompt": "hello", "enabled": true,
            "state": "scheduled", "schedule": {"kind": "interval", "minutes": 10},
            "repeat": {"times": null, "completed": 0},
            "next_run_at": "2030-01-01T10:00:00+00:00"
        }]})
        .to_string(),
    )
    .unwrap();
    profile
}

fn run(state: &Path, fixture: &Path) -> Output {
    cli(
        state,
        &[
            "cron",
            "run",
            "jobabcdef12",
            "--fixture",
            fixture.to_str().unwrap(),
            "--confirm-python-scheduler-stopped",
        ],
    )
}

#[test]
fn empty_store_reports_no_incidents_without_creating_the_ledger() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let output = cli(&state, &["cron", "incidents"]);
    assert!(output.status.success());
    assert_eq!(stdout(&output), "No cron failure incidents recorded.\n");
    assert!(!profile.join("cron/executions.db").exists());
    let filtered = stdout(&cli(&state, &["cron", "incidents", "--state", "closed"]));
    assert!(
        filtered.contains("(filtered by state 'closed')"),
        "{filtered}"
    );
}

#[test]
fn ack_silences_repeats_of_the_same_signature_and_a_new_error_mints_a_new_incident() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let failing = temporary.path().join("fail.json");
    std::fs::write(&failing, "[]").unwrap();

    assert!(!run(&state, &failing).status.success());
    // Stored where upstream keeps it: cron/executions.db.
    assert!(profile.join("cron/executions.db").is_file());
    let log = std::fs::read_to_string(profile.join("logs").join("agent.log")).unwrap();
    assert!(
        log.contains("INFO cron.scheduler: Running job 'flaky' (ID: jobabcdef12)"),
        "{log}"
    );
    assert!(
        log.contains("ERROR cron.scheduler: Job 'jobabcdef12':"),
        "{log}"
    );
    let listed = stdout(&cli(&state, &["cron", "incidents"]));
    assert!(listed.contains("detected"), "{listed}");
    assert!(listed.contains("1 incident(s)"), "{listed}");
    let id = listed
        .lines()
        .find(|line| line.trim_start().starts_with("jobabc_"))
        .and_then(|line| line.split_whitespace().next())
        .unwrap()
        .to_owned();

    // The same failure again refreshes the same incident (keyed by job + error signature).
    assert!(!run(&state, &failing).status.success());
    let again = stdout(&cli(&state, &["cron", "incidents"]));
    assert!(again.contains("1 incident(s)"), "{again}");

    let ack = cli(&state, &["cron", "incidents", "ack", &id]);
    assert!(ack.status.success());
    assert!(stdout(&ack).contains(&format!("Incident {id} acknowledged (closed).")));
    let twice = stdout(&cli(&state, &["cron", "incidents", "ack", &id]));
    assert!(twice.contains("not found or already closed"), "{twice}");

    // A repeat after the ack stays closed: still one incident, still closed.
    assert!(!run(&state, &failing).status.success());
    let closed = stdout(&cli(&state, &["cron", "incidents", "--state", "closed"]));
    assert!(closed.contains(&id), "{closed}");
    let detected = stdout(&cli(&state, &["cron", "incidents", "--state", "detected"]));
    assert!(
        detected.contains("No cron failure incidents recorded."),
        "{detected}"
    );

    let missing = cli(&state, &["cron", "incidents", "ack"]);
    assert!(!missing.status.success());
    assert!(stdout(&missing).contains("Incident ID required"));
}
