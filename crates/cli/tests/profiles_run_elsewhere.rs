#![forbid(unsafe_code)]

//! Host refusal surfaces for profiles a plugin runs elsewhere: CLI turn/ACP/send/secrets
//! commands, hook/MCP probes, env-key notes and profile listing annotations.

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(state: &Path, profile: &str, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg(profile)
        .args(arguments)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn seed(state: &Path) -> std::path::PathBuf {
    let ops = state.join("profiles/ops");
    std::fs::create_dir_all(&ops).unwrap();
    std::fs::write(
        ops.join("config.yaml"),
        "model:\n  provider: openrouter\n  default: test-model\n",
    )
    .unwrap();
    std::fs::write(ops.join(".env"), "OPENROUTER_API_KEY=sk-marked-secret\n").unwrap();
    ops
}

fn mark(state: &Path) {
    hermes_config::profiles_run_elsewhere::mark_profile_run_elsewhere(
        state,
        "ops",
        "sandbox-plugin",
    )
    .unwrap();
}

#[test]
fn chat_send_acp_and_secret_source_commands_refuse_marked_profile() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let _ops = seed(&state);
    mark(&state);

    for (args, label) in [
        (vec!["chat", "-q", "hi"], "chat"),
        (vec!["send", "--list"], "send"),
        (vec!["acp"], "acp"),
        (vec!["secrets", "onepassword", "status"], "secrets op"),
        (vec!["secrets", "bitwarden", "sync"], "secrets bw"),
    ] {
        let output = cli(&state, "ops", &args);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{label}: {}",
            stderr(&output)
        );
        let err = stderr(&output);
        assert!(
            err.contains("runs elsewhere") && err.contains("sandbox-plugin"),
            "{label}: {err}"
        );
    }

    // Informational ACP flags still answer on a marked profile.
    let version = cli(&state, "ops", &["acp", "--version"]);
    assert!(version.status.success(), "{}", stderr(&version));
    assert!(stdout(&version).contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn config_status_and_profile_listing_annotate_marked_profile() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let _ops = seed(&state);
    mark(&state);

    let config = cli(&state, "ops", &["config", "show"]);
    assert!(config.status.success(), "{}", stderr(&config));
    let text = stdout(&config);
    assert!(text.contains("runs elsewhere"), "{text}");
    assert!(text.contains("does not read its .env keys"), "{text}");
    assert!(text.contains("(not set)"), "{text}");
    assert!(!text.contains("sk-marked-secret"), "{text}");

    let status = cli(&state, "ops", &["status"]);
    assert!(status.status.success(), "{}", stderr(&status));
    let text = stdout(&status);
    assert!(text.contains("runs elsewhere"), "{text}");
    assert!(text.contains("does not read its .env keys"), "{text}");

    let listed = cli(&state, "ops", &["profile", "list"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let text = stdout(&listed);
    assert!(
        text.contains("ops") && text.contains("[runs elsewhere]"),
        "{text}"
    );

    let shown = cli(&state, "ops", &["profile", "show", "ops"]);
    assert!(shown.status.success(), "{}", stderr(&shown));
    let text = stdout(&shown);
    assert!(text.contains("Runs elsewhere:"), "{text}");
    assert!(text.contains("sandbox-plugin"), "{text}");
}

#[test]
fn hooks_test_and_mcp_commands_do_not_start_marked_profile_commands() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let ops = seed(&state);
    std::fs::write(
        ops.join("config.yaml"),
        "model:\n  provider: openrouter\n  default: test-model\nhooks:\n  on_session_start:\n    - command: echo hook-ran\nmcp_servers:\n  probe:\n    command: echo\n    args: [mcp-ran]\n",
    )
    .unwrap();
    std::fs::write(
        ops.join("shell-hooks-allowlist.json"),
        r#"{"approvals":[{"event":"on_session_start","command":"echo hook-ran"}]}"#,
    )
    .unwrap();
    mark(&state);

    let hooks = cli(&state, "ops", &["hooks", "test", "on_session_start"]);
    assert!(hooks.status.success(), "{}", stderr(&hooks));
    let text = stdout(&hooks);
    assert!(text.contains("runs elsewhere"), "{text}");
    assert!(text.contains("sandbox-plugin"), "{text}");
    assert!(!text.contains("stdout:"), "{text}");
    assert!(!text.contains("exit="), "{text}");

    let before = std::fs::read(ops.join("config.yaml")).unwrap();
    let tested = cli(&state, "ops", &["mcp", "test", "probe"]);
    assert_eq!(tested.status.code(), Some(1));
    let err = stderr(&tested);
    assert!(
        err.contains("runs elsewhere") && err.contains("sandbox-plugin"),
        "{err}"
    );
    assert!(!stdout(&tested).contains("Testing 'probe'"));

    let added = cli(&state, "ops", &["mcp", "add", "other", "--command", "echo"]);
    assert_eq!(added.status.code(), Some(1));
    let err = stderr(&added);
    assert!(err.contains("runs elsewhere"), "{err}");
    assert_eq!(std::fs::read(ops.join("config.yaml")).unwrap(), before);
}
