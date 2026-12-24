#![cfg(unix)]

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
        .env("API_SERVER_KEY", "synthetic-gateway-key-32-characters")
        .env("API_SERVER_PORT", "0")
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "model:\n  default: test\n").unwrap();
    profile
}

/// Wait until `path` contains `needle` (bounded deadline; no fixed sleep assumes child timing).
fn wait_for_log_line(path: &Path, needle: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && text.contains(needle)
        {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {needle:?} in {}",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn gateway_run_writes_lifecycle_entries_to_gateway_log() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    let started = cli(&state, &["gateway", "start"]);
    assert!(started.status.success(), "{}", stdout(&started));
    let started_stdout = stdout(&started);
    assert!(
        started_stdout.contains("Gateway started (pid ")
            && started_stdout.contains("logs/gateway.log"),
        "{started_stdout}"
    );
    wait_for_log_line(
        &profile.join("logs/gateway.log"),
        "gateway.platforms.api_server: [api_server] API server listening",
    );

    let stopped = cli(&state, &["gateway", "stop"]);
    assert!(stopped.status.success(), "{}", stdout(&stopped));

    let log = std::fs::read_to_string(profile.join("logs/gateway.log")).unwrap();
    assert!(log.contains("gateway.run: gateway starting"), "{log}");
    assert!(
        log.contains("gateway.run: no messaging platforms configured"),
        "{log}"
    );
    assert!(
        log.contains("gateway.platforms.api_server: [api_server] API server listening"),
        "{log}"
    );
    assert!(
        log.contains("gateway.platforms.api_server: [api_server] API server stopped"),
        "{log}"
    );
    assert!(log.contains("gateway.run: gateway stopped"), "{log}");
    // Child stderr sidecar exists and is separate from the structured gateway.log.
    assert!(profile.join("logs/gateway.error.log").exists());
}

#[test]
fn gateway_log_rotates_when_start_stream_crosses_the_limit() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::create_dir_all(profile.join("logs")).unwrap();
    // One byte over the fixed 5 MiB gateway.log rotation threshold (upstream hermes_logging.py:429).
    let oversized = vec![b'x'; 5 * 1024 * 1024 + 1];
    std::fs::write(profile.join("logs/gateway.log"), oversized).unwrap();

    let started = cli(&state, &["gateway", "start"]);
    assert!(started.status.success(), "{}", stdout(&started));
    wait_for_log_line(
        &profile.join("logs/gateway.log"),
        "gateway.run: gateway starting",
    );

    let stopped = cli(&state, &["gateway", "stop"]);
    assert!(stopped.status.success(), "{}", stdout(&stopped));

    assert!(profile.join("logs/gateway.log.1").is_file());
    let current = std::fs::read_to_string(profile.join("logs/gateway.log")).unwrap();
    assert!(
        current.contains("gateway.run: gateway starting"),
        "{current}"
    );
}
