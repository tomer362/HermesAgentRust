use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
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

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    profile
}

fn taps(profile: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(profile.join("skills/.hub/taps.json")).unwrap()).unwrap()
}

#[test]
fn list_add_and_remove_taps() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    let empty = cli(&state, &["skills", "tap", "list"]);
    assert!(empty.status.success());
    assert!(stdout(&empty).contains("No custom taps configured"));

    let added = cli(&state, &["skills", "tap", "add", "owner/repo"]);
    assert!(added.status.success(), "{}", stderr(&added));
    assert!(stdout(&added).contains("Added tap: owner/repo"));
    let stored = taps(&profile);
    assert_eq!(stored["taps"][0]["repo"], "owner/repo");
    assert_eq!(stored["taps"][0]["path"], "skills/");

    let duplicate = cli(&state, &["skills", "tap", "add", "owner/repo"]);
    assert!(duplicate.status.success());
    assert!(stdout(&duplicate).contains("Tap already exists: owner/repo"));
    assert_eq!(taps(&profile)["taps"].as_array().unwrap().len(), 1);

    let listed = stdout(&cli(&state, &["skills", "tap", "list"]));
    assert!(listed.contains("owner/repo"), "{listed}");
    assert!(listed.contains("skills/"), "{listed}");

    let removed = cli(&state, &["skills", "tap", "remove", "owner/repo"]);
    assert!(removed.status.success());
    assert!(stdout(&removed).contains("Removed tap: owner/repo"));
    assert_eq!(taps(&profile)["taps"].as_array().unwrap().len(), 0);

    let missing = cli(&state, &["skills", "tap", "remove", "owner/repo"]);
    assert!(missing.status.success());
    assert!(stdout(&missing).contains("Error: Tap not found: owner/repo"));
}

#[test]
fn invalid_repos_and_stores_are_rejected() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    let empty = cli(&state, &["skills", "tap", "add", ""]);
    assert!(empty.status.success());
    assert!(stdout(&empty).contains("Repo required"));

    std::fs::create_dir_all(profile.join("skills/.hub")).unwrap();
    std::fs::write(profile.join("skills/.hub/taps.json"), "not json").unwrap();
    let broken = cli(&state, &["skills", "tap", "list"]);
    assert!(!broken.status.success());
    assert!(stderr(&broken).contains("parse"));

    std::fs::write(profile.join("skills/.hub/taps.json"), r#"{"taps":"nope"}"#).unwrap();
    let wrong_shape = cli(&state, &["skills", "tap", "add", "owner/repo"]);
    assert!(!wrong_shape.status.success());
    assert!(stderr(&wrong_shape).contains("taps field must be an array"));
}
