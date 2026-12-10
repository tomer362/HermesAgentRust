#![forbid(unsafe_code)]

//! `hermes auth priority`, `auth add --priority`, `auth logout`, `hermes logout` and the
//! deprecated `hermes login`, against a temporary state directory (offline).

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::tempdir;

fn hermes(state: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear().arg("--state-dir").arg(state).args(args);
    #[cfg(windows)]
    for name in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn ok(output: &Output) -> String {
    assert!(output.status.success(), "{}", text(&output.stderr));
    text(&output.stdout)
}

fn auth(state: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(state.join("auth.json")).unwrap()).unwrap()
}

fn labels(state: &Path, provider: &str) -> Vec<(String, i64)> {
    auth(state)["credential_pool"][provider]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["label"].as_str().unwrap().to_owned(),
                row["priority"].as_i64().unwrap(),
            )
        })
        .collect()
}

#[test]
fn add_priority_and_priority_command_renumber_contiguously() {
    let dir = tempdir().unwrap();
    let state = dir.path();
    for label in ["a", "b"] {
        ok(&hermes(
            state,
            &[
                "auth",
                "add",
                "openrouter",
                "--api-key",
                "k",
                "--label",
                label,
            ],
        ));
    }
    // Plain adds append at max(priority)+1.
    assert_eq!(
        labels(state, "openrouter"),
        [("a".into(), 0), ("b".into(), 1)]
    );
    let placed = ok(&hermes(
        state,
        &[
            "auth",
            "add",
            "openrouter",
            "--api-key",
            "k",
            "--label",
            "c",
            "--priority",
            "0",
        ],
    ));
    assert!(placed.contains("Placed openrouter credential \"c\" at priority 0 (#1 in"));
    assert_eq!(
        labels(state, "openrouter"),
        [("c".into(), 0), ("a".into(), 1), ("b".into(), 2)]
    );
    let moved = ok(&hermes(
        state,
        &["auth", "priority", "openrouter", "3", "1"],
    ));
    assert!(moved.contains("Set openrouter credential \"b\" to priority 1"));
    assert_eq!(
        labels(state, "openrouter"),
        [("c".into(), 0), ("b".into(), 1), ("a".into(), 2)]
    );
    // Out-of-range requests clamp and say so on stderr.
    let clamped = hermes(state, &["auth", "priority", "openrouter", "c", "99"]);
    assert!(clamped.status.success());
    assert!(text(&clamped.stderr).contains("so it was clamped"));
    assert_eq!(labels(state, "openrouter")[2].0, "c");
    // Removal is 1-based and renumbers.
    ok(&hermes(state, &["auth", "remove", "openrouter", "1"]));
    assert_eq!(
        labels(state, "openrouter"),
        [("a".into(), 0), ("c".into(), 1)]
    );
    let missing = hermes(state, &["auth", "priority", "openrouter", "nope", "0"]);
    assert!(!missing.status.success());
}

#[test]
fn logout_clears_providers_and_pool_and_resets_the_config() {
    let dir = tempdir().unwrap();
    let state = dir.path();
    ok(&hermes(
        state,
        &["auth", "add", "anthropic", "--api-key", "k"],
    ));
    let mut document = auth(state);
    document["active_provider"] = "anthropic".into();
    document["providers"] = serde_json::json!({"anthropic": {"type": "api-key"}});
    std::fs::write(state.join("auth.json"), document.to_string()).unwrap();
    std::fs::write(
        state.join("config.yaml"),
        "model:\n  default: x\n  provider: anthropic\n  base_url: http://x\n",
    )
    .unwrap();

    let out = ok(&hermes(state, &["logout"]));
    assert!(out.contains("Logged out of Anthropic."), "{out}");
    let after = auth(state);
    assert!(after["providers"].get("anthropic").is_none());
    assert!(after["credential_pool"].get("anthropic").is_none());
    assert!(after["active_provider"].is_null());
    let config = std::fs::read_to_string(state.join("config.yaml")).unwrap();
    assert!(config.contains("provider: auto"), "{config}");
    assert!(config.contains("https://openrouter.ai/api/v1"), "{config}");

    assert!(ok(&hermes(state, &["logout"])).contains("No provider is currently logged in."));
    let again = ok(&hermes(state, &["logout", "--provider", "anthropic"]));
    assert!(
        again.contains("No auth state found for Anthropic."),
        "{again}"
    );
    let unknown = hermes(state, &["logout", "--provider", "ghost"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(text(&unknown.stdout).contains("Unknown provider: ghost"));
}

#[test]
fn auth_logout_removes_a_pool_only_provider() {
    let dir = tempdir().unwrap();
    let state = dir.path();
    ok(&hermes(
        state,
        &["auth", "add", "openrouter", "--api-key", "k"],
    ));
    let out = ok(&hermes(state, &["auth", "logout", "openrouter"]));
    assert!(out.contains("Logged out of openrouter."), "{out}");
    assert!(auth(state)["credential_pool"].get("openrouter").is_none());
}

#[test]
fn login_is_a_deprecation_notice() {
    let dir = tempdir().unwrap();
    let out = ok(&hermes(
        dir.path(),
        &["login", "--provider", "nous", "--no-browser"],
    ));
    assert!(out.contains("The 'hermes login' command has been removed."));
    assert!(out.contains("Use 'hermes auth' to manage credentials,"));
}
