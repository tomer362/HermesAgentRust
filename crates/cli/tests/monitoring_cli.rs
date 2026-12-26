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

fn seed(state: &Path, config: &str) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    profile
}

#[test]
fn defaults_report_disabled_export() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    let output = cli(&state, &["monitoring", "status"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("Health export:  disabled"), "{text}");
    assert!(text.contains("OTLP endpoint:  not configured"), "{text}");
    assert!(text.contains("OTel SDK:       not installed"), "{text}");
    assert!(
        text.contains("No prompts, messages, tool args/results"),
        "{text}"
    );
    assert!(!text.contains("Metrics:"), "{text}");
}

#[test]
fn enabled_export_reports_intervals_and_endpoint() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "monitoring:\n  gateway_health_export:\n    enabled: true\n    metrics_enabled: false\n    diagnostic_events_enabled: false\n    warning_error_events_enabled: true\n    export_interval_seconds: 10\n    logs_export_interval_seconds: 2\n  export:\n    otlp:\n      enabled: true\n      endpoint: https://otel.example/v1\n",
    );
    let output = cli(&state, &["monitoring", "status"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("Health export:  enabled"), "{text}");
    assert!(
        text.contains("Metrics:            off (interval 10s)"),
        "{text}"
    );
    assert!(text.contains("Diagnostic events:  off"), "{text}");
    assert!(
        text.contains("Warning/error logs: on (interval 2s)"),
        "{text}"
    );
    assert!(
        text.contains("OTLP endpoint:  https://otel.example/v1"),
        "{text}"
    );
    assert!(text.contains("Content safety:     always on"), "{text}");
}

#[test]
fn enabled_without_an_endpoint_is_called_out() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "monitoring:\n  export:\n    otlp:\n      enabled: true\n",
    );
    let output = cli(&state, &["monitoring", "status"]);
    assert!(output.status.success());
    assert!(
        stdout(&output).contains("enabled but no endpoint configured"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn status_reports_signal_targets_headers_resource_and_sanitized_instance_id() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "monitoring:\n  install_id: private-install-identifier\n  gateway_health_export:\n    enabled: true\n    resource_attributes:\n      service.name: hermes-gateway\n      deployment.environment.name: staging\n      user.email: user@example.com\n  export:\n    otlp:\n      enabled: true\n      endpoint: http://127.0.0.1:4318/v1/traces\n      headers_env:\n        DD-API-KEY: DD_KEY_ENV\n",
    );
    let output = cli(&state, &["monitoring", "status"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(
        text.contains("traces=http://127.0.0.1:4318/v1/traces metrics=http://127.0.0.1:4318/v1/metrics logs=http://127.0.0.1:4318/v1/logs"),
        "{text}"
    );
    assert!(
        text.contains("Headers:        1 env-backed header(s) (DD-API-KEY=DD_KEY_ENV)"),
        "{text}"
    );
    assert!(
        text.contains("Resource:") && text.contains("service.instance.id=sha256:"),
        "{text}"
    );
    assert!(
        text.contains("deployment.environment.name=staging"),
        "{text}"
    );
    assert!(!text.contains("private-install-identifier"), "{text}");
    assert!(!text.contains("user.email"), "{text}");
    assert!(
        text.contains("OTLP exporter:  built-in OTLP/HTTP JSON available (configured"),
        "{text}"
    );
    assert!(text.contains("OTel SDK:       not installed"), "{text}");
}
