#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
#[cfg(unix)]
use hermes_contracts::{SessionId, ToolCall};
use hermes_exec::{CellOutcome, CellStatus, CodeExecutionBackend, CodeRequest};
use hermes_runtime::TurnHooks;
use hermes_tools::execute_code::ExecuteCode;
#[cfg(unix)]
use hermes_tools::terminal::Terminal;
#[cfg(unix)]
use hermes_tools::write_file::ApprovalContext;
use serde_json::{Value, json};
use tempfile::TempDir;

#[derive(Default)]
struct SessionEnvHooks {
    names: Mutex<BTreeSet<String>>,
    values: Mutex<BTreeMap<String, Option<String>>>,
}

impl SessionEnvHooks {
    fn set(&self, name: &str, value: Option<&str>) {
        self.names.lock().unwrap().insert(name.to_owned());
        self.values
            .lock()
            .unwrap()
            .insert(name.to_owned(), value.map(str::to_owned));
    }
}

#[async_trait]
impl TurnHooks for SessionEnvHooks {
    async fn invoke_hook(&self, _name: &str, _payload: Value) -> Vec<Value> {
        Vec::new()
    }

    async fn resolve_session_env(&self, _session_id: &str) -> BTreeMap<String, Option<String>> {
        self.values.lock().unwrap().clone()
    }

    async fn session_env_names(&self) -> BTreeSet<String> {
        self.names.lock().unwrap().clone()
    }
}

fn setup() -> (TempDir, PathBuf, PathBuf) {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    let profile = temp.path().join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    (temp, workspace, profile)
}

#[cfg(unix)]
async fn run_terminal(terminal: &Terminal, session: &SessionId, id: &str, command: &str) -> Value {
    let call = ToolCall {
        id: id.to_owned(),
        name: "terminal".to_owned(),
        arguments: json!({"command": command}),
    };
    terminal
        .approve(session, &call, ApprovalContext::SingleQuery, None)
        .await;
    serde_json::from_str(&terminal.invoke(&call).await).unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_injects_session_env_unset_and_excludes_it_from_snapshots() {
    let (_temp, workspace, profile) = setup();
    let mut terminal = Terminal::new(workspace.clone(), profile.clone());
    terminal.use_session_yolo(Arc::new(AtomicBool::new(true)));
    terminal.use_session_scope("sess-a");
    let hooks = Arc::new(SessionEnvHooks::default());
    hooks.set("PANE_ID", Some("pane-a"));
    hooks.set("SESSION_EMPTY", None);
    let hooks_dyn: Arc<dyn TurnHooks> = hooks.clone();
    terminal.use_session_hooks(hooks_dyn);

    let session = SessionId::try_from("sess-a".to_owned()).unwrap();
    let first = run_terminal(
        &terminal,
        &session,
        "env-1",
        "printf '%s:%s' \"$PANE_ID\" \"${SESSION_EMPTY-unset}\"",
    )
    .await;
    assert_eq!(first["exit_code"], 0, "{first}");
    assert_eq!(first["output"], "pane-a:unset", "{first}");

    // Resolution happens at each spawn, and the shell snapshot excludes plugin session env
    // (otherwise the first command's value would be restored and shadow the new one).
    hooks.set("PANE_ID", Some("pane-b"));
    let second = run_terminal(
        &terminal,
        &session,
        "env-2",
        "printf '%s:%s' \"$PANE_ID\" \"${SESSION_EMPTY-unset}\"",
    )
    .await;
    assert_eq!(second["exit_code"], 0, "{second}");
    assert_eq!(second["output"], "pane-b:unset", "{second}");
}

type CapturedRequest = (String, BTreeMap<String, String>, BTreeSet<String>);

struct RecordingBackend {
    captured: Mutex<Option<CapturedRequest>>,
}

#[async_trait]
impl CodeExecutionBackend for RecordingBackend {
    fn name(&self) -> &'static str {
        "recording"
    }

    async fn execute(&self, request: CodeRequest<'_>) -> Result<CellOutcome, String> {
        *self.captured.lock().unwrap() = Some((
            request.owner.to_owned(),
            request.env_passthrough.clone(),
            request.env_unset.clone(),
        ));
        Ok(CellOutcome {
            status: CellStatus::Success,
            stdout: "ok\n".to_owned(),
            stderr: String::new(),
            traceback: String::new(),
            error: None,
            exit_code: 0,
            tool_calls_made: 0,
            tool_errors: Vec::new(),
            kernel: None,
            stale_modules: Vec::new(),
            stdout_spill_text: None,
            interrupt_reason: None,
        })
    }

    fn reset_owner(&self, _owner: &str) {}
    fn shutdown(&self) {}
}

#[tokio::test]
async fn execute_code_passes_resolved_session_env_and_unset_names() {
    let (_temp, workspace, profile) = setup();
    let backend = Arc::new(RecordingBackend {
        captured: Mutex::new(None),
    });
    let execute = ExecuteCode::with_backend(profile.clone(), workspace, backend.clone());
    execute.scope_owner("sess-exec");
    let hooks = Arc::new(SessionEnvHooks::default());
    hooks.set("PANE_ID", Some("pane-exec"));
    hooks.set("SESSION_EMPTY", None);
    let hooks_dyn: Arc<dyn TurnHooks> = hooks.clone();
    execute.use_session_hooks(hooks_dyn);

    let reply: Value =
        serde_json::from_str(&execute.invoke(&json!({"code": "print('ok')"}), None).await).unwrap();
    assert_eq!(reply["status"], "success", "{reply}");
    let (owner, env, unset) = backend.captured.lock().unwrap().clone().unwrap();
    assert_eq!(owner, "sess-exec");
    assert_eq!(env.get("PANE_ID").map(String::as_str), Some("pane-exec"));
    assert!(!env.contains_key("SESSION_EMPTY"));
    assert!(unset.contains("SESSION_EMPTY"));
}
