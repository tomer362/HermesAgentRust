#![forbid(unsafe_code)]

use std::path::Path;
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
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn seed(state: &Path, config: &str) -> std::path::PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    profile
}

#[test]
fn fallback_aliases_are_listed_in_help() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    let fallback = stdout(&cli(&state, &["fallback", "--help"]));
    assert!(fallback.contains("ls"), "{fallback}");
    assert!(fallback.contains("rm"), "{fallback}");
}

#[test]
fn fallback_ls_matches_the_list_command() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "fallback_providers:\n  - provider: deepseek\n    model: deepseek-chat\n",
    );
    let listed = stdout(&cli(&state, &["fallback", "ls"]));
    assert!(listed.contains("deepseek-chat  (via deepseek)"), "{listed}");
    assert_eq!(listed, stdout(&cli(&state, &["fallback", "list"])));
}

#[test]
fn plugins_and_moa_aliases_resolve() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    for arguments in [
        ["plugins", "ls"],
        ["moa", "ls"],
        ["checkpoints", "list"],
        ["skills", "show"],
    ] {
        let output = cli(&state, &arguments);
        // `skills show` needs an identifier: clap still resolves the alias before complaining.
        if arguments[0] != "skills" {
            assert!(
                output.status.success(),
                "{arguments:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        } else {
            assert!(String::from_utf8_lossy(&output.stderr).contains("IDENTIFIER"));
        }
    }
}
