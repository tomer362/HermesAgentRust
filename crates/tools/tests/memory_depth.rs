#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use hermes_runtime::TurnHooks;
use hermes_tools::memory_provider::{
    MemoryManager, MemoryProvider, MemoryProviderInit, PRE_COMPRESS_CHECKPOINT_API_VERSION,
    RecallStatus, TurnStartContext, sanitize_memory_context,
};
use serde_json::{Value, json};

struct CheckpointProvider {
    name: &'static str,
    fail_required: bool,
    require_seen: Arc<Mutex<Vec<bool>>>,
    inputs: Arc<Mutex<Vec<Vec<Value>>>>,
    prefetch: String,
    turn_contexts: Arc<Mutex<Vec<TurnStartContext>>>,
    seen_queries: Arc<Mutex<Vec<String>>>,
}

impl MemoryProvider for CheckpointProvider {
    fn name(&self) -> &str {
        self.name
    }
    fn is_available(&self) -> bool {
        true
    }
    fn prefetch(&mut self, query: &str, _session_id: &str) -> String {
        self.seen_queries.lock().unwrap().push(query.to_owned());
        self.prefetch.clone()
    }
    fn recall_status(&self) -> Option<RecallStatus> {
        Some(RecallStatus::new("Fake", 2))
    }
    fn on_pre_compress_checked(
        &mut self,
        messages: &[Value],
        require_checkpoint: bool,
    ) -> Result<String, String> {
        self.require_seen.lock().unwrap().push(require_checkpoint);
        self.inputs.lock().unwrap().push(messages.to_vec());
        if require_checkpoint && self.fail_required {
            return Err("durable store unreachable".to_owned());
        }
        Ok("checkpoint context".to_owned())
    }
    fn pre_compress_checkpoint_api_version(&self) -> u32 {
        PRE_COMPRESS_CHECKPOINT_API_VERSION
    }
    fn on_turn_start(&mut self, _turn_number: u64, _message: &str, context: &TurnStartContext) {
        self.turn_contexts.lock().unwrap().push(context.clone());
    }
}

#[test]
fn checkpoint_required_signal_and_failure_propagation() {
    let require_seen = Arc::new(Mutex::new(Vec::new()));
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let mut manager = MemoryManager::new();
    manager
        .add_provider(Box::new(CheckpointProvider {
            name: "durable",
            fail_required: true,
            require_seen: Arc::clone(&require_seen),
            inputs: Arc::clone(&inputs),
            prefetch: String::new(),
            turn_contexts: Arc::new(Mutex::new(Vec::new())),
            seen_queries: Arc::new(Mutex::new(Vec::new())),
        }))
        .unwrap();
    assert!(manager.supports_pre_compress_checkpoint(PRE_COMPRESS_CHECKPOINT_API_VERSION));
    let raw = vec![json!({"role": "user", "content": "raw"})];
    let evidence = vec![json!({"role": "user", "content": "evidence"})];
    let best_effort = manager
        .on_pre_compress(
            &raw,
            Some(&evidence),
            false,
            PRE_COMPRESS_CHECKPOINT_API_VERSION,
        )
        .unwrap();
    assert_eq!(best_effort, "checkpoint context");
    assert_eq!(&*require_seen.lock().unwrap(), &[false]);
    assert_eq!(
        inputs.lock().unwrap().as_slice(),
        std::slice::from_ref(&evidence)
    );
    let required = manager
        .on_pre_compress(
            &raw,
            Some(&evidence),
            true,
            PRE_COMPRESS_CHECKPOINT_API_VERSION,
        )
        .unwrap_err();
    assert_eq!(required, "durable store unreachable");
    assert_eq!(&*require_seen.lock().unwrap(), &[false, true]);

    // Legacy (v1) providers never advertise checkpoint capability and keep receiving raw rows.
    let mut legacy = MemoryManager::new();
    legacy
        .add_provider(Box::new(CheckpointProvider {
            name: "named",
            fail_required: false,
            require_seen: Arc::new(Mutex::new(Vec::new())),
            inputs: Arc::new(Mutex::new(Vec::new())),
            prefetch: String::new(),
            turn_contexts: Arc::new(Mutex::new(Vec::new())),
            seen_queries: Arc::new(Mutex::new(Vec::new())),
        }))
        .unwrap();
    assert_eq!(legacy.providers(), vec!["named"]);
}

struct LegacyProvider;
impl MemoryProvider for LegacyProvider {
    fn name(&self) -> &str {
        "legacy"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn on_pre_compress(&mut self, _messages: &[Value]) -> String {
        "legacy context".to_owned()
    }
}

#[test]
fn legacy_provider_is_not_checkpoint_capable_and_receives_raw_input() {
    let mut manager = MemoryManager::new();
    manager.add_provider(Box::new(LegacyProvider)).unwrap();
    assert!(!manager.supports_pre_compress_checkpoint(PRE_COMPRESS_CHECKPOINT_API_VERSION));
    let raw = vec![json!({"role": "user", "content": "raw"})];
    let evidence = vec![json!({"role": "user", "content": "evidence"})];
    assert_eq!(
        manager
            .on_pre_compress(
                &raw,
                Some(&evidence),
                false,
                PRE_COMPRESS_CHECKPOINT_API_VERSION
            )
            .unwrap(),
        "legacy context"
    );
    let error = manager
        .on_pre_compress(
            &raw,
            Some(&evidence),
            true,
            PRE_COMPRESS_CHECKPOINT_API_VERSION,
        )
        .unwrap_err();
    assert!(error.contains("No active memory provider completed pre-compress checkpoint API v2"));
}

#[test]
fn memory_context_is_redacted_and_bounded() {
    let secret = "sk-".to_owned() + &"a".repeat(30);
    let raw = format!(
        "api key: {secret}\nendpoint https://user:opaque-pass@example.test/private?token=opaque-token&view=ok\n{}",
        "x".repeat(10_000)
    );
    let sanitized = sanitize_memory_context(&raw);
    assert!(!sanitized.contains(&secret), "{sanitized}");
    assert!(!sanitized.contains("opaque-pass"), "{sanitized}");
    assert!(!sanitized.contains("opaque-token"), "{sanitized}");
    assert!(
        sanitized.chars().count() <= 6_000,
        "{}",
        sanitized.chars().count()
    );
    assert!(
        sanitized.contains("HERMES-CONTEXT-COMPRESSION"),
        "{sanitized}"
    );
    assert!(sanitized.len() < raw.len());

    let raw = format!("HEAD-SENTINEL{}TAIL-SENTINEL", "x".repeat(8_000));
    let bounded = sanitize_memory_context(&raw);
    assert!(bounded.chars().count() <= 6_000);
    assert!(bounded.starts_with("HEAD-SENTINEL"));
    assert!(bounded.ends_with("TAIL-SENTINEL"));
    assert_eq!(sanitize_memory_context("  short  "), "short");
}

#[test]
fn runaway_external_prefetch_spills_to_private_session_file() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path();
    std::fs::write(
        profile.join("config.yaml"),
        "memory:\n  prefetch_spill_enabled: true\nhooks:\n  output_spill:\n    enabled: true\n    max_chars: 40\n    preview_head: 12\n    preview_tail: 12\n",
    )
    .unwrap();
    let recall = "recalled ".repeat(20);
    struct Provider {
        recall: String,
    }
    impl MemoryProvider for Provider {
        fn name(&self) -> &str {
            "external"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn prefetch(&mut self, _query: &str, _session_id: &str) -> String {
            self.recall.clone()
        }
    }
    let mut manager = MemoryManager::new();
    manager
        .add_provider(Box::new(Provider {
            recall: recall.clone(),
        }))
        .unwrap();
    manager.initialize_all("sess-1", &MemoryProviderInit::new(profile, "sess-1", "cli"));
    let result = manager.prefetch_all("what do you remember?", "session-1");
    assert!(
        result.contains("[external memory prefetch output truncated"),
        "{result}"
    );
    assert!(result.contains("--- head ---") && result.contains("--- tail ---"));
    let spill_dir = profile.join("hook_outputs/session-1");
    let files: Vec<_> = std::fs::read_dir(&spill_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(
        std::fs::read_to_string(&files[0]).unwrap(),
        format!("{recall}\n")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o077, 0, "spill must stay private: {mode:o}");
    }
}

#[test]
fn session_boundary_orders_end_before_switch_and_teardown_claim_is_single_winner() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BoundaryProvider {
        events: Arc<Mutex<Vec<String>>>,
        shutdowns: Arc<AtomicUsize>,
        panic_end: bool,
    }
    impl MemoryProvider for BoundaryProvider {
        fn name(&self) -> &str {
            "boundary"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn on_session_end(&mut self, messages: &[Value]) {
            self.events
                .lock()
                .unwrap()
                .push(format!("end:{}", messages.len()));
            if self.panic_end {
                panic!("extraction exploded");
            }
        }
        fn on_session_switch(
            &mut self,
            new_session_id: &str,
            parent_session_id: &str,
            reset: bool,
            rewound: bool,
        ) {
            self.events.lock().unwrap().push(format!(
                "switch:{new_session_id}:{parent_session_id}:{reset}:{rewound}"
            ));
        }
        fn shutdown(&mut self) {
            self.shutdowns.fetch_add(1, Ordering::Relaxed);
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let mut manager = MemoryManager::new();
    manager
        .add_provider(Box::new(BoundaryProvider {
            events: Arc::clone(&events),
            shutdowns: Arc::clone(&shutdowns),
            panic_end: true,
        }))
        .unwrap();
    manager.commit_session_boundary(
        &[json!({"role": "user", "content": "old"})],
        "new-sid",
        "old-sid",
        "new_session",
    );
    assert_eq!(
        &*events.lock().unwrap(),
        &[
            "end:1".to_owned(),
            "switch:new-sid:old-sid:true:false".to_owned()
        ]
    );
    manager.release_soft();
    manager.release_soft();
    assert_eq!(shutdowns.load(Ordering::Relaxed), 1);
    assert!(!manager.claim_teardown(true), "soft release owns teardown");

    let other_events = Arc::new(Mutex::new(Vec::new()));
    let mut other = MemoryManager::new();
    other
        .add_provider(Box::new(BoundaryProvider {
            events: Arc::clone(&other_events),
            shutdowns: Arc::new(AtomicUsize::new(0)),
            panic_end: false,
        }))
        .unwrap();
    assert!(other.claim_teardown(true));
    assert!(other.claim_teardown(true), "session end may re-claim");
    assert!(
        !other.claim_teardown(false),
        "soft release loses to session end"
    );
}

#[test]
fn turn_hooks_forward_context_metadata_and_recall_indicator() {
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let queries = Arc::new(Mutex::new(Vec::new()));
    let mut manager = MemoryManager::new();
    manager
        .add_provider(Box::new(CheckpointProvider {
            name: "fake",
            fail_required: false,
            require_seen: Arc::new(Mutex::new(Vec::new())),
            inputs: Arc::new(Mutex::new(Vec::new())),
            prefetch: "- recalled fact".to_owned(),
            turn_contexts: Arc::clone(&contexts),
            seen_queries: Arc::clone(&queries),
        }))
        .unwrap();
    let manager = Arc::new(Mutex::new(manager));
    let dir = tempfile::tempdir().unwrap();
    let hooks = hermes_tools::memory_turn::MemoryTurnHooks::with_profile(
        Arc::clone(&manager),
        dir.path().to_path_buf(),
        "cli",
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let result = hooks
            .invoke_hook(
                "pre_llm_call",
                json!({
                    "session_id": "s1",
                    "user_message": "remember my tea",
                    "model": "m1",
                    "platform": "telegram",
                    "message_count": 5,
                    "tool_count": 2,
                    "author_id": "bot:scout",
                    "author_name": "scout",
                    "author_is_bot": true,
                    "previous_message": "earlier note",
                }),
            )
            .await;
        assert_eq!(result.len(), 1);
        assert!(
            result[0]["context"]
                .as_str()
                .unwrap()
                .contains("- recalled fact")
        );
        assert_eq!(
            result[0]["recall_indicator"],
            "🧠 Fake — recalled 2 memories"
        );
        assert_eq!(
            hooks.last_recall_indicator(),
            "🧠 Fake — recalled 2 memories"
        );
        assert!(
            hooks
                .invoke_hook(
                    "pre_llm_call",
                    json!({"session_id": "s1", "user_message": "hi", "platform": "telegram"}),
                )
                .await
                .is_empty()
        );
        assert_eq!(hooks.last_recall_indicator(), "");
    });
    let seen = contexts.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    let first = &seen[0];
    assert_eq!(first.model, "m1");
    assert_eq!(first.platform, "telegram");
    assert_eq!(first.message_count, 5);
    assert_eq!(first.tool_count, 2);
    assert_eq!(first.author_id.as_deref(), Some("bot:scout"));
    assert_eq!(first.author_name.as_deref(), Some("scout"));
    assert!(first.author_is_bot);
    assert_eq!(first.previous_message, "earlier note");
    let seen_queries = queries.lock().unwrap().clone();
    assert_eq!(seen_queries, vec!["remember my tea".to_owned()]);
}
