#![forbid(unsafe_code)]

//! CLI coverage for external secret sources: selectors (`secrets sources` / `sync` / `resolve`),
//! profile resolution/doctor integration, fail-closed diagnostics and no value leakage.

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn run(state: &Path, arguments: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().unwrap()
}

fn cli(state: &Path, arguments: &[&str]) -> Output {
    run(state, arguments, &[])
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn combined(output: &Output) -> String {
    format!("{}{}", stdout(output), stderr(output))
}

fn seed(state: &Path, config: &str) -> std::path::PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    std::fs::write(profile.join(".env"), "").unwrap();
    profile
}

#[cfg(unix)]
#[test]
fn command_source_selectors_sync_resolve_doctor_and_no_value_leak() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    let helper = temp.path().join("helper.sh");
    let secret = "opaque-cli-secret-value-9876543210";
    std::fs::write(
        &helper,
        format!("#!/bin/sh\nprintf 'CMDTEST_API_KEY={secret}\\nORDINARY_REGION=eu-central-1\\n'\n"),
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "model:\n  default: safe-model\n  api_key: ${{CMDTEST_API_KEY}}\nsecrets:\n  command:\n    enabled: true\n    command: {}\n",
            helper.display()
        ),
    )
    .unwrap();
    std::fs::write(profile.join(".env"), "").unwrap();

    // Static source selector shows the source and its configuration health.
    let sources = cli(&state, &["secrets", "sources", "--json"]);
    assert!(sources.status.success(), "{}", combined(&sources));
    let parsed: serde_json::Value = serde_json::from_str(&stdout(&sources)).unwrap();
    let command = parsed["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "command")
        .unwrap();
    assert_eq!(command["enabled"], true);
    assert_eq!(command["ok"], true);

    // Dry-run sync reports names/statuses and never values.
    let dry = cli(
        &state,
        &["secrets", "sync", "--source", "command", "--json"],
    );
    assert!(dry.status.success(), "{}", combined(&dry));
    let text = combined(&dry);
    assert!(!text.contains(secret), "{text}");
    let parsed: serde_json::Value = serde_json::from_str(&stdout(&dry)).unwrap();
    assert_eq!(parsed["sources"][0]["name"], "command");
    assert_eq!(parsed["sources"][0]["applied"][0], "CMDTEST_API_KEY");

    // Unknown selector fails closed.
    let unknown = cli(&state, &["secrets", "sync", "--source", "nope"]);
    assert!(!unknown.status.success());
    assert!(combined(&unknown).contains("unknown secret source"));

    // Config resolution hydrates external sources so `${VAR}` resolves (and doctor reports it).
    let got = cli(&state, &["config", "get", "model.api_key", "--raw"]);
    assert!(got.status.success(), "{}", combined(&got));
    assert_eq!(stdout(&got).trim(), secret);
    let resolved = cli(&state, &["secrets", "resolve", "${CMDTEST_API_KEY}"]);
    assert!(resolved.status.success(), "{}", combined(&resolved));
    assert_eq!(stdout(&resolved).trim(), secret);
    let external = cli(
        &state,
        &["secrets", "resolve", "${command:CMDTEST_API_KEY}"],
    );
    assert!(external.status.success(), "{}", combined(&external));
    assert_eq!(stdout(&external).trim(), secret);

    let applied = cli(
        &state,
        &["secrets", "sync", "--source", "command", "--apply"],
    );
    assert!(applied.status.success(), "{}", combined(&applied));
    assert!(combined(&applied).contains("Applied 2 secret(s)"));
    assert!(!combined(&applied).contains(secret));

    let doctor = cli(&state, &["doctor"]);
    let doctor_text = combined(&doctor);
    assert!(
        doctor_text.contains("external secret source 'Command helper'"),
        "{doctor_text}"
    );
    assert!(!doctor_text.contains(secret), "{doctor_text}");
}

#[test]
fn failing_external_source_is_reported_without_values_and_does_not_break_config() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: safe-model\nsecrets:\n  bitwarden:\n    enabled: true\n    project_id: 12345678-1234-1234-1234-123456789abc\n",
    );
    std::fs::write(profile.join(".env"), "").unwrap();

    let sources = cli(&state, &["secrets", "sources", "--json"]);
    assert!(sources.status.success(), "{}", combined(&sources));
    let parsed: serde_json::Value = serde_json::from_str(&stdout(&sources)).unwrap();
    let bitwarden = parsed["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "bitwarden")
        .unwrap();
    assert_eq!(bitwarden["enabled"], true);
    assert_eq!(bitwarden["ok"], false);
    assert!(
        bitwarden["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message.as_str().unwrap().contains("BWS_ACCESS_TOKEN"))
    );

    let sync = cli(&state, &["secrets", "sync", "--json"]);
    assert!(sync.status.success(), "{}", combined(&sync));
    let parsed: serde_json::Value = serde_json::from_str(&stdout(&sync)).unwrap();
    assert_eq!(parsed["sources"][0]["error_kind"], "not_configured");
    assert_eq!(parsed["sources"][0]["applied"].as_array().unwrap().len(), 0);

    let doctor = cli(&state, &["doctor"]);
    let doctor_text = combined(&doctor);
    assert!(
        doctor_text.contains("external secret source"),
        "{doctor_text}"
    );
    assert!(!doctor.status.success());

    // `${bws:...}` direct resolution fails closed with the source error, never a value.
    let external = run(
        &state,
        &["secrets", "resolve", "${bws:MY_KEY}"],
        &[("BWS_ACCESS_TOKEN", "")],
    );
    assert!(!external.status.success());
    assert!(combined(&external).contains("BWS_ACCESS_TOKEN"));
}
