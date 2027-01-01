#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_acp::provider_client::{
    AcpChatCompletionRequest, AcpClient, AcpHelpProbe, AcpProcess, AcpProcessSpawner,
    AcpProviderProfile, AcpSpawnSpec, acp_supported_with_probe, clear_acp_probe_cache,
    model_selection_request_with, resolve_child_home, resolve_launch, session_model_ids_with,
    split_shell_words,
};
use serde_json::{Value, json};

/// Serializes tests that share the process-wide ACP probe cache.
static PROBE_CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Behavior {
    Basic,
    LegacyModel,
    MalformedConfig,
    ToolText,
    AuthError,
    ExitEarly,
    Timeout,
    EmptyPrompt,
}

#[derive(Clone, Debug)]
struct TestProfile {
    label: &'static str,
    placeholder: &'static str,
    auth_hint: Option<&'static str>,
    vendor_exit_hook: bool,
}

impl Default for TestProfile {
    fn default() -> Self {
        Self {
            label: "Acme ACP",
            placeholder: "acme-acp",
            auth_hint: Some("Run acme login."),
            vendor_exit_hook: true,
        }
    }
}

impl AcpProviderProfile for TestProfile {
    fn label(&self) -> &str {
        self.label
    }
    fn placeholder_model(&self) -> &str {
        self.placeholder
    }
    fn marker_base_url(&self) -> &str {
        "acp://acme"
    }
    fn auth_required_hint(&self) -> Option<&str> {
        self.auth_hint
    }
    fn model_entry_disabled(&self, entry: &Value) -> bool {
        entry.pointer("/_meta/vendorPolicy").and_then(Value::as_str) == Some("off")
    }
    fn early_exit_error(&self, stderr_text: &str) -> Option<String> {
        (self.vendor_exit_hook && stderr_text.contains("legacy build"))
            .then(|| format!("vendor CLI too old: {}", stderr_text.trim()))
    }
}

struct StaticProbe {
    response: Option<(i32, String)>,
    calls: Arc<AtomicUsize>,
}

impl AcpHelpProbe for StaticProbe {
    fn probe(&self, _command: &str) -> Option<(i32, String)> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.response.clone()
    }
}

#[derive(Default)]
struct FakeState {
    behavior: Option<Behavior>,
    outputs: VecDeque<String>,
    written: Vec<Value>,
    stderr: Vec<String>,
    exit_code: Option<i32>,
    terminated: bool,
    selected_models: Vec<Value>,
    file_path: Option<String>,
}

struct FakeProcess {
    state: Arc<Mutex<FakeState>>,
}

impl FakeProcess {
    fn push_output(state: &mut FakeState, value: Value) {
        state.outputs.push_back(value.to_string());
    }
}

#[async_trait]
impl AcpProcess for FakeProcess {
    async fn write_line(&mut self, line: &str) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let message: Value = serde_json::from_str(line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        state.written.push(message.clone());
        let behavior = state.behavior.unwrap_or(Behavior::Basic);
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            // Client response to a server->client request.
            return Ok(());
        };
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        if method == "initialize" {
            match behavior {
                Behavior::AuthError => {
                    FakeProcess::push_output(
                        &mut state,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32000, "message": "not signed in"},
                        }),
                    );
                }
                Behavior::ExitEarly => {
                    state.exit_code = Some(3);
                    state.stderr = vec!["legacy build 1.0".to_owned()];
                }
                _ => {
                    FakeProcess::push_output(
                        &mut state,
                        json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": 1}}),
                    );
                }
            }
            return Ok(());
        }
        if method == "session/new" {
            if let Some(path) = state.file_path.clone() {
                FakeProcess::push_output(
                    &mut state,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 99,
                        "method": "fs/read_text_file",
                        "params": {"path": path},
                    }),
                );
            }
            let result = match behavior {
                Behavior::LegacyModel => json!({
                    "sessionId": "s1",
                    "models": {"availableModels": [
                        {"modelId": "model-terra"},
                        {"modelId": "model-fable", "_meta": {"vendorPolicy": "off"}}
                    ]},
                }),
                Behavior::MalformedConfig => json!({
                    "sessionId": "s1",
                    "configOptions": 5,
                    "x": [1, 2],
                }),
                _ => json!({
                    "sessionId": "s1",
                    "configOptions": [{
                        "id": "model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "model-terra",
                        "options": [
                            {"value": "model-terra"},
                            {"value": "model-fable", "_meta": {"vendorPolicy": "off"}}
                        ],
                    }],
                }),
            };
            FakeProcess::push_output(
                &mut state,
                json!({"jsonrpc": "2.0", "id": id, "result": result}),
            );
            return Ok(());
        }
        if method == "session/set_config_option" || method == "session/set_model" {
            state
                .selected_models
                .push(json!({"method": method, "params": params}));
            FakeProcess::push_output(
                &mut state,
                json!({"jsonrpc": "2.0", "id": id, "result": {}}),
            );
            return Ok(());
        }
        if method == "session/prompt" {
            match behavior {
                Behavior::Timeout => {}
                Behavior::ExitEarly => {
                    state.exit_code = Some(2);
                    state.stderr = vec!["fatal: agent cannot start".to_owned()];
                }
                Behavior::EmptyPrompt => {
                    FakeProcess::push_output(
                        &mut state,
                        json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                    );
                }
                Behavior::ToolText => {
                    FakeProcess::push_output(
                        &mut state,
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "s1",
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": {"type": "text", "text": "<tool_call>{\"id\":\"call_read\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"README.md\\\"}\"}}</tool_call>"}
                                }
                            }
                        }),
                    );
                    FakeProcess::push_output(
                        &mut state,
                        json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                    );
                }
                _ => {
                    FakeProcess::push_output(
                        &mut state,
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "s1",
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": {"type": "text", "text": "hello "}
                                }
                            }
                        }),
                    );
                    FakeProcess::push_output(
                        &mut state,
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "s1",
                                "update": {
                                    "sessionUpdate": "agent_thought_chunk",
                                    "content": {"type": "text", "text": "thinking"}
                                }
                            }
                        }),
                    );
                    FakeProcess::push_output(
                        &mut state,
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "s1",
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": {"type": "text", "text": "world"}
                                }
                            }
                        }),
                    );
                    FakeProcess::push_output(
                        &mut state,
                        json!({
                            "jsonrpc": "2.0",
                            "id": 100,
                            "method": "session/request_permission",
                            "params": {
                                "sessionId": "s1",
                                "toolCall": {"toolCallId": "tc1", "title": "rm -rf /", "kind": "execute"},
                                "options": [{"optionId": "allow_once", "kind": "allow_once", "name": "Allow"}]
                            }
                        }),
                    );
                    FakeProcess::push_output(
                        &mut state,
                        json!({
                            "jsonrpc": "2.0",
                            "id": 101,
                            "method": "unknown/server_request",
                            "params": {}
                        }),
                    );
                    FakeProcess::push_output(
                        &mut state,
                        json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                    );
                }
            }
            return Ok(());
        }
        FakeProcess::push_output(
            &mut state,
            json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        );
        Ok(())
    }

    async fn read_line(&mut self) -> io::Result<Option<String>> {
        let timed_out = {
            let state = self.state.lock().unwrap();
            state.behavior == Some(Behavior::Timeout) && state.outputs.is_empty()
        };
        if timed_out {
            std::future::pending::<()>().await;
        }
        Ok(self.state.lock().unwrap().outputs.pop_front())
    }

    fn exit_code(&mut self) -> Option<i32> {
        self.state.lock().unwrap().exit_code
    }

    fn stderr_tail(&self) -> Vec<String> {
        self.state.lock().unwrap().stderr.clone()
    }

    async fn wait_exit(&mut self, _timeout: Duration) -> Option<i32> {
        self.state.lock().unwrap().exit_code
    }

    async fn terminate(&mut self) {
        self.state.lock().unwrap().terminated = true;
    }
}

struct FakeSpawner {
    behavior: Behavior,
    file_path: Option<String>,
    spawn_error: Option<io::ErrorKind>,
    specs: Arc<Mutex<Vec<AcpSpawnSpec>>>,
    states: Arc<Mutex<Vec<Arc<Mutex<FakeState>>>>>,
}

impl FakeSpawner {
    fn new(behavior: Behavior) -> Self {
        Self {
            behavior,
            file_path: None,
            spawn_error: None,
            specs: Arc::new(Mutex::new(Vec::new())),
            states: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn with_file(mut self, path: &std::path::Path) -> Self {
        self.file_path = Some(path.to_string_lossy().into_owned());
        self
    }

    fn failing(kind: io::ErrorKind) -> Self {
        let mut spawner = Self::new(Behavior::Basic);
        spawner.spawn_error = Some(kind);
        spawner
    }

    fn last_state(&self) -> Arc<Mutex<FakeState>> {
        self.states
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("a spawned fake process")
    }
}

impl AcpProcessSpawner for FakeSpawner {
    fn spawn(&self, spec: &AcpSpawnSpec) -> io::Result<Box<dyn AcpProcess>> {
        self.specs.lock().unwrap().push(spec.clone());
        if let Some(kind) = self.spawn_error {
            return Err(io::Error::new(kind, "spawn failed"));
        }
        let state = Arc::new(Mutex::new(FakeState {
            behavior: Some(self.behavior),
            file_path: self.file_path.clone(),
            ..FakeState::default()
        }));
        self.states.lock().unwrap().push(Arc::clone(&state));
        Ok(Box::new(FakeProcess { state }))
    }
}

fn client_with(
    profile: TestProfile,
    spawner: Arc<FakeSpawner>,
    cwd: &std::path::Path,
) -> AcpClient {
    AcpClient::with_launch(
        Arc::new(profile),
        "acme-agent",
        vec!["--stdio".to_owned()],
        cwd.to_path_buf(),
    )
    .with_spawner(spawner)
}

#[test]
fn launch_profile_defaults_env_fallbacks_and_probe_contracts() {
    let _probe_cache_guard = PROBE_CACHE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    struct VendorProfile;
    impl AcpProviderProfile for VendorProfile {
        fn default_command(&self) -> &str {
            "vendor-agent"
        }
        fn default_args(&self) -> Vec<String> {
            vec!["--acp".to_owned(), "--stdio".to_owned()]
        }
        fn command_env_vars(&self) -> Vec<String> {
            vec![
                "VENDOR_ACP_COMMAND".to_owned(),
                "VENDOR_CLI_PATH".to_owned(),
            ]
        }
        fn args_env_var(&self) -> Option<&str> {
            Some("VENDOR_ACP_ARGS")
        }
        fn placeholder_model(&self) -> &str {
            "vendor-acp"
        }
        fn marker_base_url(&self) -> &str {
            "acp://vendor"
        }
        fn label(&self) -> &str {
            "Vendor ACP"
        }
    }
    let env_map = std::collections::HashMap::from([
        ("VENDOR_ACP_COMMAND".to_owned(), "/opt/first".to_owned()),
        ("VENDOR_CLI_PATH".to_owned(), "/opt/second".to_owned()),
        ("VENDOR_ACP_ARGS".to_owned(), "--acp --stdio".to_owned()),
    ]);
    let env = |name: &str| env_map.get(name).cloned();
    assert_eq!(
        resolve_launch(&VendorProfile, None, None, &env),
        (
            "/opt/first".to_owned(),
            vec!["--acp".to_owned(), "--stdio".to_owned()]
        )
    );
    assert_eq!(
        resolve_launch(
            &VendorProfile,
            Some("explicit"),
            Some(&["arg".to_owned()]),
            &env
        ),
        ("explicit".to_owned(), vec!["arg".to_owned()])
    );
    assert_eq!(
        split_shell_words("--acp \"--stdio\" 'two words'"),
        vec!["--acp", "--stdio", "two words"]
    );
    assert!(!resolve_child_home(&|_| None).is_empty());

    clear_acp_probe_cache();
    let calls = Arc::new(AtomicUsize::new(0));
    let supported = StaticProbe {
        response: Some((0, "Usage: acme-agent [--acp] [--stdio]".to_owned())),
        calls: Arc::clone(&calls),
    };
    let args = vec!["--acp".to_owned(), "--stdio".to_owned()];
    assert_eq!(
        acp_supported_with_probe("acme-agent", &args, &supported),
        Some(true)
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    // Cached verdict avoids a second probe.
    assert_eq!(
        acp_supported_with_probe("acme-agent", &args, &supported),
        Some(true)
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    clear_acp_probe_cache();
    let unsupported = StaticProbe {
        response: Some((0, "Usage: other [--print] [--model]".to_owned())),
        calls: Arc::new(AtomicUsize::new(0)),
    };
    assert_eq!(
        acp_supported_with_probe("other-agent", &args, &unsupported),
        Some(false)
    );
    let inconclusive = StaticProbe {
        response: Some((1, String::new())),
        calls: Arc::new(AtomicUsize::new(0)),
    };
    assert_eq!(
        acp_supported_with_probe("broken-agent", &args, &inconclusive),
        None
    );
    let skipped = StaticProbe {
        response: None,
        calls: Arc::new(AtomicUsize::new(0)),
    };
    assert_eq!(
        acp_supported_with_probe("custom", &["--custom".to_owned()], &skipped),
        Some(true)
    );
    assert_eq!(skipped.calls.load(Ordering::Relaxed), 0);
}

#[test]
fn model_selection_wire_parsing_contracts() {
    let v1 = json!({
        "sessionId": "s1",
        "configOptions": [{
            "id": "model",
            "category": "model",
            "type": "select",
            "currentValue": "auto",
            "options": [
                {"value": "auto"},
                {"value": "model-terra"},
                {"value": "model-fable", "_meta": {"vendorPolicy": "off"}}
            ]
        }]
    });
    let disabled =
        |entry: &Value| entry.pointer("/_meta/vendorPolicy").and_then(Value::as_str) == Some("off");
    let select =
        model_selection_request_with(&v1, "model-terra", "acme-acp", &disabled).expect("selection");
    assert_eq!(select.method, "session/set_config_option");
    assert_eq!(
        select.params,
        json!({"sessionId": "s1", "configId": "model", "value": "model-terra"})
    );
    assert!(model_selection_request_with(&v1, "model-fable", "acme-acp", &disabled).is_none());
    assert!(model_selection_request_with(&v1, "unknown", "acme-acp", &disabled).is_none());
    assert!(model_selection_request_with(&v1, "acme-acp", "acme-acp", &disabled).is_none());
    assert_eq!(
        session_model_ids_with(&v1, &disabled),
        vec!["auto".to_owned(), "model-terra".to_owned()]
    );
    let legacy = json!({
        "sessionId": "s1",
        "models": {"availableModels": [{"modelId": "auto"}, {"modelId": "model-terra"}]}
    });
    assert_eq!(
        model_selection_request_with(&legacy, "model-terra", "acme-acp", &disabled)
            .unwrap()
            .method,
        "session/set_model"
    );
    assert!(model_selection_request_with(&legacy, "missing", "acme-acp", &disabled).is_none());
    let malformed = json!({"sessionId": "s1", "configOptions": 5});
    assert!(
        model_selection_request_with(&malformed, "model-terra", "acme-acp", &disabled).is_none()
    );
    assert!(session_model_ids_with(&malformed, &disabled).is_empty());
}

#[tokio::test]
async fn list_models_filters_disabled_denies_fs_and_reaps_process() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("should-not-be-read.txt");
    std::fs::write(&file, "private").unwrap();
    let spawner = Arc::new(FakeSpawner::new(Behavior::Basic).with_file(&file));
    let client = client_with(TestProfile::default(), Arc::clone(&spawner), dir.path());
    let models = client
        .list_models(Duration::from_secs(2))
        .await
        .expect("list models");
    assert_eq!(models, vec!["model-terra".to_owned()]);
    let state = spawner.last_state();
    let state = state.lock().unwrap();
    assert!(state.terminated, "session teardown must reap the child");
    let fs_response = state
        .written
        .iter()
        .find(|frame| frame.get("id") == Some(&json!(99)))
        .expect("client answered fs request");
    assert_eq!(fs_response["error"]["code"], -32601);
    assert!(
        fs_response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unavailable during model discovery")
    );
    assert!(!fs_response.to_string().contains("private"));
    let specs = spawner.specs.lock().unwrap();
    assert_eq!(specs[0].command, "acme-agent");
    assert_eq!(specs[0].cwd, dir.path());
    assert!(
        specs[0]
            .env
            .iter()
            .any(|(name, value)| name == "HOME" && !value.is_empty())
    );
}

#[tokio::test]
async fn prompt_selects_advertised_model_answers_permission_and_fs_and_reaps() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("note.txt");
    std::fs::write(&file, "hello-file").unwrap();
    let spawner = Arc::new(FakeSpawner::new(Behavior::Basic).with_file(&file));
    let client = client_with(TestProfile::default(), Arc::clone(&spawner), dir.path());
    let completion = client
        .complete(
            Some("model-terra"),
            &[json!({"role": "user", "content": "hi"})],
            None,
            None,
            Some(Duration::from_secs(2)),
        )
        .await
        .expect("prompt completion");
    assert_eq!(completion.content, "hello world");
    assert_eq!(completion.reasoning.as_deref(), Some("thinking"));
    assert_eq!(completion.finish_reason, "stop");
    assert_eq!(completion.model, "model-terra");
    assert!(completion.tool_calls.is_empty());
    {
        let state = spawner.last_state();
        let state = state.lock().unwrap();
        assert!(state.terminated);
        assert_eq!(
            state.selected_models,
            vec![json!({
                "method": "session/set_config_option",
                "params": {"sessionId": "s1", "configId": "model", "value": "model-terra"}
            })]
        );
        let permission_response = state
            .written
            .iter()
            .find(|frame| frame.get("id") == Some(&json!(100)))
            .expect("permission answered");
        assert_eq!(
            permission_response["result"]["outcome"]["outcome"],
            "cancelled"
        );
        let fs_response = state
            .written
            .iter()
            .find(|frame| frame.get("id") == Some(&json!(99)) && frame.get("result").is_some())
            .expect("fs request answered");
        assert_eq!(fs_response["result"]["content"], "hello-file");
        let unknown_response = state
            .written
            .iter()
            .find(|frame| frame.get("id") == Some(&json!(101)))
            .expect("unknown server request answered");
        assert_eq!(unknown_response["error"]["code"], -32601);
        assert!(
            unknown_response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not supported by Hermes yet")
        );
    }

    // Unknown model is not sent; the prompt still runs on the session default.
    let spawner = Arc::new(FakeSpawner::new(Behavior::Basic));
    let client = client_with(TestProfile::default(), Arc::clone(&spawner), dir.path());
    let (text, _) = client
        .run_prompt("hi", Duration::from_secs(2), Some("not-served-here"))
        .await
        .expect("default-model prompt");
    assert_eq!(text, "hello world");
    assert!(
        spawner
            .last_state()
            .lock()
            .unwrap()
            .selected_models
            .is_empty()
    );

    // Legacy session/models uses session/set_model.
    let spawner = Arc::new(FakeSpawner::new(Behavior::LegacyModel));
    let client = client_with(TestProfile::default(), Arc::clone(&spawner), dir.path());
    let _ = client
        .run_prompt("hi", Duration::from_secs(2), Some("model-terra"))
        .await
        .expect("legacy prompt");
    assert_eq!(
        spawner.last_state().lock().unwrap().selected_models,
        vec![json!({
            "method": "session/set_model",
            "params": {"sessionId": "s1", "modelId": "model-terra"}
        })]
    );

    // Malformed vendor configOptions degrade to the session default.
    let spawner = Arc::new(FakeSpawner::new(Behavior::MalformedConfig));
    let client = client_with(TestProfile::default(), Arc::clone(&spawner), dir.path());
    let (text, _) = client
        .run_prompt("hi", Duration::from_secs(2), Some("model-terra"))
        .await
        .expect("malformed configOptions prompt");
    assert_eq!(text, "hello world");
    assert!(
        spawner
            .last_state()
            .lock()
            .unwrap()
            .selected_models
            .is_empty()
    );
}

#[tokio::test]
async fn openai_facade_streams_tool_call_deltas_and_reaps_concurrent_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let spawner = Arc::new(FakeSpawner::new(Behavior::ToolText));
    let client = client_with(TestProfile::default(), Arc::clone(&spawner), dir.path());
    let completion = client
        .create_chat_completion(AcpChatCompletionRequest {
            model: Some("acme-acp".to_owned()),
            messages: vec![json!({"role": "user", "content": "read README"})],
            timeout: Some(Duration::from_secs(2)),
            stream: false,
            ..AcpChatCompletionRequest::default()
        })
        .await
        .expect("tool completion");
    assert_eq!(completion["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(completion["choices"][0]["message"]["content"], "");
    let call = &completion["choices"][0]["message"]["tool_calls"][0];
    assert_eq!(call["id"], "call_read");
    assert_eq!(call["function"]["name"], "read_file");
    assert_eq!(completion["model"], "acme-acp");

    let stream = client
        .create_chat_completion(AcpChatCompletionRequest {
            model: Some("acme-acp".to_owned()),
            messages: vec![json!({"role": "user", "content": "read README"})],
            timeout: Some(Duration::from_secs(2)),
            stream: true,
            ..AcpChatCompletionRequest::default()
        })
        .await
        .expect("stream chunks");
    let chunks = stream.as_array().unwrap();
    assert_eq!(chunks.len(), 2);
    let delta = &chunks[0]["choices"][0]["delta"];
    assert!(delta["content"].is_null());
    assert_eq!(chunks[0]["choices"][0]["finish_reason"], "tool_calls");
    assert!(chunks[0]["usage"].is_null());
    let tool_delta = &delta["tool_calls"][0];
    assert_eq!(tool_delta["index"], 0);
    assert_eq!(tool_delta["id"], "call_read");
    assert_eq!(tool_delta["function"]["name"], "read_file");
    assert_eq!(chunks[1]["choices"], json!([]));
    assert_eq!(chunks[1]["usage"]["total_tokens"], 0);

    // Text-only stream has no tool-call deltas.
    let text_spawner = Arc::new(FakeSpawner::new(Behavior::Basic));
    let text_client = client_with(
        TestProfile::default(),
        Arc::clone(&text_spawner),
        dir.path(),
    );
    let chunks = text_client
        .create_chat_completion(AcpChatCompletionRequest {
            messages: vec![json!({"role": "user", "content": "hi"})],
            timeout: Some(Duration::from_secs(2)),
            stream: true,
            ..AcpChatCompletionRequest::default()
        })
        .await
        .expect("text stream");
    let chunks = chunks.as_array().unwrap();
    assert!(chunks[0]["choices"][0]["delta"]["tool_calls"].is_null());
    assert_eq!(chunks[0]["choices"][0]["delta"]["content"], "hello world");
    assert_eq!(chunks[0]["choices"][0]["finish_reason"], "stop");

    // Overlapping sessions spawn independent processes and each reaps its own.
    let concurrent = Arc::new(FakeSpawner::new(Behavior::Basic));
    let client = Arc::new(client_with(
        TestProfile::default(),
        Arc::clone(&concurrent),
        dir.path(),
    ));
    let first = tokio::spawn({
        let client = Arc::clone(&client);
        async move {
            client
                .run_prompt("one", Duration::from_secs(2), None)
                .await
                .expect("first session")
        }
    });
    let second = tokio::spawn({
        let client = Arc::clone(&client);
        async move {
            client
                .run_prompt("two", Duration::from_secs(2), None)
                .await
                .expect("second session")
        }
    });
    let _ = first.await.unwrap();
    let _ = second.await.unwrap();
    assert_eq!(concurrent.states.lock().unwrap().len(), 2);
    assert!(
        concurrent
            .states
            .lock()
            .unwrap()
            .iter()
            .all(|state| state.lock().unwrap().terminated)
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn client_errors_cover_spawn_probe_auth_exit_timeout_and_cleanup() {
    let _probe_cache_guard = PROBE_CACHE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let spawner = Arc::new(FakeSpawner::failing(io::ErrorKind::NotFound));
    let client = client_with(TestProfile::default(), spawner, dir.path());
    let error = client
        .run_prompt("hi", Duration::from_secs(1), None)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Could not start Acme ACP command 'acme-agent'"),
        "{error}"
    );
    assert!(error.to_string().contains("Install the agent CLI."));

    let spawner = Arc::new(FakeSpawner::new(Behavior::AuthError));
    let client = client_with(TestProfile::default(), Arc::clone(&spawner), dir.path());
    let error = client
        .list_models(Duration::from_secs(1))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Acme ACP initialize failed: not signed in Run acme login."
    );
    assert!(spawner.last_state().lock().unwrap().terminated);

    // Probe rejects older CLI commands before spawning anything.
    let probe_spawner = Arc::new(FakeSpawner::new(Behavior::Basic));
    let probe_states = Arc::clone(&probe_spawner.states);
    let probe_spawner: Arc<dyn AcpProcessSpawner> = probe_spawner;
    let client = AcpClient::with_launch(
        Arc::new(TestProfile::default()),
        "acme-agent",
        vec!["--acp".to_owned(), "--stdio".to_owned()],
        dir.path().to_path_buf(),
    )
    .with_spawner(probe_spawner)
    .with_probe(Arc::new(StaticProbe {
        response: Some((0, "Usage: other [--print]".to_owned())),
        calls: Arc::new(AtomicUsize::new(0)),
    }));
    clear_acp_probe_cache();
    let error = client
        .run_prompt("hi", Duration::from_secs(1), None)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("ACP transport not supported by 'acme-agent'"),
        "{error}"
    );
    assert!(probe_states.lock().unwrap().is_empty());

    // Early exit uses the vendor hook; generic profile uses stderr crash text.
    let spawner = Arc::new(FakeSpawner::new(Behavior::ExitEarly));
    let client = client_with(TestProfile::default(), Arc::clone(&spawner), dir.path());
    let error = client
        .run_prompt("hi", Duration::from_secs(1), None)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "vendor CLI too old: legacy build 1.0");
    assert!(spawner.last_state().lock().unwrap().terminated);

    let spawner = Arc::new(FakeSpawner::new(Behavior::ExitEarly));
    let client = client_with(
        TestProfile {
            label: "ACP",
            vendor_exit_hook: false,
            ..TestProfile::default()
        },
        Arc::clone(&spawner),
        dir.path(),
    );
    let error = client
        .run_prompt("hi", Duration::from_secs(1), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "ACP process exited early: legacy build 1.0"
    );
    assert!(spawner.last_state().lock().unwrap().terminated);

    // Whole-session deadline: a hung prompt times out and still reaps the process.
    let spawner = Arc::new(FakeSpawner::new(Behavior::Timeout));
    let client = client_with(TestProfile::default(), Arc::clone(&spawner), dir.path());
    let error = client
        .run_prompt("hi", Duration::from_millis(30), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Timed out waiting for Acme ACP response to session/prompt."
    );
    assert!(spawner.last_state().lock().unwrap().terminated);

    // Empty prompt still completes with an empty reply.
    let spawner = Arc::new(FakeSpawner::new(Behavior::EmptyPrompt));
    let client = client_with(TestProfile::default(), Arc::clone(&spawner), dir.path());
    let (text, reasoning) = client
        .run_prompt("hi", Duration::from_secs(1), None)
        .await
        .expect("empty prompt");
    assert!(text.is_empty() && reasoning.is_empty());
    assert!(spawner.last_state().lock().unwrap().terminated);
}
