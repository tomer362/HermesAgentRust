#![forbid(unsafe_code)]

//! `cron cancel` stops a live `cron run`: the exact claim is released, a terminal `cancelled`
//! outcome is recorded, and the job's failure streak is untouched. Loopback model only.

use std::io::Read;
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::tempdir;

fn hermes(state: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear();
    #[cfg(windows)]
    for name in ["SystemRoot", "WINDIR", "TEMP", "TMP", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "key")
        .arg("--state-dir")
        .arg(state);
    command
}

#[test]
fn cancelling_a_live_run_records_a_cancelled_outcome_and_no_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    // A model that accepts the request and then never answers until released.
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut buffer = [0_u8; 4096];
        let _ = stream.read(&mut buffer);
        accepted_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(40));
    });

    let state = tempdir().unwrap();
    std::fs::write(
        state.path().join("config.yaml"),
        format!("model:\n  default: m\n  base_url: http://{address}/v1\n"),
    )
    .unwrap();
    std::fs::create_dir_all(state.path().join("cron")).unwrap();
    std::fs::write(
        state.path().join("cron/jobs.json"),
        json!({"jobs": [{
            "id": "livejob", "name": "live", "prompt": "hello", "enabled": true,
            "state": "scheduled", "schedule": {"kind": "interval", "minutes": 10},
            "repeat": {"times": null, "completed": 0},
            "next_run_at": "2030-01-01T10:00:00+00:00", "failure_streak": 0
        }]})
        .to_string(),
    )
    .unwrap();

    let mut child = hermes(state.path())
        .args([
            "cron",
            "run",
            "livejob",
            "--confirm-python-scheduler-stopped",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    accepted_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the run reached the model");

    let cancel = hermes(state.path())
        .args(["cron", "cancel", "livejob", "--reason", "operator stop"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&cancel.stdout).into_owned();
    assert!(
        text.contains("Cancel requested for live (livejob)"),
        "{text}"
    );

    assert!(text.contains("  Execution: cron-"), "{text}");
    assert!(
        text.contains("  Cancel requested; the run stops at its next cancel check."),
        "{text}"
    );

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the run did not stop after cancel"
        );
        thread::sleep(Duration::from_millis(50));
    };
    let _ = release_tx.send(());
    let output = child.wait_with_output().unwrap();
    let out = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        status.success(),
        "{out}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(out.contains("Ran now: cancelled."), "{out}");

    let runs = hermes(state.path())
        .args(["cron", "runs", "livejob"])
        .output()
        .unwrap();
    let runs = String::from_utf8_lossy(&runs.stdout).into_owned();
    assert!(runs.contains("cancelled"), "{runs}");
    assert!(runs.contains("reason=operator stop"), "{runs}");

    let stored: Value =
        serde_json::from_slice(&std::fs::read(state.path().join("cron/jobs.json")).unwrap())
            .unwrap();
    let job = &stored["jobs"][0];
    assert_eq!(job["last_status"], "cancelled");
    assert!(job["last_error"].is_null());
    assert_eq!(job["failure_streak"], 0);
    assert!(job.get("last_failure").is_none_or(Value::is_null));
    let incidents = hermes(state.path())
        .args(["cron", "incidents"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&incidents.stdout).contains("No cron failure incidents"));
    server.join().unwrap();
}
