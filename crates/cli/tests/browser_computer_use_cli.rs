#![forbid(unsafe_code)]
//! CLI integration tests for `hermes browser connect/status/disconnect` and
//! `hermes computer-use status/permissions status` (deterministic loopback fake CDP and
//! fake-executable fixtures; no external network or desktop driver).

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n",
    )
    .unwrap();
    profile
}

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
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn fake_cdp_discovery() -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                break;
            };
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let Ok(count) = stream.read(&mut chunk) else {
                    return;
                };
                if count == 0 {
                    return;
                }
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let body = format!(
                "{{\"webSocketDebuggerUrl\":\"ws://{address}/devtools/browser/cli-test\"}}"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (address, handle)
}

#[test]
fn browser_connect_status_and_disconnect_roundtrip_config_and_live_override() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let (address, _server) = fake_cdp_discovery();
    let url = format!("http://{address}");

    let connected = cli(&state, &["browser", "connect", &url, "--json"]);
    assert!(
        connected.status.success(),
        "{}{}",
        stdout(&connected),
        String::from_utf8_lossy(&connected.stderr)
    );
    let body: Value = serde_json::from_str(&stdout(&connected)).unwrap();
    assert_eq!(body["connected"], true);
    assert_eq!(body["source"], "live_connect");
    assert_eq!(
        body["configured_url"],
        format!("ws://{address}/devtools/browser/cli-test")
    );
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(
        config.contains(&format!(
            "cdp_url: ws://{address}/devtools/browser/cli-test"
        )),
        "{config}"
    );

    let status = cli(&state, &["browser", "status", "--json"]);
    assert!(status.status.success());
    let snapshot: Value = serde_json::from_str(&stdout(&status)).unwrap();
    assert_eq!(snapshot["source"], "config");
    assert_eq!(
        snapshot["configured_url"],
        format!("ws://{address}/devtools/browser/cli-test")
    );
    assert!(snapshot["cloud_providers"].is_array());

    let rejected = cli(&state, &["browser", "connect", "ftp://invalid.example"]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("Unsupported CDP URL scheme"));

    let disconnected = cli(&state, &["browser", "disconnect"]);
    assert!(
        disconnected.status.success(),
        "{}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(!config.contains("cdp_url"), "{config}");
    let snapshot: Value =
        serde_json::from_str(&stdout(&cli(&state, &["browser", "status", "--json"]))).unwrap();
    assert_eq!(snapshot["connected"], false);
    assert_eq!(snapshot["source"], "none");
}

#[test]
fn browser_export_signins_refuses_tty_and_reports_disabled_when_consent_off() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let refused = cli(&state, &["browser", "export-signins"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(stdout(&refused).is_empty());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("Hermes Desktop"));

    let disabled = cli(&state, &["browser", "export-signins", "--json"]);
    assert_eq!(disabled.status.code(), Some(0));
    let line = stdout(&disabled);
    let body: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(body, serde_json::json!({"status": "disabled"}));
}

#[cfg(unix)]
#[test]
fn browser_close_profile_rejects_unresolvable_and_missing_holders() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let unsupported = cli(
        &state,
        &["browser", "close-profile", "--browser", "firefox"],
    );
    assert_eq!(unsupported.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&unsupported.stderr)
            .contains("Could not resolve the firefox profile directory")
    );

    let fake_home = temp.path().join("fake-home");
    std::fs::create_dir_all(&fake_home).unwrap();
    let missing = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["browser", "close-profile", "--browser", "chrome"])
        .env("HOME", &fake_home)
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing.stderr)
            .contains("no matching browser process found holding the profile"),
        "{}",
        String::from_utf8_lossy(&missing.stderr)
    );
}

#[test]
fn computer_use_status_and_permissions_report_missing_driver() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let missing = temp.path().join("no-such-cua-driver");
    let run = |arguments: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_hermes"))
            .arg("--state-dir")
            .arg(&state)
            .arg("--profile")
            .arg("coder")
            .args(arguments)
            .env("HERMES_CUA_DRIVER_CMD", &missing)
            .output()
            .unwrap()
    };
    let status = run(&["computer-use", "status", "--json"]);
    assert!(!status.status.success());
    let body: Value = serde_json::from_str(&stdout(&status)).unwrap();
    assert_eq!(body["installed"], false);
    assert_eq!(body["ready"], Value::Null);
    assert!(body["platform_supported"].is_boolean());
    assert_eq!(
        body["permission_capabilities"]["permission_mode"],
        "standard"
    );

    let permissions = run(&["computer-use", "permissions", "status", "--json"]);
    assert!(!permissions.status.success());
    let body: Value = serde_json::from_str(&stdout(&permissions)).unwrap();
    assert_eq!(body["installed"], false);

    let human = run(&["computer-use", "status"]);
    assert!(!human.status.success());
    assert!(stdout(&human).contains("cua-driver: not installed"));

    let install = run(&["computer-use", "install"]);
    assert!(!install.status.success());
    assert!(
        stdout(&install).contains("does not resolve to an executable"),
        "{}",
        stdout(&install)
    );
    assert!(String::from_utf8_lossy(&install.stderr).is_empty());

    let doctor = run(&["computer-use", "doctor", "--json"]);
    assert_eq!(doctor.status.code(), Some(2));
    assert!(stdout(&doctor).contains("cua-driver: not installed"));
}

#[cfg(unix)]
#[test]
fn computer_use_status_uses_fake_driver_contract_and_permission_probes() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let script = temp.path().join("fake-cua-driver");
    std::fs::write(
        &script,
        r#"#!/bin/sh
case "$1" in
  --version) echo "cua-driver 0.21.0" ;;
  manifest) printf '%s' '{"binary_version":"0.21.0","mcp_invocation":{"command":"cua-driver","args":["mcp"]},"subcommands":[{"name":"mcp","args":[{"name":"--socket"},{"name":"--grant"}]},{"name":"serve","args":[{"name":"--socket"},{"name":"--permission-mode"},{"name":"--capability-manifest"},{"name":"--approve-capability-manifest"},{"name":"--embedded"}]},{"name":"stop","args":[{"name":"--socket"}]}]}' ;;
  doctor) printf '%s' '{"ok":true,"probes":[{"label":"display","status":"ok","message":""}]}' ;;
  permissions) printf '%s' '{"accessibility":true,"screen_recording":true,"screen_recording_capturable":true}' ;;
  *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["computer-use", "status", "--json"])
        .env("HERMES_CUA_DRIVER_CMD", &script)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let body: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(body["installed"], true);
    assert_eq!(body["version"], "cua-driver 0.21.0");
    assert_eq!(body["ready"], true);
    assert_eq!(body["checks"][0]["label"], "display");

    // `install` validates the selected driver's runtime contract; on macOS a bare binary
    // without the signed CuaDriver.app fails closed with the app-bundle message.
    let install = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["computer-use", "install"])
        .env("HERMES_CUA_DRIVER_CMD", &script)
        .output()
        .unwrap();
    if cfg!(target_os = "macos") {
        assert!(!install.status.success());
        assert!(
            stdout(&install).contains("signed CuaDriver.app"),
            "{}",
            stdout(&install)
        );
    } else {
        assert!(
            install.status.success(),
            "{}{}",
            stdout(&install),
            String::from_utf8_lossy(&install.stderr)
        );
        assert!(stdout(&install).contains("cua-driver ready: 0.21.0"));
    }
}

#[cfg(unix)]
#[test]
fn computer_use_doctor_drives_fake_driver_mcp_health_report() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let script = temp.path().join("fake-cua-driver");
    std::fs::write(
        &script,
        r#"#!/bin/sh
case "$1" in
  --version) echo "cua-driver 0.22.0" ;;
  manifest) printf '%s' '{"binary_version":"0.22.0","mcp_invocation":{"command":"cua-driver","args":["mcp"]},"subcommands":[{"name":"mcp","args":[{"name":"--socket"},{"name":"--grant"}]},{"name":"serve","args":[{"name":"--socket"},{"name":"--permission-mode"},{"name":"--capability-manifest"},{"name":"--approve-capability-manifest"},{"name":"--embedded"}]},{"name":"stop","args":[{"name":"--socket"}]}]}' ;;
  mcp)
    IFS= read -r _line
    printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"cua-driver","version":"0.22.0"}}}'
    IFS= read -r _line
    IFS= read -r _line
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"content":[],"structuredContent":{"schema_version":"1","platform":"linux","driver_version":"0.22.0","overall":"ok","checks":[{"name":"platform_supported","status":"pass","message":"ok"}]}}}'
    ;;
  *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fake_home = temp.path().join("fake-home");
    std::fs::create_dir_all(&fake_home).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["computer-use", "doctor", "--json"])
        .env("HERMES_CUA_DRIVER_CMD", &script)
        .env("HOME", &fake_home)
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let body: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(body["overall"], "ok");
    assert_eq!(body["platform"], "linux");
    assert!(body.get("fallback").is_none());
    assert_eq!(body["hermes_identity"]["cli_version"], "cua-driver 0.22.0");
    assert_eq!(body["hermes_identity"]["version_mismatch"], false);
    assert_eq!(body["checks"][0]["name"], "platform_supported");
}
