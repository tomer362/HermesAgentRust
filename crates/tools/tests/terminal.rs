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

#[tokio::test]
async fn async_enabled_background_reports_notify_heartbeat_and_watch_fields() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let terminal = terminal(&workspace, &profile);
    terminal.registry().set_async_notifications(true);
    let session = SessionId::try_from("sess-notify".to_owned()).unwrap();
    let result = run(
        &terminal,
        &session,
        "b1",
        json!({"command": "sleep 30", "background": true, "notify": true, "heartbeat": 5}),
    )
    .await;
    assert_eq!(result["notify_on_complete"], true, "{result}");
    assert_eq!(result["heartbeat_seconds"], 60, "{result}");
    assert!(result.get("notify_unsupported").is_none(), "{result}");
    let id = result["session_id"].as_str().unwrap().to_owned();
    let killed = terminal.registry().kill(&id).await;
    assert_eq!(killed["status"], "killed", "{killed}");

    let watched = run(
        &terminal,
        &session,
        "b2",
        json!({"command": "sleep 30", "background": true, "notify": ["READY"]}),
    )
    .await;
    assert_eq!(watched["watch_patterns"], json!(["READY"]), "{watched}");
    assert!(watched.get("notify_unsupported").is_none(), "{watched}");
    let id = watched["session_id"].as_str().unwrap().to_owned();
    let killed = terminal.registry().kill(&id).await;
    assert_eq!(killed["status"], "killed", "{killed}");
}

struct CwdMarkerRunner {
    requests: std::sync::Mutex<Vec<hermes_exec::RemoteRequest>>,
}

fn cwd_marker(command: &str) -> Option<String> {
    const PREFIX: &str = "__HERMES_CWD_";
    let start = command.find(PREFIX)?;
    let tail = &command[start..];
    let closing = tail[PREFIX.len()..].find("__")?;
    Some(tail[..PREFIX.len() + closing + 2].to_owned())
}

#[async_trait::async_trait]
impl hermes_exec::SandboxRunner for CwdMarkerRunner {
    async fn execute(
        &self,
        request: &hermes_exec::RemoteRequest,
    ) -> std::io::Result<hermes_exec::RemoteOutput> {
        self.requests.lock().unwrap().push(request.clone());
        let cwd = if request.command.contains("echo one") || request.command.contains("echo two") {
            "/root/sub"
        } else {
            "/root"
        };
        let output = match cwd_marker(&request.command) {
            Some(marker) => format!("remote-out\n\n{marker}{cwd}{marker}\n"),
            None => "remote-out".to_owned(),
        };
        Ok(hermes_exec::RemoteOutput {
            output,
            exit_code: 0,
        })
    }
}

#[tokio::test]
async fn remote_observed_cwd_writeback_feeds_the_next_turn() {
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
    let runner = Arc::new(CwdMarkerRunner {
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let mut first_terminal = terminal(&workspace, &profile);
    first_terminal.use_backend_runner("modal", runner.clone());
    first_terminal.use_session_scope("sess-remote");
    let session = SessionId::try_from("sess-remote".to_owned()).unwrap();
    let first = run(
        &first_terminal,
        &session,
        "r1",
        json!({"command": "echo one"}),
    )
    .await;
    assert_eq!(first["exit_code"], 0, "{first}");
    assert_eq!(first["cwd"], "/root/sub", "{first}");
    assert_eq!(first["output"], "remote-out", "{first}");

    // A fresh tool set for the same session resumes from the recorded remote cwd.
    let mut rebuilt = terminal(&workspace, &profile);
    rebuilt.use_backend_runner("modal", runner.clone());
    rebuilt.use_session_scope("sess-remote");
    let before = runner.requests.lock().unwrap().len();
    let second = run(&rebuilt, &session, "r2", json!({"command": "echo two"})).await;
    assert_eq!(second["exit_code"], 0, "{second}");
    assert!(second.get("cwd").is_none(), "{second}");
    let requests = runner.requests.lock().unwrap();
    let command_request = requests[before..]
        .iter()
        .find(|request| request.command.contains("echo two"))
        .expect("second command request");
    assert_eq!(command_request.cwd, "/root/sub");
}

#[tokio::test]
async fn background_completion_writes_a_receipt_retrievable_by_a_fresh_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let first = terminal(&workspace, &profile);
    let session = SessionId::try_from("sess-receipt".to_owned()).unwrap();
    first.use_session_scope("sess-receipt");
    let started = run(
        &first,
        &session,
        "receipt-start",
        json!({"command": "echo RECEIPT_OK", "background": true}),
    )
    .await;
    assert_eq!(started["exit_code"], 0, "{started}");
    let id = started["session_id"].as_str().unwrap().to_owned();
    let waited = first.registry().wait(&id, Some(5)).await;
    assert_eq!(waited["status"], "exited", "{waited}");
    let receipt = profile
        .join("logs")
        .join("process-results")
        .join(format!("{id}.json"));
    assert!(receipt.exists(), "{}", receipt.display());
    drop(first);

    let rebuilt = terminal(&workspace, &profile);
    rebuilt.use_session_scope("sess-receipt");
    let polled = rebuilt.registry().poll(&id);
    assert_eq!(polled["status"], "exited", "{polled}");
    assert_eq!(polled["exit_code"], 0, "{polled}");
    let log = rebuilt.registry().read_log(&id, None, 50);
    assert!(
        log["output"].as_str().unwrap().contains("RECEIPT_OK"),
        "{log}"
    );
    // Receipts are read-only snapshots: no completion notice replays on restore.
    assert!(
        rebuilt
            .registry()
            .drain_notifications("sess-receipt", false)
            .is_empty()
    );
}

#[tokio::test]
async fn local_shell_init_files_are_sourced_into_the_session_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let init = dir.path().join("init.sh");
    std::fs::write(
        &init,
        "export HERMES_INIT_PROBE=from-init\nexport PATH=\"/opt/hermes-init-probe/bin:$PATH\"\n",
    )
    .unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "terminal:\n  auto_source_bashrc: false\n  shell_init_files:\n    - '{}'\n",
            init.display()
        ),
    )
    .unwrap();
    let terminal = terminal(&workspace, &profile);
    let session = SessionId::try_from("sess-init".to_owned()).unwrap();
    let result = run(
        &terminal,
        &session,
        "i1",
        json!({"command": "printf '%s|%s' \"$HERMES_INIT_PROBE\" \"$PATH\""}),
    )
    .await;
    assert_eq!(result["exit_code"], 0, "{result}");
    let output = result["output"].as_str().unwrap();
    assert!(output.starts_with("from-init|"), "{output}");
    assert!(output.contains("/opt/hermes-init-probe/bin"), "{output}");
}

#[tokio::test]
async fn pipeline_status_is_surfaced_only_for_multi_segment_pipelines() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let terminal = terminal(&workspace, &profile);
    let session = SessionId::try_from("sess-pipeline".to_owned()).unwrap();
    let piped = run(
        &terminal,
        &session,
        "p1",
        json!({"command": "false | true"}),
    )
    .await;
    assert_eq!(piped["exit_code"], 0, "{piped}");
    assert_eq!(piped["pipeline_status"], json!([1, 0]), "{piped}");
    let single = run(&terminal, &session, "p2", json!({"command": "false"})).await;
    assert_eq!(single["exit_code"], 1, "{single}");
    assert!(single.get("pipeline_status").is_none(), "{single}");
}

#[tokio::test]
async fn sandbox_backend_spills_redacted_overflow_output() {
    struct BigRunner;
    #[async_trait::async_trait]
    impl hermes_exec::SandboxRunner for BigRunner {
        async fn execute(
            &self,
            _request: &hermes_exec::RemoteRequest,
        ) -> std::io::Result<hermes_exec::RemoteOutput> {
            let mut output = String::from("Authorization: Bearer abcdef0123456789abcdef\n");
            output.push_str(&"x".repeat(260_000));
            Ok(hermes_exec::RemoteOutput {
                output,
                exit_code: 0,
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "terminal:\n  backend: modal\n  modal_mode: direct\n",
    )
    .unwrap();
    let mut terminal = terminal(&workspace, &profile);
    terminal.use_backend_runner("modal", Arc::new(BigRunner));
    let session = SessionId::try_from("sess-sandbox-spill".to_owned()).unwrap();
    let result = run(&terminal, &session, "sp1", json!({"command": "echo big"})).await;
    assert_eq!(result["exit_code"], 0, "{result}");
    assert!(
        result["output"]
            .as_str()
            .unwrap()
            .contains("OUTPUT TRUNCATED"),
        "{result}"
    );
    let path = PathBuf::from(result["full_output_path"].as_str().expect("spill path"));
    assert!(path.exists(), "{}", path.display());
    assert!(path.starts_with(profile.join("cache").join("terminal-output")));
    let spilled = std::fs::read_to_string(&path).unwrap();
    assert!(spilled.contains("xxxx"));
    assert!(
        !spilled.contains("abcdef0123456789abcdef"),
        "sandbox spill leaked credential"
    );
}

#[tokio::test]
async fn shell_secret_handoff_keeps_secrets_out_of_snapshot_but_working() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join(".env"),
        "ODD_CUSTOM_NAME=SYNTH-dotenv-custom\n",
    )
    .unwrap();
    let terminal = terminal(&workspace, &profile);
    terminal.use_session_scope("sess-secret");
    let session = SessionId::try_from("sess-secret".to_owned()).unwrap();
    let exported = run(
        &terminal,
        &session,
        "sec1",
        json!({"command": "export SECRET_TOKEN='SYNTH-secret' ODD_CUSTOM_NAME=SYNTH-dotenv-custom KEEP_ME=ordinary"}),
    )
    .await;
    assert_eq!(exported["exit_code"], 0, "{exported}");
    let seen = run(
        &terminal,
        &session,
        "sec2",
        json!({"command": "printf '%s|%s|%s' \"$SECRET_TOKEN\" \"$ODD_CUSTOM_NAME\" \"$KEEP_ME\""}),
    )
    .await;
    assert_eq!(
        seen["output"], "SYNTH-secret|SYNTH-dotenv-custom|ordinary",
        "{seen}"
    );
    let snapshot_dir = profile.join("cache").join("terminal").join("shell-state");
    let mut snapshot_text = String::new();
    for entry in std::fs::read_dir(&snapshot_dir).unwrap().flatten() {
        if entry.file_name().to_string_lossy().ends_with(".sh") {
            snapshot_text.push_str(&std::fs::read_to_string(entry.path()).unwrap());
        }
    }
    assert!(!snapshot_text.contains("SYNTH"), "{snapshot_text}");
    assert!(snapshot_text.contains("KEEP_ME"), "{snapshot_text}");
}

#[tokio::test]
async fn durable_shell_snapshot_survives_terminal_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let first = terminal(&workspace, &profile);
    first.use_session_scope("sess-durable");
    let session = SessionId::try_from("sess-durable".to_owned()).unwrap();
    let exported = run(
        &first,
        &session,
        "d1",
        json!({"command": "export DURABLE_EXPORT=kept-across-restart"}),
    )
    .await;
    assert_eq!(exported["exit_code"], 0, "{exported}");
    drop(first);
    let rebuilt = terminal(&workspace, &profile);
    rebuilt.use_session_scope("sess-durable");
    let seen = run(
        &rebuilt,
        &session,
        "d2",
        json!({"command": "printf '%s' \"$DURABLE_EXPORT\""}),
    )
    .await;
    assert_eq!(seen["output"], "kept-across-restart", "{seen}");
}

#[tokio::test]
async fn degraded_mode_fail_returns_error_envelope_instead_of_warn() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "terminal:\n  backend: ssh\n  degraded_mode: fail\n",
    )
    .unwrap();
    let terminal = terminal(&workspace, &profile);
    let session = SessionId::try_from("sess-fail".to_owned()).unwrap();
    let result = run(&terminal, &session, "f1", json!({"command": "echo hi"})).await;
    assert_eq!(result["status"], "error", "{result}");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("Failed to execute command"),
        "{result}"
    );
    assert!(result.get("retry_hint").is_none(), "{result}");
}

#[tokio::test]
async fn durable_session_cwd_is_written_to_disk_and_reloaded() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    let sub = workspace.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let first = terminal(&workspace, &profile);
    first.use_session_scope("sess-cwd-disk");
    let session = SessionId::try_from("sess-cwd-disk".to_owned()).unwrap();
    let changed = run(
        &first,
        &session,
        "d1",
        json!({"command": format!("cd {}", sub.display())}),
    )
    .await;
    assert_eq!(changed["exit_code"], 0, "{changed}");
    let cwd_dir = profile.join("cache").join("terminal").join("session-cwd");
    let records: Vec<PathBuf> = std::fs::read_dir(&cwd_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert_eq!(records.len(), 1, "{records:?}");
    let body = std::fs::read_to_string(&records[0]).unwrap();
    assert!(body.contains("sess-cwd-disk"), "{body}");
    assert!(body.contains(&sub.display().to_string()), "{body}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&records[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let rebuilt = terminal(&workspace, &profile);
    rebuilt.use_session_scope("sess-cwd-disk");
    assert_eq!(
        std::fs::canonicalize(rebuilt.session_cwd()).unwrap(),
        sub.canonicalize().unwrap()
    );
    let other = terminal(&workspace, &profile);
    other.use_session_scope("sess-other");
    assert_eq!(
        std::fs::canonicalize(other.session_cwd()).unwrap(),
        workspace.canonicalize().unwrap()
    );
}

#[test]
fn startup_availability_notice_surfaces_backend_reason_and_hint_text() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "terminal:\n  backend: ssh\n").unwrap();
    let notice = hermes_tools::terminal::startup_availability_notice(&profile).unwrap();
    assert!(notice.contains("Terminal tool disabled"), "{notice}");
    assert!(
        notice.contains("the 'ssh' backend is not usable"),
        "{notice}"
    );
    assert!(
        notice.contains("SSH host and user are not configured"),
        "{notice}"
    );
    assert!(notice.contains("hermes doctor"), "{notice}");
    assert!(notice.contains("hermes setup terminal"), "{notice}");

    std::fs::write(profile.join("config.yaml"), "terminal:\n  backend: local\n").unwrap();
    assert!(hermes_tools::terminal::startup_availability_notice(&profile).is_none());
}

struct ProfileSyncRunner {
    uploads: std::sync::Mutex<Vec<(String, Vec<u8>)>>,
}

#[async_trait::async_trait]
impl hermes_exec::SandboxRunner for ProfileSyncRunner {
    async fn execute(
        &self,
        _request: &hermes_exec::RemoteRequest,
    ) -> std::io::Result<hermes_exec::RemoteOutput> {
        Ok(hermes_exec::RemoteOutput {
            output: "remote-ok".to_owned(),
            exit_code: 0,
        })
    }

    fn remote_home(&self) -> Option<String> {
        Some("/home/agent".to_owned())
    }

    async fn upload_file(
        &self,
        host_path: &std::path::Path,
        remote_path: &str,
    ) -> std::io::Result<()> {
        self.uploads
            .lock()
            .unwrap()
            .push((remote_path.to_owned(), std::fs::read(host_path)?));
        Ok(())
    }
}

#[tokio::test]
async fn cloud_backend_wires_profile_sync_into_injected_runner() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(profile.join("skills/demo")).unwrap();
    std::fs::write(profile.join("skills/demo/SKILL.md"), "# cloud skill").unwrap();
    std::fs::write(profile.join("cred.json"), "secret").unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "terminal:\n  backend: modal\n  modal_mode: direct\n  credential_files: [cred.json]\n",
    )
    .unwrap();
    let runner = Arc::new(ProfileSyncRunner {
        uploads: std::sync::Mutex::new(Vec::new()),
    });
    let mut terminal = terminal(&workspace, &profile);
    terminal.use_backend_runner("modal", runner.clone());
    let session = SessionId::try_from("sess-cloud-sync".to_owned()).unwrap();
    let result = run(&terminal, &session, "sync1", json!({"command": "echo hi"})).await;
    assert_eq!(result["exit_code"], 0, "{result}");
    let uploads = runner.uploads.lock().unwrap();
    assert!(
        uploads.iter().any(|(path, bytes)| {
            path == "/home/agent/.hermes/skills/demo/SKILL.md" && bytes == b"# cloud skill"
        }),
        "{uploads:?}"
    );
    assert!(
        uploads
            .iter()
            .any(|(path, bytes)| path == "/home/agent/.hermes/cred.json" && bytes == b"secret"),
        "{uploads:?}"
    );
}

#[tokio::test]
async fn verification_ledger_records_pipeline_evidence_and_persists_status() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(workspace.join("scripts")).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "agent:\n  verify_on_stop: true\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join("scripts").join("run_tests.sh"),
        "printf 'ok\\n'\n",
    )
    .unwrap();
    // A marker manifest keeps project detection rooted at the workspace.
    std::fs::write(workspace.join("Makefile"), "test:\n\t@true\n").unwrap();
    let terminal = terminal(&workspace, &profile);
    terminal.use_session_scope("sess-verify");
    let session = SessionId::try_from("sess-verify".to_owned()).unwrap();
    let passed = run(
        &terminal,
        &session,
        "v1",
        json!({"command": "sh scripts/run_tests.sh | tail -1"}),
    )
    .await;
    assert_eq!(passed["exit_code"], 0, "{passed}");
    assert_eq!(passed["pipeline_status"], json!([0, 0]), "{passed}");
    assert_eq!(
        passed["verification_evidence"]["status"], "passed",
        "{passed}"
    );
    assert_eq!(
        passed["verification_evidence"]["canonical_command"], "scripts/run_tests.sh",
        "{passed}"
    );
    assert!(profile.join("verification_evidence.db").is_file());
    let status = hermes_sqlite::verification_evidence::verification_status(
        &profile,
        "sess-verify",
        &workspace,
    );
    assert_eq!(status.status, "passed", "{status:?}");
    assert_eq!(
        status.evidence.unwrap()["canonical_command"],
        "scripts/run_tests.sh"
    );

    // Leading verifier failure is attributed from the pipeline's own PIPESTATUS.
    std::fs::write(workspace.join("scripts").join("run_tests.sh"), "exit 3\n").unwrap();
    let failed = run(
        &terminal,
        &session,
        "v2",
        json!({"command": "sh scripts/run_tests.sh | tail -1"}),
    )
    .await;
    assert_eq!(failed["exit_code"], 0, "{failed}");
    assert_eq!(failed["pipeline_status"], json!([3, 0]), "{failed}");
    assert_eq!(
        failed["verification_evidence"]["status"], "failed",
        "{failed}"
    );
}

struct ScriptedRunner {
    responses: std::sync::Mutex<std::collections::VecDeque<(String, i64)>>,
    requests: std::sync::Mutex<Vec<hermes_exec::RemoteRequest>>,
}

impl ScriptedRunner {
    fn new(responses: Vec<(&str, i64)>) -> Self {
        Self {
            responses: std::sync::Mutex::new(
                responses
                    .into_iter()
                    .map(|(output, code)| (output.to_owned(), code))
                    .collect(),
            ),
            requests: std::sync::Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
impl hermes_exec::SandboxRunner for ScriptedRunner {
    async fn execute(
        &self,
        request: &hermes_exec::RemoteRequest,
    ) -> std::io::Result<hermes_exec::RemoteOutput> {
        self.requests.lock().unwrap().push(request.clone());
        let (output, exit_code) = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| (String::new(), 0));
        Ok(hermes_exec::RemoteOutput { output, exit_code })
    }
}

struct QueueSudoPrompt {
    outcomes: std::sync::Mutex<std::collections::VecDeque<hermes_exec::SudoPromptOutcome>>,
    calls: std::sync::Mutex<Vec<String>>,
}

impl QueueSudoPrompt {
    fn new(outcomes: Vec<hermes_exec::SudoPromptOutcome>) -> Self {
        Self {
            outcomes: std::sync::Mutex::new(outcomes.into()),
            calls: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl hermes_exec::SudoPrompt for QueueSudoPrompt {
    fn prompt(&self, command: &str, _timeout_seconds: u64) -> hermes_exec::SudoPromptOutcome {
        self.calls.lock().unwrap().push(command.to_owned());
        self.outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(hermes_exec::SudoPromptOutcome::Skipped)
    }
}

#[tokio::test]
async fn sudo_prompt_cache_reuses_password_and_clears_on_rejected_auth() {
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
    let runner = Arc::new(ScriptedRunner::new(vec![
        ("", 0),
        ("ok", 0),
        ("sudo: 1 incorrect password attempt", 1),
        ("sudo: a password is required", 1),
    ]));
    let prompt = Arc::new(QueueSudoPrompt::new(vec![
        hermes_exec::SudoPromptOutcome::Provided("hunter2".to_owned()),
        hermes_exec::SudoPromptOutcome::Skipped,
    ]));
    let mut terminal = terminal(&workspace, &profile).with_sudo_prompt(prompt.clone());
    terminal.use_backend_runner("modal", runner.clone());
    let session = SessionId::try_from("sess-sudo".to_owned()).unwrap();

    let first = run(&terminal, &session, "sd1", json!({"command": "sudo id"})).await;
    assert_eq!(first["exit_code"], 0, "{first}");
    assert!(first.get("sudo_cache_cleared").is_none(), "{first}");
    let second = run(&terminal, &session, "sd2", json!({"command": "sudo ls"})).await;
    assert_eq!(second["exit_code"], 1, "{second}");
    assert_eq!(second["sudo_cache_cleared"], true, "{second}");
    let third = run(
        &terminal,
        &session,
        "sd3",
        json!({"command": "sudo whoami"}),
    )
    .await;
    assert_eq!(third["exit_code"], 1, "{third}");
    assert!(third.get("sudo_cache_cleared").is_none(), "{third}");

    assert_eq!(
        prompt.calls.lock().unwrap().as_slice(),
        ["sudo id".to_owned(), "sudo whoami".to_owned()]
    );
    let requests = runner.requests.lock().unwrap();
    assert_eq!(requests.len(), 4, "bootstrap + three commands");
    assert!(
        requests[1].stdin_data.as_deref() == Some("hunter2\n"),
        "{:?}",
        requests[1].stdin_data
    );
    assert!(
        requests[2].stdin_data.as_deref() == Some("hunter2\n"),
        "{:?}",
        requests[2].stdin_data
    );
    assert!(!requests[1].command.contains("hunter2"));
    assert!(!requests[2].command.contains("hunter2"));
    assert!(requests[1].command.contains("__hermes_sudo_pw"));
    assert!(requests[3].stdin_data.is_none());
    assert!(requests[3].command.contains("sudo whoami"));
    assert!(!requests[3].command.contains("__hermes_sudo_pw"));
}

#[tokio::test]
async fn configured_sudo_password_wins_over_cache_and_prompt() {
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
    std::fs::write(profile.join(".env"), "SUDO_PASSWORD=env-pw\n").unwrap();
    let runner = Arc::new(ScriptedRunner::new(vec![("", 0), ("ok", 0)]));
    let prompt = Arc::new(QueueSudoPrompt::new(vec![
        hermes_exec::SudoPromptOutcome::Provided("typed-pw".to_owned()),
    ]));
    let mut terminal = terminal(&workspace, &profile).with_sudo_prompt(prompt.clone());
    terminal.use_backend_runner("modal", runner.clone());
    let session = SessionId::try_from("sess-sudo-env".to_owned()).unwrap();
    let result = run(&terminal, &session, "se1", json!({"command": "sudo id"})).await;
    assert_eq!(result["exit_code"], 0, "{result}");
    assert!(prompt.calls.lock().unwrap().is_empty());
    let requests = runner.requests.lock().unwrap();
    assert!(
        requests[1].stdin_data.as_deref() == Some("env-pw\n"),
        "{:?}",
        requests[1].stdin_data
    );
    assert!(!requests[1].command.contains("env-pw"));
}
