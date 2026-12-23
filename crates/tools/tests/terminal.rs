#![forbid(unsafe_code)]
#![cfg(unix)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use hermes_config::terminal_scope::{TerminalScope, reset_terminal_scope, set_terminal_scope};
use hermes_contracts::{SessionId, ToolCall};
use hermes_tools::terminal::{Terminal, request};
use hermes_tools::write_file::ApprovalContext;
use serde_json::{Value, json};

fn terminal(workspace: &std::path::Path, profile: &std::path::Path) -> Terminal {
    let mut terminal = Terminal::new(workspace.to_path_buf(), profile.to_path_buf());
    terminal.use_session_yolo(Arc::new(AtomicBool::new(true)));
    terminal
}

async fn run(terminal: &Terminal, session: &SessionId, id: &str, arguments: Value) -> Value {
    assert!(
        request(&arguments, &terminal.cwd).is_ok(),
        "request rejected: {arguments}"
    );
    let call = ToolCall {
        id: id.to_owned(),
        name: "terminal".to_owned(),
        arguments,
    };
    terminal
        .approve(session, &call, ApprovalContext::SingleQuery, None)
        .await;
    serde_json::from_str(&terminal.invoke(&call).await).unwrap()
}

#[tokio::test]
async fn persistent_shell_keeps_cwd_and_exports_and_echoes_only_changes() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    let sub = workspace.join("sub");
    let other = workspace.join("other");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let terminal = terminal(&workspace, &profile);
    let session = SessionId::try_from("sess-shell".to_owned()).unwrap();

    let changed = run(
        &terminal,
        &session,
        "c1",
        json!({"command": format!("cd {}", sub.display())}),
    )
    .await;
    assert_eq!(changed["exit_code"], 0, "{changed}");
    assert_eq!(
        std::fs::canonicalize(changed["cwd"].as_str().unwrap()).unwrap(),
        sub.canonicalize().unwrap()
    );

    let stable = run(&terminal, &session, "c2", json!({"command": "pwd"})).await;
    assert_eq!(stable["exit_code"], 0, "{stable}");
    assert!(stable.get("cwd").is_none(), "{stable}");
    assert_eq!(
        std::fs::canonicalize(stable["output"].as_str().unwrap().trim()).unwrap(),
        sub.canonicalize().unwrap()
    );

    let exported = run(
        &terminal,
        &session,
        "c3",
        json!({"command": "export HERMES_TEST_EXPORT=kept"}),
    )
    .await;
    assert_eq!(exported["exit_code"], 0, "{exported}");
    let seen = run(
        &terminal,
        &session,
        "c4",
        json!({"command": "printf '%s' \"$HERMES_TEST_EXPORT\""}),
    )
    .await;
    assert_eq!(seen["output"], "kept", "{seen}");

    // A per-command workdir neither echoes nor moves the durable session cwd.
    let transient = run(
        &terminal,
        &session,
        "c5",
        json!({"command": "pwd", "workdir": other.to_string_lossy()}),
    )
    .await;
    assert_eq!(transient["exit_code"], 0, "{transient}");
    assert!(transient.get("cwd").is_none(), "{transient}");
    assert_eq!(
        std::fs::canonicalize(transient["output"].as_str().unwrap().trim()).unwrap(),
        other.canonicalize().unwrap()
    );
    let still_sub = run(&terminal, &session, "c6", json!({"command": "pwd"})).await;
    assert_eq!(
        std::fs::canonicalize(still_sub["output"].as_str().unwrap().trim()).unwrap(),
        sub.canonicalize().unwrap()
    );

    // Failed cd keeps the old cwd and emits no cwd echo.
    let failed = run(
        &terminal,
        &session,
        "c7",
        json!({"command": "cd /nonexistent_dir_zzz_42"}),
    )
    .await;
    assert_ne!(failed["exit_code"], 0);
    assert!(failed.get("cwd").is_none(), "{failed}");
}

#[tokio::test]
async fn persistent_shell_can_disable_env_carry_over_while_keeping_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    let sub = workspace.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "terminal:\n  local_persistent: false\n",
    )
    .unwrap();
    let terminal = terminal(&workspace, &profile);
    let session = SessionId::try_from("sess-nopersist".to_owned()).unwrap();
    let changed = run(
        &terminal,
        &session,
        "n1",
        json!({"command": format!("cd {}", sub.display())}),
    )
    .await;
    assert_eq!(changed["exit_code"], 0, "{changed}");
    let exported = run(
        &terminal,
        &session,
        "n2",
        json!({"command": "export EPHEMERAL_ONLY=1"}),
    )
    .await;
    assert_eq!(exported["exit_code"], 0);
    let seen = run(
        &terminal,
        &session,
        "n3",
        json!({"command": "printf '%s' \"${EPHEMERAL_ONLY-unset}\""}),
    )
    .await;
    assert_eq!(seen["output"], "unset", "{seen}");
    let pwd = run(&terminal, &session, "n4", json!({"command": "pwd"})).await;
    assert_eq!(
        std::fs::canonicalize(pwd["output"].as_str().unwrap().trim()).unwrap(),
        sub.canonicalize().unwrap()
    );
}

#[tokio::test]
async fn large_foreground_output_spills_redacted_file_and_attaches_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let terminal = terminal(&workspace, &profile);
    let session = SessionId::try_from("sess-spill".to_owned()).unwrap();
    let result = run(
        &terminal,
        &session,
        "s1",
        json!({
            "command": "printf 'Authorization: Bearer abcdef0123456789abcdef\\n'; head -c 260000 /dev/zero | tr '\\0' x"
        }),
    )
    .await;
    assert_eq!(result["exit_code"], 0, "{result}");
    assert!(
        result["output"]
            .as_str()
            .unwrap()
            .contains("OUTPUT TRUNCATED")
    );
    let total = result["output_total_chars"]
        .as_u64()
        .expect("output_total_chars");
    assert!(total > 200_000, "{result}");
    let path = PathBuf::from(result["full_output_path"].as_str().expect("spill path"));
    assert!(path.exists(), "{}", path.display());
    assert!(path.starts_with(profile.join("cache").join("terminal-output")));
    assert!(
        result["truncation_note"]
            .as_str()
            .unwrap()
            .contains("search_files")
    );
    let spilled = std::fs::read_to_string(&path).unwrap();
    assert!(spilled.contains("xxxx"));
    assert!(
        !spilled.contains("abcdef0123456789abcdef"),
        "spill leaked credential"
    );

    let small = run(&terminal, &session, "s2", json!({"command": "echo tiny"})).await;
    assert!(small.get("full_output_path").is_none(), "{small}");
    assert!(small.get("output_total_chars").is_none(), "{small}");
}

#[tokio::test]
async fn refusal_scope_fails_closed_before_running() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let terminal = terminal(&workspace, &profile);
    let session = SessionId::try_from("sess-refusal".to_owned()).unwrap();
    let token = set_terminal_scope(Some(TerminalScope::refusal("broken config")));
    let result = run(
        &terminal,
        &session,
        "r1",
        json!({"command": "echo should-not-run"}),
    )
    .await;
    reset_terminal_scope(token);
    assert!(
        result["error"]
            .as_str()
            .unwrap_or("")
            .contains("terminal policy unavailable"),
        "{result}"
    );
    assert!(
        !result["output"]
            .as_str()
            .unwrap_or("")
            .contains("should-not-run")
    );
}

struct RecordingRunner {
    requests: std::sync::Mutex<Vec<hermes_exec::RemoteRequest>>,
}

#[async_trait::async_trait]
impl hermes_exec::SandboxRunner for RecordingRunner {
    async fn execute(
        &self,
        request: &hermes_exec::RemoteRequest,
    ) -> std::io::Result<hermes_exec::RemoteOutput> {
        self.requests.lock().unwrap().push(request.clone());
        Ok(hermes_exec::RemoteOutput {
            output: "remote-output".to_owned(),
            exit_code: 0,
        })
    }
}

#[tokio::test]
async fn cloud_backend_uses_injected_runner_from_terminal_config() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "terminal:\n  backend: modal\n  modal_mode: direct\n  modal_image: modal/test:1\n",
    )
    .unwrap();
    let runner = Arc::new(RecordingRunner {
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let mut terminal = terminal(&workspace, &profile);
    terminal.use_backend_runner("modal", runner.clone());
    let session = SessionId::try_from("sess-modal".to_owned()).unwrap();
    let result = run(&terminal, &session, "m1", json!({"command": "echo hi"})).await;
    assert_eq!(result["exit_code"], 0, "{result}");
    assert_eq!(result["output"], "remote-output", "{result}");
    let requests = runner.requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "bootstrap + command requests");
    assert!(
        requests[0].command.contains("mktemp"),
        "{}",
        requests[0].command
    );
    assert!(
        requests[1].command.contains("echo hi"),
        "{}",
        requests[1].command
    );
    assert_eq!(requests[1].cwd, "/root");
}

#[tokio::test]
async fn unconfigured_ssh_backend_returns_degraded_requirement_error() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "terminal:\n  backend: ssh\n").unwrap();
    let terminal = terminal(&workspace, &profile);
    let session = SessionId::try_from("sess-ssh".to_owned()).unwrap();
    let result = run(&terminal, &session, "s1", json!({"command": "echo hi"})).await;
    assert_eq!(result["status"], "degraded", "{result}");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("Terminal backend degraded"),
        "{result}"
    );
    assert!(
        result["reason"]
            .as_str()
            .unwrap()
            .contains("SSH host and user are not configured"),
        "{result}"
    );
}
