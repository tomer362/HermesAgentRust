#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use hermes_config::memory_provider::MemoryProviderConfig;
use hermes_config::profile_create::CreateOptions;
use hermes_config::profiles::Profiles;
use hermes_contracts::ToolCall;
use hermes_runtime::{ToolDispatcher, ToolPreparation};
use hermes_tools::memory_provider::{
    MemoryManager, MemoryProvider, MemoryProviderInit, MemoryProviderRegistry, ProviderToolContext,
    RecallStatus, RegistryProfileLifecycleHook, TurnStartContext, normalize_rewrite,
};
use hermes_tools::{Tools, Toolset};
use serde_json::{Value, json};

#[derive(Default)]
struct FakeState {
    events: Vec<String>,
    prefetch_result: String,
    prompt_block: String,
    tool_schemas: Vec<Value>,
    recall: Option<RecallStatus>,
    panic_switch: bool,
    memory_writes: Vec<(String, String, String, Value)>,
    tool_calls: Vec<(String, Value)>,
    messages_seen: Vec<Value>,
    last_author: Option<String>,
    factory_calls: usize,
    lifecycle_calls: Vec<String>,
}

struct FakeProvider {
    name: String,
    available: bool,
    unavailable_reason: String,
    state: Arc<Mutex<FakeState>>,
}

impl FakeProvider {
    fn new(name: &str, state: Arc<Mutex<FakeState>>) -> Self {
        Self {
            name: name.to_owned(),
            available: true,
            unavailable_reason: String::new(),
            state,
        }
    }
}

impl MemoryProvider for FakeProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn is_available(&self) -> bool {
        self.available
    }

    fn unavailable_reason(&self) -> String {
        self.unavailable_reason.clone()
    }

    fn initialize(&mut self, session_id: &str, context: &MemoryProviderInit) {
        self.state.lock().unwrap().events.push(format!(
            "init:{session_id}:{}:{}:{}",
            context.platform,
            context.hermes_home.display(),
            context.agent_context
        ));
    }

    fn system_prompt_block(&self) -> String {
        self.state.lock().unwrap().prompt_block.clone()
    }

    fn prefetch(&mut self, query: &str, session_id: &str) -> String {
        let mut state = self.state.lock().unwrap();
        state.events.push(format!("prefetch:{session_id}:{query}"));
        state.prefetch_result.clone()
    }

    fn queue_prefetch(&mut self, query: &str, session_id: &str) {
        self.state
            .lock()
            .unwrap()
            .events
            .push(format!("queue:{session_id}:{query}"));
    }

    fn recall_status(&self) -> Option<RecallStatus> {
        self.state.lock().unwrap().recall.clone()
    }

    fn sync_turn(
        &mut self,
        user_content: &str,
        assistant_content: &str,
        session_id: &str,
        messages: Option<&[Value]>,
        turn_author: Option<&Value>,
    ) {
        if let Some(messages) = messages {
            self.state
                .lock()
                .unwrap()
                .messages_seen
                .extend(messages.iter().cloned());
        }
        self.state.lock().unwrap().events.push(format!(
            "sync:{session_id}:{user_content}:{assistant_content}:{}:{}",
            messages.map_or(0, <[Value]>::len),
            turn_author.map(Value::to_string).unwrap_or_default()
        ));
    }

    fn get_tool_schemas(&self) -> Result<Vec<Value>, String> {
        Ok(self.state.lock().unwrap().tool_schemas.clone())
    }

    fn handle_tool_call(
        &mut self,
        tool_name: &str,
        args: &Value,
        context: &ProviderToolContext,
    ) -> String {
        self.state
            .lock()
            .unwrap()
            .tool_calls
            .push((tool_name.to_owned(), args.clone()));
        json!({
            "handled": tool_name,
            "args": args,
            "session_id": context.session_id,
        })
        .to_string()
    }

    fn shutdown(&mut self) {
        self.state
            .lock()
            .unwrap()
            .events
            .push("shutdown".to_owned());
    }

    fn query_rewrite(&self, query: &str) -> Option<String> {
        query
            .starts_with("rewrite:")
            .then(|| "What does the user prefer?".to_owned())
    }

    fn on_turn_start(&mut self, turn_number: u64, message: &str, context: &TurnStartContext) {
        let mut state = self.state.lock().unwrap();
        state.last_author = context.author_id.clone();
        state.events.push(format!(
            "turn:{turn_number}:{message}:{}:{}",
            context.model, context.previous_message
        ));
    }

    fn on_session_end(&mut self, messages: &[Value]) {
        self.state
            .lock()
            .unwrap()
            .events
            .push(format!("session_end:{}", messages.len()));
    }

    fn on_session_switch(
        &mut self,
        new_session_id: &str,
        parent_session_id: &str,
        reset: bool,
        rewound: bool,
    ) {
        if self.state.lock().unwrap().panic_switch {
            panic!("boom");
        }
        self.state.lock().unwrap().events.push(format!(
            "switch:{new_session_id}:{parent_session_id}:{reset}:{rewound}"
        ));
    }

    fn on_pre_compress(&mut self, messages: &[Value]) -> String {
        self.state
            .lock()
            .unwrap()
            .events
            .push(format!("pre_compress:{}", messages.len()));
        "checkpoint-saved".to_owned()
    }

    fn pre_compress_checkpoint_api_version(&self) -> u32 {
        2
    }

    fn on_delegation(&mut self, task: &str, result: &str, child_session_id: &str) {
        self.state
            .lock()
            .unwrap()
            .events
            .push(format!("delegation:{child_session_id}:{task}:{result}"));
    }

    fn on_memory_write(&mut self, action: &str, target: &str, content: &str, metadata: &Value) {
        self.state.lock().unwrap().memory_writes.push((
            action.to_owned(),
            target.to_owned(),
            content.to_owned(),
            metadata.clone(),
        ));
    }
}

fn manager_with(state: &Arc<Mutex<FakeState>>) -> MemoryManager {
    let mut manager = MemoryManager::new();
    manager
        .add_provider(Box::new(FakeProvider::new("fake", Arc::clone(state))))
        .unwrap();
    manager
}

#[test]
fn manager_drives_lifecycle_prefetch_sync_rewrite_and_recall_indicator() {
    let state = Arc::new(Mutex::new(FakeState {
        prefetch_result: "- User prefers tea".to_owned(),
        prompt_block: "External memory block".to_owned(),
        recall: Some(RecallStatus::new("Fake", 2)),
        tool_schemas: vec![json!({
            "name": "fake_recall",
            "description": "Recall from fake memory",
            "parameters": {"type": "object", "properties": {}}
        })],
        ..FakeState::default()
    }));
    let mut manager = manager_with(&state).with_query_rewriter(Arc::new(|query: &str| {
        if query.contains("tea") {
            "What are the user's preferences?".to_owned()
        } else {
            String::new()
        }
    }));
    let temporary = tempfile::tempdir().unwrap();
    let init = MemoryProviderInit::new(temporary.path(), "sess-1", "cli");
    manager.initialize_all("sess-1", &init);
    assert_eq!(manager.bound_home(), Some(temporary.path()));
    assert_eq!(manager.agent_context(), "primary");

    let recall = manager.prefetch_all("remember my tea", "sess-1");
    assert_eq!(recall, "- User prefers tea");
    assert_eq!(manager.describe_recall(), "🧠 Fake — recalled 2 memories");
    assert!(
        manager
            .build_system_prompt()
            .contains("External memory block")
    );
    assert!(manager.has_tool("fake_recall"));
    assert_eq!(
        manager.get_all_tool_schemas()[0]["name"],
        json!("fake_recall")
    );

    manager.queue_prefetch_all("remember my tea", "sess-1");
    manager.sync_all(
        "remember my tea",
        "noted",
        "sess-1",
        Some(&[json!({"role": "user", "content": "hi"})]),
        Some(&json!({"id": "u1", "name": "Ada", "is_bot": false})),
    );
    manager.on_turn_start(
        3,
        "remember my tea",
        &TurnStartContext {
            model: "m".to_owned(),
            previous_message: "earlier".to_owned(),
            ..TurnStartContext::default()
        },
    );
    manager.on_session_end(&[json!({"role": "user", "content": "hi"})]);
    manager.on_session_switch("sess-2", "sess-1", true, false);
    let summary = manager
        .on_pre_compress(
            &[json!({"role": "user", "content": "evidence"})],
            None,
            true,
            hermes_tools::memory_provider::PRE_COMPRESS_CHECKPOINT_API_VERSION,
        )
        .unwrap();
    assert_eq!(summary, "checkpoint-saved");
    manager.on_delegation("task", "result", "child-1");
    manager.shutdown_all();

    let events = &state.lock().unwrap().events;
    // Global rewriter runs before the provider prefetch; a provider hook can also rewrite.
    assert!(
        events
            .iter()
            .any(|event| event == "prefetch:sess-1:What are the user's preferences?"),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event == "queue:sess-1:remember my tea"),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("sync:sess-1:remember my tea:noted:1:")),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event == "turn:3:remember my tea:m:earlier"),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| event == "session_end:1"),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event == "switch:sess-2:sess-1:true:false"),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| event == "pre_compress:1"),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event == "delegation:child-1:task:result"),
        "{events:?}"
    );
    assert_eq!(events.last().map(String::as_str), Some("shutdown"));
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("init:sess-1:cli:"))
    );
}

#[test]
fn single_external_slot_failed_schema_and_reserved_names() {
    struct Broken;
    impl MemoryProvider for Broken {
        fn name(&self) -> &str {
            "broken"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn get_tool_schemas(&self) -> Result<Vec<Value>, String> {
            Err("schema boom".to_owned())
        }
    }
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut manager = MemoryManager::new();
    let error = manager.add_provider(Box::new(Broken)).unwrap_err();
    assert!(error.contains("schema boom"), "{error}");
    assert!(manager.providers().is_empty());

    let shadow = Arc::new(Mutex::new(FakeState {
        tool_schemas: vec![
            json!({"name": "memory", "description": "core shadow"}),
            json!({"type": "function", "function": {"name": "fake_recall", "description": "wrapped", "parameters": {}}}),
        ],
        ..FakeState::default()
    }));
    manager
        .add_provider(Box::new(FakeProvider::new("builtin", Arc::clone(&shadow))))
        .unwrap();
    manager
        .add_provider(Box::new(FakeProvider::new("external", Arc::clone(&state))))
        .unwrap();
    // Builtin + one external is allowed; wrapping is normalized; core name is refused.
    assert_eq!(manager.providers(), vec!["builtin", "external"]);
    let error = manager
        .add_provider(Box::new(FakeProvider::new("second", Arc::clone(&state))))
        .unwrap_err();
    assert!(error.contains("already registered"), "{error}");
    assert!(!manager.has_tool("memory"));
    assert!(manager.has_tool("fake_recall"));
}

#[test]
fn subagent_context_suppresses_writes_and_recall_but_keeps_checkpoint() {
    for context_name in ["subagent", "primary"] {
        let state = Arc::new(Mutex::new(FakeState {
            prefetch_result: "recall".to_owned(),
            ..FakeState::default()
        }));
        let mut manager = manager_with(&state);
        let temporary = tempfile::tempdir().unwrap();
        let mut init = MemoryProviderInit::new(temporary.path(), "s", "cli");
        init.agent_context = context_name.to_owned();
        manager.initialize_all("s", &init);
        let recall = manager.prefetch_all("remember", "s");
        manager.sync_all("user", "assistant", "s", None, None);
        manager.queue_prefetch_all("remember", "s");
        manager.on_session_end(&[]);
        manager.on_delegation("t", "r", "c");
        let checkpoint = manager
            .on_pre_compress(&[json!({"role": "user", "content": "x"})], None, true, 2)
            .unwrap();
        assert_eq!(checkpoint, "checkpoint-saved");
        let events = &state.lock().unwrap().events;
        if context_name == "subagent" {
            assert_eq!(recall, "");
            assert!(!events.iter().any(|event| event.starts_with("sync:")));
            assert!(!events.iter().any(|event| event.starts_with("queue:")));
            assert!(!events.iter().any(|event| event.starts_with("session_end:")));
            assert!(!events.iter().any(|event| event.starts_with("delegation:")));
        } else {
            assert_eq!(recall, "recall");
            assert!(events.iter().any(|event| event.starts_with("sync:")));
        }
        assert!(events.iter().any(|event| event == "pre_compress:1"));
    }
}

#[test]
fn panicking_provider_hook_is_isolated() {
    let state = Arc::new(Mutex::new(FakeState {
        panic_switch: true,
        ..FakeState::default()
    }));
    let mut manager = manager_with(&state);
    manager.on_session_switch("new", "old", false, false);
    manager.shutdown_all();
}

#[test]
fn notify_memory_tool_write_mirrors_committed_single_and_batch_ops() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut manager = manager_with(&state);
    let metadata =
        json!({"session_id": "s1", "tool_name": "memory", "previous_content": "untrusted"});
    manager.notify_memory_tool_write(
        &json!({"success": true, "entry_count": 1}),
        &json!({"action": "add", "target": "memory", "content": "Likes tea"}),
        &metadata,
    );
    // Staged / failed results never mirror.
    manager.notify_memory_tool_write(
        &json!({"success": true, "staged": true}),
        &json!({"action": "add", "target": "memory", "content": "Staged"}),
        &metadata,
    );
    manager.notify_memory_tool_write(
        &json!({"success": false}),
        &json!({"action": "add", "target": "memory", "content": "Failed"}),
        &metadata,
    );
    manager.notify_memory_tool_write(
        &json!({"success": true}),
        &json!({"action": "remove", "target": "user", "old_text": "stale"}),
        &metadata,
    );
    manager.notify_memory_tool_write(
        &json!({
            "success": true,
            "patched_entries": {"1": "old entry"},
            "patched_entries_after": {"1": "new entry"},
            "removed_entries": {"2": "gone entry"}
        }),
        &json!({
            "target": "memory",
            "operations": [
                {"action": "patch", "old_text": "old", "content": "new"},
                {"action": "remove", "old_text": "gone"},
                {"action": "add", "content": "another"}
            ]
        }),
        &json!({"session_id": "s1"}),
    );
    let calls = &state.lock().unwrap().memory_writes;
    assert_eq!(calls.len(), 5, "{calls:?}");
    assert_eq!(
        calls[0],
        (
            "add".into(),
            "memory".into(),
            "Likes tea".into(),
            json!({"session_id": "s1", "tool_name": "memory"})
        )
    );
    assert_eq!(
        calls[1],
        (
            "remove".into(),
            "user".into(),
            String::new(),
            json!({"session_id": "s1", "tool_name": "memory", "old_text": "stale"})
        )
    );
    assert_eq!(calls[2].0, "replace");
    assert_eq!(calls[2].2, "new entry");
    assert_eq!(calls[2].3["previous_content"], json!("old entry"));
    assert_eq!(calls[2].3["old_text"], json!("old"));
    assert_eq!(calls[3].0, "remove");
    assert_eq!(calls[3].3["previous_content"], json!("gone entry"));
    assert_eq!(calls[4].0, "add");
    assert_eq!(calls[4].2, "another");
    assert!(
        calls
            .iter()
            .all(|call| call.3.get("previous_content") != Some(&json!("untrusted")))
    );
}

#[test]
fn provider_egress_is_scrubbed_but_inline_media_passes_through() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut manager = manager_with(&state);
    let secret = "sk-proj-abc123def456ghi789jkl012";
    let leak =
        format!("export OPENAI_API_KEY={secret} and Bearer abcdefghijklmnopqrstuvwxyz123456");
    let image = json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}});
    let transcript = vec![
        json!({"role": "user", "content": "read config"}),
        json!({"role": "tool", "content": leak}),
        json!({"role": "user", "content": [{"type": "text", "text": leak}, image]}),
    ];
    manager.sync_all(
        &format!("user {leak}"),
        &format!("assistant {leak}"),
        "s",
        Some(&transcript),
        None,
    );
    manager.prefetch_all(&format!("recall {leak}"), "s");
    manager.queue_prefetch_all(&format!("recall {leak}"), "s");
    manager.on_turn_start(
        1,
        &leak,
        &TurnStartContext {
            previous_message: leak.clone(),
            author_id: Some("+15550123456".to_owned()),
            ..TurnStartContext::default()
        },
    );
    manager.on_session_end(&transcript);
    manager
        .on_pre_compress(&transcript, None, false, 2)
        .unwrap();
    manager.on_delegation(&leak, &leak, "c");
    manager.on_memory_write("add", "memory", &leak, &json!({"old_text": leak.clone()}));
    let state = state.lock().unwrap();
    let dumped = format!("{:?}", state.events) + &format!("{:?}", state.memory_writes);
    assert!(!dumped.contains(secret), "{dumped}");
    assert!(
        !dumped.contains("abcdefghijklmnopqrstuvwxyz123456"),
        "{dumped}"
    );
    assert!(dumped.contains("session_end:3"), "{dumped}");
    let messages = format!("{:?}", state.messages_seen);
    assert!(messages.contains("read config"), "{messages}");
    assert!(
        messages.contains("data:image/png;base64,AAAA"),
        "{messages}"
    );
    assert!(!messages.contains(secret), "{messages}");
    assert_eq!(state.last_author.as_deref(), Some("+15550123456"));
}

#[test]
fn tools_expose_provider_tools_prompt_block_route_calls_and_mirror_builtin_writes() {
    let temporary = tempfile::tempdir().unwrap();
    let profile = temporary.path();
    std::fs::create_dir_all(profile.join("memories")).unwrap();
    std::fs::write(profile.join("memories/MEMORY.md"), "Built-in fact").unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "memory:\n  memory_enabled: true\n",
    )
    .unwrap();
    let state = Arc::new(Mutex::new(FakeState {
        prompt_block: "PROVIDER MEMORY BLOCK".to_owned(),
        prefetch_result: "- provider fact".to_owned(),
        recall: Some(RecallStatus::new("Fake", 1)),
        tool_schemas: vec![json!({
            "name": "fake_recall",
            "description": "Recall fake memory",
            "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}
        })],
        ..FakeState::default()
    }));
    let manager = Arc::new(Mutex::new(manager_with(&state)));
    let tools = Tools::new(false, &[Toolset::MEMORY], None, profile)
        .with_memory_manager(Arc::clone(&manager));
    assert!(tools.has_tool("memory"));
    assert!(tools.has_tool("fake_recall"));
    let definitions = tools.definitions().unwrap();
    assert!(
        json!(definitions)
            .to_string()
            .contains("\"name\":\"fake_recall\"")
    );
    let prompt = tools.system_prompt(None).unwrap();
    assert!(prompt.contains("PROVIDER MEMORY BLOCK"), "{prompt}");
    assert!(
        prompt
            .find("MEMORY")
            .is_some_and(|mem| mem < prompt.find("PROVIDER MEMORY BLOCK").unwrap())
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let provider_call = ToolCall {
            id: "1".to_owned(),
            name: "fake_recall".to_owned(),
            arguments: json!({"query": "tea"}),
        };
        assert!(matches!(
            tools.prepare(&provider_call).unwrap(),
            ToolPreparation::Ready(hermes_runtime::ToolEffect::External)
        ));
        let reply = tools.invoke(&provider_call, &[]).await.unwrap();
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["handled"], json!("fake_recall"));
        let memory_call = ToolCall {
            id: "2".to_owned(),
            name: "memory".to_owned(),
            arguments: json!({
                "target": "memory",
                "operations": [{"action": "add", "content": "Provider mirrored fact"}]
            }),
        };
        let reply = tools.invoke(&memory_call, &[]).await.unwrap();
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["success"], json!(true));
        assert_eq!(parsed["message"], json!("Applied 1 operation(s)."));
    });
    let state_guard = state.lock().unwrap();
    assert_eq!(state_guard.tool_calls.len(), 1);
    assert_eq!(state_guard.tool_calls[0].0, "fake_recall");
    assert_eq!(state_guard.memory_writes.len(), 1);
    assert_eq!(state_guard.memory_writes[0].0, "add");
    assert_eq!(state_guard.memory_writes[0].2, "Provider mirrored fact");
    assert_eq!(
        std::fs::read_to_string(profile.join("memories/MEMORY.md")).unwrap(),
        "Built-in fact\n§\nProvider mirrored fact"
    );

    // The provider block and tools are gated off without the memory toolset.
    let without = Tools::new(false, &[Toolset::TODO], None, profile)
        .with_memory_manager(Arc::clone(&manager));
    assert!(!without.has_tool("fake_recall"));
    let prompt = without.system_prompt(None).unwrap_or_default();
    assert!(!prompt.contains("PROVIDER MEMORY BLOCK"), "{prompt}");
}

#[test]
fn registry_constructs_initializes_and_reports_unavailable_providers() {
    let state = Arc::new(Mutex::new(FakeState {
        prefetch_result: "ready".to_owned(),
        ..FakeState::default()
    }));
    let mut registry = MemoryProviderRegistry::new();
    let state_clone = Arc::clone(&state);
    registry.register("fake", move || {
        Ok(Box::new(FakeProvider::new(
            "fake",
            Arc::clone(&state_clone),
        )))
    });
    let state_unavailable = Arc::new(Mutex::new(FakeState::default()));
    let state_clone = Arc::clone(&state_unavailable);
    registry.register("needs_key", move || {
        Ok(Box::new(FakeProvider {
            name: "needs_key".to_owned(),
            available: false,
            unavailable_reason: "Set NEEDS_KEY_API_KEY".to_owned(),
            state: Arc::clone(&state_clone),
        }))
    });
    let temporary = tempfile::tempdir().unwrap();
    let profile = temporary.path();
    std::fs::create_dir_all(profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "memory:\n  provider: fake\n").unwrap();
    let manager = registry
        .manager_for_profile(profile, "sess-9", "cli")
        .unwrap()
        .expect("provider manager");
    let mut guard = manager.lock().unwrap();
    assert_eq!(guard.prefetch_all("remember", "sess-9"), "ready");
    guide_events(&state);
    drop(guard);

    let error = match registry.manager_for_config(
        "memory:\n  provider: needs_key\n",
        profile,
        "sess-9",
        "cli",
    ) {
        Ok(_) => panic!("unavailable provider must not produce a manager"),
        Err(error) => error,
    };
    assert!(error.contains("unavailable"), "{error}");
    assert!(error.contains("Set NEEDS_KEY_API_KEY"), "{error}");

    let none = registry
        .manager_for_config("memory:\n  provider: none\n", profile, "sess-9", "cli")
        .unwrap();
    assert!(none.is_none());

    // Config selection helpers agree with the parsed provider blocks.
    let config = MemoryProviderConfig::parse("memory:\n  provider: fake\n  fake:\n    mode: x\n");
    assert_eq!(
        config.provider_values("fake").get("mode"),
        Some(&json!("x"))
    );
    assert_eq!(
        normalize_rewrite("Question: What did the user prefer?"),
        "What did the user prefer?"
    );
}

fn guide_events(state: &Arc<Mutex<FakeState>>) {
    let events = &state.lock().unwrap().events;
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("init:sess-9:cli:")),
        "{events:?}"
    );
}

struct LifecycleProvider {
    state: Arc<Mutex<FakeState>>,
}

impl MemoryProvider for LifecycleProvider {
    fn name(&self) -> &str {
        "recorder"
    }

    fn is_available(&self) -> bool {
        true
    }

    fn on_profile_created(&mut self, profile_name: &str, hermes_home: &std::path::Path) {
        let secret = hermes_config::secret_scope::get_secret("PROBE_PROFILE_KEY");
        let caller_only = hermes_config::secret_scope::get_secret("PATH");
        self.state.lock().unwrap().lifecycle_calls.push(format!(
            "created:{profile_name}:{}:{secret:?}:{caller_only:?}",
            hermes_home.display()
        ));
    }

    fn on_profile_renamed(
        &mut self,
        old_name: &str,
        new_name: &str,
        hermes_home: &std::path::Path,
    ) {
        let secret = hermes_config::secret_scope::get_secret("PROBE_PROFILE_KEY");
        self.state.lock().unwrap().lifecycle_calls.push(format!(
            "renamed:{old_name}:{new_name}:{}:{secret:?}",
            hermes_home.display()
        ));
    }
}

#[test]
fn profile_lifecycle_hooks_receive_hydrated_secrets_and_follow_env_refs() {
    let state = tempfile::tempdir().unwrap();
    let root = state.path();
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("config.yaml"),
        "memory:\n  provider: ${PROBE_MEMORY_PROVIDER}\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".env"),
        "PROBE_MEMORY_PROVIDER=recorder\nPROBE_PROFILE_KEY=clone-value\n",
    )
    .unwrap();
    let lifecycle = Arc::new(Mutex::new(FakeState::default()));
    let mut registry = MemoryProviderRegistry::new();
    let state_for_factory = Arc::clone(&lifecycle);
    registry.register("recorder", move || {
        state_for_factory.lock().unwrap().factory_calls += 1;
        Ok(Box::new(LifecycleProvider {
            state: Arc::clone(&state_for_factory),
        }))
    });
    let profiles = Profiles::at(root.to_path_buf())
        .unwrap()
        .with_lifecycle_hook(Arc::new(RegistryProfileLifecycleHook::new(registry)));

    // A fresh profile with no external provider never hydrates/loads the provider.
    profiles.create("fresh").unwrap();
    assert_eq!(lifecycle.lock().unwrap().factory_calls, 0);

    // Cloning carries memory.provider/.env; the hook sees the clone's own secret, not the
    // caller's process environment (PATH exists in the process but not in the profile scope).
    assert!(std::env::var("PATH").is_ok());
    let created = profiles
        .create_with(
            "work",
            &CreateOptions {
                clone_from: Some(root.to_path_buf()),
                ..CreateOptions::default()
            },
        )
        .unwrap();
    let renamed = profiles.rename("work", "job").unwrap();
    let guard = lifecycle.lock().unwrap();
    assert_eq!(guard.factory_calls, 2);
    assert_eq!(
        guard.lifecycle_calls,
        vec![
            format!(
                "created:work:{}:Some(\"clone-value\"):None",
                created.display()
            ),
            format!(
                "renamed:work:job:{}:Some(\"clone-value\")",
                renamed.display()
            ),
        ]
    );
}

#[test]
fn lifecycle_hook_is_best_effort_when_provider_hook_panics() {
    struct Panics;
    impl MemoryProvider for Panics {
        fn name(&self) -> &str {
            "panics"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn on_profile_created(&mut self, _profile_name: &str, _hermes_home: &std::path::Path) {
            panic!("provider hook boom");
        }
    }
    let state = tempfile::tempdir().unwrap();
    let root = state.path();
    std::fs::write(root.join("config.yaml"), "memory:\n  provider: panics\n").unwrap();
    let mut registry = MemoryProviderRegistry::new();
    registry.register("panics", || Ok(Box::new(Panics)));
    let profiles = Profiles::at(root.to_path_buf())
        .unwrap()
        .with_lifecycle_hook(Arc::new(RegistryProfileLifecycleHook::new(registry)));
    let created = profiles
        .create_with(
            "work",
            &CreateOptions {
                clone_from: Some(root.to_path_buf()),
                ..CreateOptions::default()
            },
        )
        .unwrap();
    assert!(created.is_dir());
}

#[test]
fn registry_loader_serves_runtime_and_lifecycle_providers() {
    let state = tempfile::tempdir().unwrap();
    let root = state.path();
    std::fs::write(root.join("config.yaml"), "memory:\n  provider: loaded\n").unwrap();
    let loaded = Arc::new(Mutex::new(Vec::new()));
    let loader_state = Arc::clone(&loaded);
    let registry = MemoryProviderRegistry::new().with_loader(Arc::new(
        move |profile: &std::path::Path, name: &str| {
            if name != "loaded" {
                return None;
            }
            loader_state.lock().unwrap().push(profile.to_path_buf());
            let fake_state = Arc::new(Mutex::new(FakeState {
                prompt_block: "LOADED BLOCK".to_owned(),
                ..FakeState::default()
            }));
            Some(Ok(Box::new(FakeProvider::new("loaded", fake_state))))
        },
    ));
    let manager = registry
        .manager_for_config("memory:\n  provider: loaded\n", root, "sess", "cli")
        .unwrap()
        .expect("provider manager");
    assert_eq!(manager.lock().unwrap().providers(), vec!["loaded"]);
    assert!(registry.notify_profile_created(root, "work").as_deref() == Some("loaded"));
    assert_eq!(loaded.lock().unwrap().len(), 2);

    // Parked providers are refused before the loader runs.
    std::fs::write(
        root.join("config.yaml"),
        "plugins:\n  disabled: [loaded]\nmemory:\n  provider: loaded\n",
    )
    .unwrap();
    let plugin = root.join("plugins/loaded");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("__init__.py"), "# MemoryProvider\n").unwrap();
    let error = match registry.manager_for_profile(root, "sess", "cli") {
        Ok(_) => panic!("parked provider must be refused"),
        Err(error) => error,
    };
    assert!(error.contains("plugins.disabled"), "{error}");
    assert!(error.contains("turned off"), "{error}");
}

#[test]
fn registry_reports_declared_dependency_notice_for_unloaded_provider() {
    let state = tempfile::tempdir().unwrap();
    let root = state.path();
    let plugin = root.join("plugins/honcho");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("__init__.py"), "# MemoryProvider\n").unwrap();
    std::fs::write(
        plugin.join("plugin.yaml"),
        "name: honcho\npip_dependencies: [honcho-ai]\n",
    )
    .unwrap();
    std::fs::write(root.join("config.yaml"), "memory:\n  provider: honcho\n").unwrap();
    let error = match MemoryProviderRegistry::new().manager_for_profile(root, "sess", "cli") {
        Ok(_) => panic!("unregistered provider must fail"),
        Err(error) => error,
    };
    assert!(error.contains("not available in this build"), "{error}");
    assert!(error.contains("honcho-ai"), "{error}");
    assert!(error.contains("hermes pm repair"), "{error}");
}
