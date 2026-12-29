use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hermes_contracts::{SessionId, TokenUsage, TurnEvent};
use hermes_rpc::RpcServer;
use hermes_rpc::backend::{TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
use hermes_runtime::Session as _;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct HookRunner {
    hooks: Mutex<Vec<(String, Value)>>,
}

impl HookRunner {
    fn calls(&self, name: &str) -> Vec<Value> {
        self.hooks
            .lock()
            .unwrap()
            .iter()
            .filter(|(hook, _)| hook == name)
            .map(|(_, payload)| payload.clone())
            .collect()
    }
}

#[async_trait]
impl TurnRunner for HookRunner {
    async fn run(
        &self,
        _request: TurnRunRequest,
        _events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        Ok(TurnOutcome {
            response: "ok".to_owned(),
            usage: TokenUsage::default(),
            model: "test".to_owned(),
            provider: "test".to_owned(),
            transcript: None,
        })
    }

    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        self.hooks.lock().unwrap().push((name.to_owned(), payload));
        match name {
            "on_session_finalize" => vec![json!({"message": "finalize note"})],
            _ => Vec::new(),
        }
    }
}

async fn request(server: &RpcServer, id: u64, method: &str, params: Value) -> Value {
    let response = server
        .dispatch(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await
        .expect("response");
    assert!(response.get("error").is_none(), "{method}: {response}");
    response["result"].clone()
}

#[tokio::test]
async fn rpc_session_and_command_lifecycle_hooks_fire() {
    let temp = tempfile::tempdir().unwrap();
    let runner = Arc::new(HookRunner::default());
    let server = RpcServer::new(temp.path().to_path_buf(), runner.clone());

    let created = request(
        &server,
        1,
        "session.create",
        json!({"title": "plugin test", "source": "desktop"}),
    )
    .await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();
    let open = runner.calls("on_session_open");
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0]["session_id"], session_id);
    assert_eq!(open[0]["platform"], "desktop");
    assert_eq!(open[0]["reason"], "create");

    let status = request(
        &server,
        2,
        "command.dispatch",
        json!({"name": "status", "arg": "", "session_id": session_id}),
    )
    .await;
    assert_eq!(status["type"], "exec");
    assert!(
        status["output"]
            .as_str()
            .is_some_and(|output| output.contains("Session:"))
    );
    let commands = runner.calls("pre_command");
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert_eq!(commands[0]["surface"], "rpc");
    assert_eq!(commands[0]["command"], "status");
    assert_eq!(commands[0]["alias_used"], "status");
    assert_eq!(commands[0]["platform"], "desktop");
    assert_eq!(commands[0]["session_key"], session_id);

    request(
        &server,
        3,
        "command.dispatch",
        json!({"name": "stop", "arg": "", "session_id": session_id}),
    )
    .await;
    assert_eq!(
        runner.calls("pre_command").len(),
        1,
        "escape-hatch /stop must not fire pre_command"
    );

    let closed = request(
        &server,
        4,
        "session.close",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(closed["closed"], true);
    assert_eq!(closed["messages"], json!(["finalize note"]));
    let finalize = runner.calls("on_session_finalize");
    assert_eq!(finalize.len(), 1, "{finalize:?}");
    assert_eq!(finalize[0]["session_id"], session_id);
    assert_eq!(finalize[0]["platform"], "desktop");
    assert_eq!(finalize[0]["reason"], "session_close");

    let stored_id = SessionId::new_interactive();
    let mut stored =
        hermes_sqlite::SqliteSession::open(temp.path().to_path_buf(), stored_id.clone(), false)
            .await
            .unwrap();
    stored
        .append(&[hermes_contracts::Message::User {
            content: "stored".to_owned(),
        }])
        .await
        .unwrap();
    drop(stored);
    let deleted = request(
        &server,
        5,
        "session.delete",
        json!({"session_id": stored_id.as_str()}),
    )
    .await;
    assert_eq!(deleted["deleted"], stored_id.as_str());
    let delete_hooks = runner.calls("on_session_delete");
    assert_eq!(delete_hooks.len(), 1, "{delete_hooks:?}");
    assert_eq!(delete_hooks[0]["session_id"], stored_id.as_str());
    assert_eq!(delete_hooks[0]["reason"], "delete");
    assert_eq!(delete_hooks[0]["profile"], "default");
}

#[tokio::test]
async fn profile_backend_composes_plugin_then_shell_hooks_and_honors_accept_hooks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("profiles").join("coder");
    std::fs::create_dir_all(&root).unwrap();
    let script = temp.path().join("hook.py");
    let log = root.join("shell.log");
    let log_literal = serde_json::to_string(&log.to_string_lossy()).unwrap();
    std::fs::write(
        &script,
        format!(
            "import json, sys\nopen({log_literal}, 'a').write('called\\n')\njson.load(sys.stdin)\nprint(json.dumps({{\"context\": \"shell-context\"}}))\n"
        ),
    )
    .unwrap();
    let script_path = script.to_string_lossy().replace('\\', "/");
    let python = if cfg!(windows) { "python" } else { "python3" };
    let command = format!("{python} \"{script_path}\"");
    let command_literal = serde_json::to_string(&command).unwrap();
    std::fs::write(
        root.join("config.yaml"),
        format!(
            "plugins:\n  isolation: host\n  enabled: [rpc-hook]\nhooks:\n  pre_llm_call:\n    - command: {command_literal}\n      timeout: 5\n"
        ),
    )
    .unwrap();
    let allowlist = root.join("shell-hooks-allowlist.json");
    std::fs::write(
        &allowlist,
        serde_json::to_string(&json!({
            "approvals": [{"event": "pre_llm_call", "command": command}]
        }))
        .unwrap(),
    )
    .unwrap();
    let plugin = root.join("plugins/rpc-hook");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.yaml"),
        "name: rpc-hook\nversion: 1.0.0\ndescription: RPC hook plugin\n",
    )
    .unwrap();
    std::fs::write(
        plugin.join("__init__.py"),
        "def register(ctx):\n    ctx.register_hook('pre_llm_call', lambda **kwargs: {'context': 'plugin-context'})\n",
    )
    .unwrap();

    let backend = hermes_rpc::backend::ProfileBackend::new(root.clone());
    let results = TurnRunner::invoke_hook(&backend, "pre_llm_call", json!({})).await;
    assert_eq!(
        results,
        vec![
            json!({"context": "plugin-context"}),
            json!({"context": "shell-context"})
        ]
    );
    assert!(std::fs::read_to_string(&log).unwrap().contains("called"));
    backend.hook_runtime().await.shutdown().await;

    std::fs::remove_file(&allowlist).unwrap();
    let unconsented = hermes_rpc::backend::ProfileBackend::new(root.clone());
    let results = TurnRunner::invoke_hook(&unconsented, "pre_llm_call", json!({})).await;
    assert_eq!(results, vec![json!({"context": "plugin-context"})]);
    unconsented.hook_runtime().await.shutdown().await;

    let accepted = hermes_rpc::backend::ProfileBackend::new(root).with_accept_hooks(true);
    let results = TurnRunner::invoke_hook(&accepted, "pre_llm_call", json!({})).await;
    assert_eq!(
        results,
        vec![
            json!({"context": "plugin-context"}),
            json!({"context": "shell-context"})
        ]
    );
    accepted.hook_runtime().await.shutdown().await;
}
