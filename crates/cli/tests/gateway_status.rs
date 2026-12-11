use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(state: &Path, host: &str, port: u16) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .args(["gateway", "status"])
        .env("API_SERVER_HOST", host)
        .env("API_SERVER_PORT", port.to_string())
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn reports_running_when_the_health_endpoint_answers() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .unwrap();
    });

    let output = cli(&state, "127.0.0.1", port);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout(&output).contains(&format!(
            "Gateway is running (running at http://127.0.0.1:{port}/health)"
        )),
        "{}",
        stdout(&output)
    );
    server.join().unwrap();
}

#[test]
fn reports_not_running_when_nothing_listens() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    // Bind then drop to get a port nothing is listening on.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let output = cli(&state, "127.0.0.1", port);
    assert!(output.status.success());
    assert!(
        stdout(&output).contains(&format!(
            "Gateway is not running (not running at http://127.0.0.1:{port}/health)"
        )),
        "{}",
        stdout(&output)
    );
}

#[test]
fn status_summary_probes_the_gateway_health_endpoint() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .unwrap();
    });

    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("status")
        .env("API_SERVER_HOST", "127.0.0.1")
        .env("API_SERVER_PORT", port.to_string())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout(&output).contains(&format!("running at http://127.0.0.1:{port}/health")),
        "{}",
        stdout(&output)
    );
    server.join().unwrap();
}

#[test]
fn dump_reports_gateway_port_state() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        drop(stream);
    });

    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("dump")
        .env("API_SERVER_HOST", "127.0.0.1")
        .env("API_SERVER_PORT", port.to_string())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        stdout(&output).contains(&format!(
            "gateway:            running (port open at 127.0.0.1:{port})"
        )),
        "{}",
        stdout(&output)
    );
    server.join().unwrap();

    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    drop(closed);
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("dump")
        .env("API_SERVER_HOST", "127.0.0.1")
        .env("API_SERVER_PORT", closed_port.to_string())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        stdout(&output).contains(&format!(
            "gateway:            not running at 127.0.0.1:{closed_port}"
        )),
        "{}",
        stdout(&output)
    );
}

fn run_cli(state: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .output()
        .unwrap()
}

fn seed_profile(state: &Path) -> std::path::PathBuf {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "model:\n  default: test\n").unwrap();
    profile
}

#[cfg(unix)]
#[test]
fn stop_terminates_a_live_pid_file_gateway() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed_profile(&state);
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let pid = child.id();
    hermes_config::gateway_pid::write(&profile, pid).unwrap();

    let status = run_cli(&state, &["gateway", "status"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(
        stdout(&status).contains(&format!("Gateway is running (PID: {pid})")),
        "{}",
        stdout(&status)
    );

    let stopped = run_cli(&state, &["gateway", "stop"]);
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(
        stdout(&stopped).contains(&format!("Gateway stopped (pid {pid}).")),
        "{}",
        stdout(&stopped)
    );
    for _ in 0..50 {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(child.try_wait().unwrap().is_some());
    assert!(!profile.join("gateway.pid").exists());
}

#[test]
fn stop_reports_a_missing_or_stale_pid_file() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed_profile(&state);

    let missing = run_cli(&state, &["gateway", "stop"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stdout(&missing).contains("Gateway: not running (no pid file at"),
        "{}",
        stdout(&missing)
    );

    std::fs::write(
        profile.join("gateway.pid"),
        "{\"pid\": 99999999, \"started_at\": \"2026-12-08T00:00:00Z\"}\n",
    )
    .unwrap();
    let stale = run_cli(&state, &["gateway", "stop"]);
    assert_eq!(stale.status.code(), Some(1));
    assert!(
        stdout(&stale).contains("Gateway: not running (stale pid file for pid 99999999 removed)"),
        "{}",
        stdout(&stale)
    );
    assert!(!profile.join("gateway.pid").exists());
}

fn run_cli_env(state: &Path, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments);
    for (name, value) in envs {
        command.env(name, value);
    }
    command.output().unwrap()
}

#[cfg(unix)]
#[test]
fn start_spawns_a_detached_gateway_and_restart_replaces_it() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed_profile(&state);
    let envs = [
        ("API_SERVER_KEY", "synthetic-gateway-key-32-characters"),
        ("API_SERVER_PORT", "0"),
    ];

    let started = run_cli_env(&state, &["gateway", "start"], &envs);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    assert!(
        stdout(&started).contains("Gateway started (pid "),
        "{}",
        stdout(&started)
    );
    let first_pid = std::fs::read_to_string(profile.join("gateway.pid")).unwrap();
    assert!(first_pid.contains("\"pid\""), "{first_pid}");

    let status = run_cli(&state, &["gateway", "status"]);
    assert!(status.status.success());
    assert!(
        stdout(&status).contains("Gateway is running (PID: "),
        "{}",
        stdout(&status)
    );

    let restarted = run_cli_env(&state, &["gateway", "restart"], &envs);
    assert!(
        restarted.status.success(),
        "{}",
        String::from_utf8_lossy(&restarted.stderr)
    );
    let text = stdout(&restarted);
    assert!(text.contains("Gateway stopped (pid "), "{text}");
    assert!(text.contains("Gateway started (pid "), "{text}");
    let second_pid = std::fs::read_to_string(profile.join("gateway.pid")).unwrap();
    assert_ne!(first_pid, second_pid);

    let stopped = run_cli(&state, &["gateway", "stop"]);
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(!profile.join("gateway.pid").exists());
}

#[test]
fn deep_status_appends_the_recent_gateway_log_lines() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed_profile(&state);
    std::fs::create_dir_all(profile.join("logs")).unwrap();
    std::fs::write(
        profile.join("logs/gateway.log"),
        "first line\nsecond line\n",
    )
    .unwrap();

    let plain = stdout(&run_cli(&state, &["gateway", "status"]));
    assert!(!plain.contains("Recent logs:"), "{plain}");
    let deep = stdout(&run_cli(&state, &["gateway", "status", "--deep", "-l"]));
    assert!(
        deep.contains("Recent logs:\nfirst line\nsecond line"),
        "{deep}"
    );
}

#[test]
fn run_refuses_to_start_beside_a_live_gateway_record() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed_profile(&state);
    // This test process stands in for the running gateway: its record is live.
    hermes_config::gateway_pid::write(&profile, std::process::id()).unwrap();

    let output = run_cli_env(
        &state,
        &["gateway", "run"],
        &[
            ("API_SERVER_KEY", "synthetic-gateway-key-32-characters"),
            ("API_SERVER_PORT", "0"),
        ],
    );
    assert!(!output.status.success());
    let message = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        message.contains(&format!(
            "A gateway is already running (PID {})",
            std::process::id()
        )),
        "{message}"
    );
    assert!(
        message.contains("hermes gateway run --replace"),
        "{message}"
    );
    // The refused run must not remove the live gateway's record.
    assert!(profile.join("gateway.pid").exists());
}
