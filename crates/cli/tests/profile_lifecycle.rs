use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(state: &Path, home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home);
    if cfg!(windows) {
        for var in ["SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(var) {
                command.env(var, value);
            }
        }
    }
    command.output().unwrap()
}

fn out(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn describe_rename_delete_and_info_round_trip() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    assert!(
        cli(&state, &home, &["profile", "create", "work", "--no-alias"])
            .status
            .success()
    );

    let set = cli(
        &state,
        &home,
        &["profile", "describe", "work", "--text", "Does work"],
    );
    assert!(out(&set).contains("Description updated for 'work'."));
    assert_eq!(
        out(&cli(&state, &home, &["profile", "describe", "work"])).trim(),
        "Does work"
    );

    let renamed = cli(&state, &home, &["profile", "rename", "work", "job"]);
    assert!(renamed.status.success(), "{}", out(&renamed));
    assert!(state.join("profiles/job").is_dir() && !state.join("profiles/work").exists());
    assert!(out(&renamed).contains("Renamed work"));
    let meta = std::fs::read_to_string(state.join("profiles/job/profile.yaml")).unwrap();
    assert!(meta.contains("previous_names"), "{meta}");

    let display = cli(&state, &home, &["profile", "rename", "default", "Main"]);
    assert!(out(&display).contains("Display name set: Main"));
    let listed = out(&cli(&state, &home, &["profile", "list"]));
    assert!(
        listed.contains("Main (default)") && listed.contains("job"),
        "{listed}"
    );

    let info = cli(&state, &home, &["profile", "info", "job"]);
    assert!(out(&info).contains("not a distribution"));

    // Wrong confirmation cancels; the profile stays.
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .args(["profile", "delete", "job"])
        .env("HOME", &home)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        child.stdin.take().unwrap().write_all(b"nope\n").unwrap();
    }
    let cancelled = child.wait_with_output().unwrap();
    assert!(out(&cancelled).contains("Cancelled."));
    assert!(state.join("profiles/job").is_dir());

    let deleted = cli(&state, &home, &["profile", "delete", "job", "-y"]);
    assert!(out(&deleted).contains("Profile 'job' deleted."));
    assert!(!state.join("profiles/job").exists());
    let missing = cli(&state, &home, &["profile", "delete", "job", "-y"]);
    assert!(!missing.status.success());
    assert!(out(&missing).contains("No profile named 'job'"));
}

#[cfg(unix)]
#[test]
fn alias_checks_collisions_and_rename_moves_the_wrapper() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    assert!(
        cli(&state, &home, &["profile", "create", "coder"])
            .status
            .success()
    );
    let wrapper = home.join(".local/bin/coder");
    let text = std::fs::read_to_string(&wrapper).unwrap();
    assert!(text.contains("-p coder"), "{text}");
    let refused = cli(
        &state,
        &home,
        &["profile", "alias", "coder", "--name", "gateway"],
    );
    assert!(!refused.status.success());
    assert!(out(&refused).contains("conflicts with a hermes subcommand"));
    std::fs::write(home.join(".local/bin/taken"), "#!/bin/sh\necho mine\n").unwrap();
    let foreign = cli(
        &state,
        &home,
        &["profile", "alias", "coder", "--name", "taken"],
    );
    assert!(out(&foreign).contains("conflicts with an existing command"));
    assert!(
        cli(&state, &home, &["profile", "rename", "coder", "dev"])
            .status
            .success()
    );
    assert!(!wrapper.exists() && home.join(".local/bin/dev").is_file());
    let removed = cli(&state, &home, &["profile", "alias", "dev", "--remove"]);
    assert!(out(&removed).contains("Removed alias 'dev'"));
}

#[cfg(unix)]
#[test]
fn clone_all_filters_history_and_strips_oauth_grants() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("config.yaml"), "model:\n  default: m\n").unwrap();
    std::fs::write(state.join("gateway.pid"), "1").unwrap();
    std::fs::write(state.join("config.yaml.bak"), "x").unwrap();
    std::fs::create_dir_all(state.join("logs")).unwrap();
    std::fs::write(state.join("logs/a.log"), "l").unwrap();
    std::fs::write(
        state.join("auth.json"),
        r#"{"credential_pool":{"anthropic":[{"auth_type":"oauth","refresh_token":"r"}]}}"#,
    )
    .unwrap();
    std::os::unix::fs::symlink("config.yaml", state.join("cfg-link")).unwrap();
    let made = cli(
        &state,
        &home,
        &["profile", "create", "c", "--clone-all", "--no-alias"],
    );
    assert!(made.status.success(), "{}", out(&made));
    let c = state.join("profiles/c");
    assert!(c.join("logs/a.log").is_file() && c.join("config.yaml.bak").is_file());
    assert!(!c.join("gateway.pid").exists() && !c.join("profiles").exists());
    assert!(
        std::fs::symlink_metadata(c.join("cfg-link"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        !std::fs::read_to_string(c.join("auth.json"))
            .unwrap()
            .contains("refresh_token")
    );
    let refused = cli(
        &state,
        &home,
        &["profile", "create", "d", "--clone", "--no-skills"],
    );
    assert!(!refused.status.success());
    assert!(out(&refused).contains("mutually exclusive"));
}

#[test]
fn skin_set_rejects_escaping_names_and_forks_builtins() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("config.yaml"), "model:\n  default: m\n").unwrap();
    let bad = cli(
        &state,
        &home,
        &[
            "skin",
            "set",
            "ui_tool",
            "#112233",
            "--skin",
            "../../escape",
        ],
    );
    assert!(!bad.status.success());
    assert!(!temp.path().join("escape-custom.yaml").exists());
    let ok = cli(
        &state,
        &home,
        &["skin", "set", "ui_tool", "#112233", "--skin", "mono"],
    );
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(state.join("skins/mono-custom.yaml").is_file());
    let list = out(&cli(&state, &home, &["skin", "list"]));
    assert!(list.contains("* mono-custom"), "{list}");
    assert!(
        cli(&state, &home, &["skin", "use", "default"])
            .status
            .success()
    );
}
