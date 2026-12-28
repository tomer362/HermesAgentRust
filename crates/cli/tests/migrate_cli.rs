#![forbid(unsafe_code)]

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(state: &Path, arguments: &[&str]) -> Output {
    let home = state.parent().unwrap_or(state);
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn seed(state: &Path) -> std::path::PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  provider: xai\n  default: x-ai/grok-4-fast-non-reasoning\nauxiliary:\n  vision:\n    model: grok-3\ndelegation:\n  model: grok-code-fast-1\ntts:\n  xai:\n    model: grok-3\nplugins:\n  image_gen:\n    xai:\n      model: grok-imagine-image-pro\n",
    )
    .unwrap();
    profile
}

#[test]
fn migrate_xai_dry_run_reports_and_apply_rewrites_with_a_backup() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);

    let dry = cli(&state, &["migrate", "xai"]);
    assert!(dry.status.success(), "{}", stderr(&dry));
    let text = stdout(&dry);
    assert!(
        text.contains("Found 5 retired xAI model reference(s)"),
        "{text}"
    );
    assert!(
        text.contains(
            "model.default: 'x-ai/grok-4-fast-non-reasoning' \u{2192} use 'grok-4.3' (set reasoning_effort: \"none\")"
        ),
        "{text}"
    );
    assert!(text.contains("Dry-run mode"), "{text}");
    let unchanged = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(
        unchanged.contains("grok-4-fast-non-reasoning"),
        "{unchanged}"
    );

    let apply = cli(&state, &["migrate", "xai", "--apply"]);
    assert!(apply.status.success(), "{}", stderr(&apply));
    let text = stdout(&apply);
    assert!(text.contains("Updated 5 slot(s)"), "{text}");
    assert!(text.contains("Backup:"), "{text}");
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["model"]["default"], "grok-4.3");
    assert_eq!(config["model"]["reasoning_effort"], "none");
    assert_eq!(config["auxiliary"]["vision"]["model"], "grok-4.3");
    assert_eq!(config["delegation"]["model"], "grok-4.3");
    assert_eq!(config["tts"]["xai"]["model"], "grok-4.3");
    assert_eq!(
        config["plugins"]["image_gen"]["xai"]["model"],
        "grok-imagine-image-quality"
    );
    let backups = std::fs::read_dir(profile.join("backups/config"))
        .unwrap()
        .flatten()
        .collect::<Vec<_>>();
    assert_eq!(backups.len(), 1);

    let again = cli(&state, &["migrate", "xai"]);
    assert!(again.status.success(), "{}", stderr(&again));
    assert!(
        stdout(&again).contains("No retired xAI models in config"),
        "{}",
        stdout(&again)
    );
}

#[test]
fn migrate_xai_no_backup_and_bare_migrate() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);

    let apply = cli(&state, &["migrate", "xai", "--apply", "--no-backup"]);
    assert!(apply.status.success(), "{}", stderr(&apply));
    assert!(!stdout(&apply).contains("Backup:"), "{}", stdout(&apply));
    assert!(!profile.join("backups/config").exists());

    let bare = cli(&state, &["migrate"]);
    assert!(bare.status.success(), "{}", stderr(&bare));
    assert!(
        stdout(&bare).contains("No other agent setup found on this computer"),
        "{}",
        stdout(&bare)
    );
}
