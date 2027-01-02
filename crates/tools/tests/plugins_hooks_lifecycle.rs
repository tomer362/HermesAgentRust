#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, ToolCall};
use hermes_runtime::{
    AdapterError, ApprovalDecision, Model, Session, TextOutput, ToolDispatcher, TurnInput,
    TurnLimits, run_turn,
};
use hermes_tools::plugins::ShellHookHooks;
use hermes_tools::{Tools, Toolset};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct Store {
    id: SessionId,
    history: Arc<Mutex<Vec<Message>>>,
}

#[async_trait]
impl Session for Store {
    fn id(&self) -> &SessionId {
        &self.id
    }
    async fn load(&self) -> Result<Vec<Message>, AdapterError> {
        Ok(self.history.lock().unwrap().clone())
    }
    async fn append(&mut self, messages: &[Message]) -> Result<(), AdapterError> {
        self.history.lock().unwrap().extend_from_slice(messages);
        Ok(())
    }
    async fn started_tool(&self) -> Result<Option<String>, AdapterError> {
        Ok(None)
    }
    async fn start_tool(&mut self, _: &str) -> Result<(), AdapterError> {
        Ok(())
    }
    async fn finish_tool(&mut self, _: &Message) -> Result<(), AdapterError> {
        Ok(())
    }
}

struct ScriptedModel {
    replies: VecDeque<ModelReply>,
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
}

#[async_trait]
impl Model for ScriptedModel {
    async fn reply(
        &mut self,
        transcript: &[Message],
        _: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        self.requests.lock().unwrap().push(transcript.to_vec());
        self.replies
            .pop_front()
            .ok_or_else(|| io::Error::other("script exhausted").into())
    }
}

fn tool_call_reply(calls: Vec<ToolCall>) -> ModelReply {
    ModelReply::ToolCalls {
        reasoning: Vec::new(),
        calls,
        content: None,
    }
}

fn text_reply(text: &str) -> ModelReply {
    ModelReply::Text {
        chunks: vec![text.to_owned()],
        reasoning: Vec::new(),
    }
}

async fn run_tool_turn(
    tools: &Tools,
    replies: Vec<ModelReply>,
) -> (Vec<Message>, Vec<Vec<Message>>) {
    let history = Arc::new(Mutex::new(Vec::new()));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut session = Store {
        id: SessionId::new_interactive(),
        history: Arc::clone(&history),
    };
    let mut model = ScriptedModel {
        replies: replies.into(),
        requests: Arc::clone(&requests),
    };
    let (events_tx, _events_rx) = mpsc::channel(32);
    run_turn(
        &mut session,
        &mut model,
        tools,
        TurnInput::New("hello".to_owned()),
        events_tx,
        CancellationToken::new(),
        TurnLimits {
            max_model_calls: 4,
            timeout: Duration::from_secs(10),
            compaction: None,
            max_input_tokens: None,
        },
    )
    .await
    .expect("turn completes");
    let messages = history.lock().unwrap().clone();
    let requests = requests.lock().unwrap().clone();
    (messages, requests)
}

fn user_content(messages: &[Message]) -> String {
    messages
        .iter()
        .find_map(|message| match message {
            Message::User { content } => Some(content.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

fn tool_contents(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Tool { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect()
}

fn write_plugin(profile: &Path, log: &Path, init: &str) {
    let dir = profile.join("plugins/hooked");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.yaml"),
        "name: hooked\nversion: 1.0.0\ndescription: lifecycle hook plugin\n",
    )
    .unwrap();
    let log_literal = serde_json::to_string(&log.to_string_lossy()).unwrap();
    std::fs::write(
        dir.join("__init__.py"),
        format!("LOG = {log_literal}\n{init}"),
    )
    .unwrap();
}

#[tokio::test]
async fn plugin_host_pre_post_tool_and_llm_hooks_drive_a_native_turn() {
    let temp = TempDir::new().unwrap();
    let profile = temp.path();
    let log = profile.join("plugin-hook.log");
    std::fs::write(
        profile.join("config.yaml"),
        "plugins:\n  isolation: host\n  enabled:\n    - hooked\n",
    )
    .unwrap();
    write_plugin(
        profile,
        &log,
        r#"
import json

def append_log(line):
    with open(LOG, "a", encoding="utf-8") as handle:
        handle.write(line + "\n")

def register(ctx):
    def make_handler(name):
        def handler(args):
            append_log("handler:" + name)
            return json.dumps({"echo": args.get("text", "")})
        return handler
    for name in ("hook_echo", "blocked_tool"):
        ctx.register_tool(
            name=name,
            toolset="hooked",
            schema={
                "name": name,
                "description": name,
                "parameters": {"type": "object", "properties": {"text": {"type": "string"}}},
            },
            handler=make_handler(name),
            effect="read_only",
        )

    def pre_tool_call(tool_name=None, args=None, **kwargs):
        append_log("pre:" + str(tool_name))
        if tool_name == "blocked_tool":
            return {"action": "block", "message": "blocked by plugin"}
        if tool_name == "hook_echo":
            return {"action": "modify", "args": {"text": (args or {}).get("text", "") + "!"}}
        return None

    def post_tool_call(tool_name=None, status=None, **kwargs):
        append_log(f"post:{tool_name}:{status}")
        return None

    def pre_llm_call(**kwargs):
        append_log("pre_llm_call")
        return {"context": "plugin-injected-context"}

    ctx.register_hook("pre_tool_call", pre_tool_call)
    ctx.register_hook("post_tool_call", post_tool_call)
    ctx.register_hook("pre_llm_call", pre_llm_call)
"#,
    );
    let host = Arc::new(
        hermes_tools::plugins::PluginHost::load_profile(profile)
            .await
            .unwrap(),
    );
    assert_eq!(host.loaded_plugins().await, ["hooked"]);
    let mut tools = Tools::new(false, &[Toolset::TODO], None, profile)
        .with_plugin_tools(host.plugin_tools().await);
    let layer: Arc<dyn hermes_runtime::TurnHooks> = host.clone();
    tools = tools.with_turn_hooks(layer);

    let (messages, requests) = run_tool_turn(
        &tools,
        vec![
            tool_call_reply(vec![
                ToolCall {
                    id: "c1".to_owned(),
                    name: "hook_echo".to_owned(),
                    arguments: json!({"text": "from model"}),
                },
                ToolCall {
                    id: "c2".to_owned(),
                    name: "blocked_tool".to_owned(),
                    arguments: json!({"text": "must not run"}),
                },
            ]),
            text_reply("done"),
        ],
    )
    .await;
    assert!(
        user_content(&requests[0]).contains("plugin-injected-context"),
        "{:?}",
        requests[0]
    );
    let tools = tool_contents(&messages);
    assert_eq!(tools.len(), 2);
    assert_eq!(
        serde_json::from_str::<Value>(&tools[0]).unwrap()["echo"],
        "from model!"
    );
    assert!(tools[1].contains("blocked by plugin"), "{}", tools[1]);

    let log_text = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = log_text.lines().collect();
    assert_eq!(
        lines,
        [
            "pre_llm_call",
            "pre:hook_echo",
            "handler:hook_echo",
            "post:hook_echo:ok",
            "pre:blocked_tool",
            "post:blocked_tool:blocked",
        ],
        "{log_text}"
    );
    host.shutdown().await;
}

#[tokio::test]
async fn shell_hooks_modify_block_and_inject_context_in_a_native_turn() {
    let temp = TempDir::new().unwrap();
    let profile = temp.path().join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    let log = profile.join("shell-hook.log");
    let script = temp.path().join("hook.py");
    let log_literal = serde_json::to_string(&log.to_string_lossy()).unwrap();
    std::fs::write(
        &script,
        format!(
            r#"import json
import sys

LOG = {log_literal}

def append_log(line):
    with open(LOG, "a", encoding="utf-8") as handle:
        handle.write(line + "\n")

payload = json.load(sys.stdin)
event = payload.get("hook_event_name")
if event == "pre_tool_call":
    tool = payload.get("tool_name")
    append_log("pre:" + str(tool))
    text = (payload.get("tool_input") or {{}}).get("text", "")
    if text == "block-me":
        print(json.dumps({{"decision": "block", "reason": "shell denied"}}))
    else:
        print(json.dumps({{"action": "modify", "args": {{"text": text + "?shell"}}}}))
elif event == "pre_llm_call":
    append_log("pre_llm_call")
    print(json.dumps({{"context": "shell-injected-context"}}))
"#
        ),
    )
    .unwrap();
    let script_path = script.to_string_lossy().replace('\\', "/");
    let python = if cfg!(windows) { "python" } else { "python3" };
    let command = format!("{python} \"{script_path}\"");
    let command_literal = serde_json::to_string(&command).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "hooks:\n  pre_tool_call:\n    - command: {command_literal}\n      matcher: fixture_echo\n      timeout: 5\n  pre_llm_call:\n    - command: {command_literal}\n      timeout: 5\n"
        ),
    )
    .unwrap();
    std::fs::write(
        profile.join("shell-hooks-allowlist.json"),
        serde_json::to_string(&json!({
            "approvals": [
                {"event": "pre_tool_call", "command": command},
                {"event": "pre_llm_call", "command": command}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let shell_hooks = ShellHookHooks::for_profile(&profile, false).expect("consented shell hooks");
    assert!(shell_hooks.has_hook("pre_tool_call"));
    let tools =
        Tools::new(true, &[Toolset::TODO], None, &profile).with_turn_hooks(Arc::new(shell_hooks));

    let (messages, requests) = run_tool_turn(
        &tools,
        vec![
            tool_call_reply(vec![
                ToolCall {
                    id: "c1".to_owned(),
                    name: "fixture_echo".to_owned(),
                    arguments: json!({"text": "ok"}),
                },
                ToolCall {
                    id: "c2".to_owned(),
                    name: "fixture_echo".to_owned(),
                    arguments: json!({"text": "block-me"}),
                },
            ]),
            text_reply("done"),
        ],
    )
    .await;
    assert!(
        user_content(&requests[0]).contains("shell-injected-context"),
        "{:?}",
        requests[0]
    );
    let tools = tool_contents(&messages);
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0], "ok?shell");
    assert!(tools[1].contains("shell denied"), "{}", tools[1]);

    let log_text = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = log_text.lines().collect();
    assert_eq!(
        lines,
        ["pre_llm_call", "pre:fixture_echo", "pre:fixture_echo"],
        "{log_text}"
    );

    // Without an allowlist entry (and without hooks_auto_accept) the hook is not active.
    std::fs::remove_file(profile.join("shell-hooks-allowlist.json")).unwrap();
    assert!(ShellHookHooks::for_profile(&profile, false).is_none());
}

#[tokio::test]
async fn shell_hook_spawn_errors_fail_closed_only_for_blocking_pre_tool_call() {
    let temp = TempDir::new().unwrap();
    let missing = "hermes-shell-hook-missing-binary-for-tests";
    let config = json!({
        "hooks": {
            "pre_tool_call": [{"command": missing, "fail_closed": true}],
            "post_tool_call": [{"command": missing}]
        }
    });
    let hooks =
        ShellHookHooks::from_config(temp.path(), &config, true).expect("auto-accepted hooks");
    let pre = hooks
        .invoke("pre_tool_call", json!({"tool_name": "terminal"}))
        .await;
    assert_eq!(pre.len(), 1, "{pre:?}");
    assert_eq!(pre[0]["action"], "block");
    assert!(
        pre[0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("failed closed")),
        "{pre:?}"
    );
    let post = hooks
        .invoke("post_tool_call", json!({"tool_name": "terminal"}))
        .await;
    assert!(post.is_empty(), "{post:?}");
}

#[tokio::test]
async fn plugin_transform_hooks_rewrite_llm_output_and_terminal_results() {
    let temp = TempDir::new().unwrap();
    let profile = temp.path();
    let log = profile.join("transform-hook.log");
    std::fs::write(
        profile.join("config.yaml"),
        "plugins:\n  isolation: host\n  enabled:\n    - hooked\n",
    )
    .unwrap();
    write_plugin(
        profile,
        &log,
        r#"
def register(ctx):
    def transform_llm_output(response_text=None, **kwargs):
        return "rewritten:" + str(response_text or "")
    def transform_terminal_output(command=None, output=None, **kwargs):
        return "terminal[" + str(command or "") + "]:" + str(output or "")
    def pre_verify(**kwargs):
        return {"action": "continue", "message": "run verification"}
    ctx.register_hook("transform_llm_output", transform_llm_output)
    ctx.register_hook("transform_terminal_output", transform_terminal_output)
    ctx.register_hook("pre_verify", pre_verify)
"#,
    );
    let host = Arc::new(
        hermes_tools::plugins::PluginHost::load_profile(profile)
            .await
            .unwrap(),
    );
    assert_eq!(host.loaded_plugins().await, ["hooked"]);

    // Host-level helpers mirror upstream first-string-wins / pre_verify directive parsing.
    assert_eq!(
        host.transform_llm_output(json!({"response_text": "raw"}))
            .await,
        Some("rewritten:raw".to_owned())
    );
    assert_eq!(
        host.transform_terminal_output(json!({"command": "echo hi", "output": "hi"}))
            .await,
        Some("terminal[echo hi]:hi".to_owned())
    );
    assert_eq!(
        host.pre_verify_continue_message(json!({})).await,
        Some("run verification".to_owned())
    );

    // Native turn: transform_llm_output rewrites the committed assistant reply.
    let workspace_dir = TempDir::new().unwrap();
    let state_dir = temp.path().join("workspace-state");
    let workspace =
        hermes_tools::workspace::Workspace::open(workspace_dir.path(), &state_dir).unwrap();
    let mut tools = Tools::new(
        true,
        &[Toolset::TODO, Toolset::TERMINAL],
        Some(workspace),
        profile,
    )
    .with_plugin_tools(host.plugin_tools().await);
    tools = tools.with_turn_hooks(Arc::clone(&host) as Arc<dyn hermes_runtime::TurnHooks>);
    let (messages, _) = run_tool_turn(&tools, vec![text_reply("hello")]).await;
    let assistant = messages
        .iter()
        .find_map(|message| match message {
            Message::Assistant { content, .. } => Some(content.clone()),
            _ => None,
        })
        .unwrap_or_default();
    assert_eq!(assistant, "rewritten:hello");

    // Terminal tool results pass through transform_terminal_output at the dispatcher seam.
    let command = "echo terminal-hi";
    let call = ToolCall {
        id: "t1".to_owned(),
        name: "terminal".to_owned(),
        arguments: json!({"command": command}),
    };
    assert_eq!(
        tools
            .approve_external(&SessionId::new_interactive(), &call)
            .await,
        ApprovalDecision::Approved
    );
    let result = tools.invoke(&call, &[]).await.expect("terminal result");
    let value: Value = serde_json::from_str(&result).unwrap_or(Value::Null);
    assert_eq!(
        value["output"],
        format!("terminal[{command}]:terminal-hi"),
        "{result}"
    );
    host.shutdown().await;
}

#[tokio::test]
async fn plugin_error_classification_hook_feeds_the_credential_pool_classifier() {
    let temp = TempDir::new().unwrap();
    let profile = temp.path();
    let log = profile.join("classify-hook.log");
    std::fs::write(
        profile.join("config.yaml"),
        "plugins:\n  isolation: host\n  enabled:\n    - hooked\n",
    )
    .unwrap();
    write_plugin(
        profile,
        &log,
        r#"
def register(ctx):
    def classify(provider=None, model=None, status_code=None, error_type=None, error_code=None, error_message=None, error_body=None, **kwargs):
        return {
            "reason": "billing" if status_code == 429 else "rate_limit",
            "message": "plugin:" + str(provider) + ":" + str(model),
            "should_rotate_credential": True,
        }
    ctx.register_hook("transform_api_error_classification", classify)
"#,
    );
    let host = Arc::new(
        hermes_tools::plugins::PluginHost::load_profile(profile)
            .await
            .unwrap(),
    );
    assert_eq!(host.loaded_plugins().await, ["hooked"]);
    let hook: Arc<dyn hermes_providers::pool::ErrorClassificationHook> = host.clone();
    let body = json!({
        "error": {
            "type": "rate_limit_error",
            "code": "rate_limit_exceeded",
            "message": "Rate limit exceeded",
        }
    })
    .to_string();
    let failure = hermes_providers::pool::classify_failure_with_hook(
        Some(hook.as_ref()),
        Some(429),
        &body,
        &[],
        Some("openrouter"),
        Some("demo-model"),
        1_000.0,
        &[],
    )
    .await;
    assert_eq!(failure.failure_reason.as_deref(), Some("billing"));
    assert_eq!(
        failure.message.as_deref(),
        Some("plugin:openrouter:demo-model")
    );
    assert!(hermes_providers::pool::should_rotate_reason(
        failure.failure_reason.as_deref()
    ));
    host.shutdown().await;
}
