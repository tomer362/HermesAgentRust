#![forbid(unsafe_code)]

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use hermes_config::secret_scope::{ProfileSecretScope, with_secret_scope};
use hermes_runtime::TurnHooks;
use hermes_tools::memory_bounds::{
    GateLimits, ManualBackgroundExecutor, ManualClock, ManualPrefetchRunner, MemoryClock,
    StuckCallGate, ThreadedBackgroundExecutor,
};
use hermes_tools::memory_provider::{
    MemoryManager, MemoryProvider, MemoryProviderInit, PRE_COMPRESS_CHECKPOINT_API_VERSION,
    ProviderToolContext, RecallStatus, TurnStartContext, sanitize_memory_context,
};
use hermes_tools::memory_scope::{InstanceClaimRegistry, home_key};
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

struct BoundedRecallProvider {
    queries: Arc<Mutex<Vec<String>>>,
    recall: String,
}

impl MemoryProvider for BoundedRecallProvider {
    fn name(&self) -> &str {
        "slow"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn prefetch(&mut self, query: &str, _session_id: &str) -> String {
        self.queries.lock().unwrap().push(query.to_owned());
        self.recall.clone()
    }
}

#[test]
fn prefetch_timeout_detaches_late_call_and_gate_skips_until_it_returns() {
    let profile = tempfile::tempdir().unwrap();
    let queries = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(ManualPrefetchRunner::new());
    let clock = Arc::new(ManualClock::new(100.0));
    let clock_trait: Arc<dyn MemoryClock> = clock.clone();
    let limits = GateLimits {
        max_stuck_calls: 1,
        probe_interval_seconds: 1e9,
        max_inflight_calls: 16,
    };
    let prefetch_gate = Arc::new(StuckCallGate::with_limits(Arc::clone(&clock_trait), limits));
    let background_gate = Arc::new(StuckCallGate::with_limits(Arc::clone(&clock_trait), limits));
    let mut manager = MemoryManager::new()
        .with_prefetch_runner(runner.clone())
        .with_call_gates(Arc::clone(&prefetch_gate), background_gate)
        .with_prefetch_timeout(Duration::from_secs(1));
    manager
        .add_provider(Box::new(BoundedRecallProvider {
            queries: Arc::clone(&queries),
            recall: "late recall".to_owned(),
        }))
        .unwrap();
    manager.initialize_all("s1", &MemoryProviderInit::new(profile.path(), "s1", "cli"));
    let key = manager.gate_key("slow");

    assert_eq!(manager.prefetch_all("remember tea", "s1"), "");
    assert_eq!(runner.pending(), 1);
    assert_eq!(
        runner.pending_details(),
        vec![("slow".to_owned(), Duration::from_secs(1))]
    );
    assert_eq!(prefetch_gate.in_flight(&key), 1);
    assert!(queries.lock().unwrap().is_empty());

    clock.advance(2.0);
    assert_eq!(manager.prefetch_all("second query", "s1"), "");
    assert_eq!(
        runner.pending(),
        1,
        "closed gate must not start another call"
    );
    assert_eq!(prefetch_gate.skips(&key), 1);
    assert!(queries.lock().unwrap().is_empty());

    assert_eq!(runner.run_next(), Some(Ok("late recall".to_owned())));
    assert_eq!(prefetch_gate.in_flight(&key), 0);
    assert_eq!(prefetch_gate.skips(&key), 0);
    assert_eq!(&*queries.lock().unwrap(), &["remember tea".to_owned()]);

    runner.set_complete_inline(true);
    assert_eq!(manager.prefetch_all("third query", "s1"), "late recall");
    assert_eq!(prefetch_gate.in_flight(&key), 0);
    assert_eq!(
        &*queries.lock().unwrap(),
        &["remember tea".to_owned(), "third query".to_owned()]
    );
}

struct OrderingProvider {
    events: Arc<Mutex<Vec<String>>>,
}

impl MemoryProvider for OrderingProvider {
    fn name(&self) -> &str {
        "ordering"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn sync_turn(
        &mut self,
        user: &str,
        _assistant: &str,
        _session_id: &str,
        _messages: Option<&[Value]>,
        _turn_author: Option<&Value>,
    ) {
        self.events.lock().unwrap().push(format!("sync:{user}"));
    }
    fn queue_prefetch(&mut self, query: &str, _session_id: &str) {
        self.events.lock().unwrap().push(format!("queue:{query}"));
    }
    fn on_session_end(&mut self, messages: &[Value]) {
        self.events
            .lock()
            .unwrap()
            .push(format!("end:{}", messages.len()));
    }
    fn on_session_switch(
        &mut self,
        new_session_id: &str,
        _parent_session_id: &str,
        reset: bool,
        _rewound: bool,
    ) {
        self.events
            .lock()
            .unwrap()
            .push(format!("switch:{new_session_id}:{reset}"));
    }
    fn shutdown(&mut self) {
        self.events.lock().unwrap().push("shutdown".to_owned());
    }
}

#[test]
fn background_executor_queues_sync_prefetch_and_boundary_fifo_then_drains() {
    let profile = tempfile::tempdir().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let executor = Arc::new(ManualBackgroundExecutor::new());
    let executor_trait: Arc<dyn hermes_tools::memory_bounds::BackgroundExecutor> =
        Arc::clone(&executor) as Arc<dyn hermes_tools::memory_bounds::BackgroundExecutor>;
    let mut manager = MemoryManager::new().with_background_executor(executor_trait);
    manager
        .add_provider(Box::new(OrderingProvider {
            events: Arc::clone(&events),
        }))
        .unwrap();
    manager.initialize_all("s1", &MemoryProviderInit::new(profile.path(), "s1", "cli"));
    assert_eq!(
        manager.shutdown_drain_state().status.as_str(),
        "not_started"
    );

    manager.sync_all("turn", "reply", "s1", None, None);
    manager.queue_prefetch_all("query", "s1");
    manager.commit_session_boundary(
        &[json!({"role": "user", "content": "old"})],
        "new-sid",
        "old-sid",
        "new_session",
    );
    assert_eq!(executor.pending(), 3);
    assert_eq!(
        executor.pending_kinds(),
        vec![
            hermes_tools::memory_bounds::BackgroundTaskKind::Write,
            hermes_tools::memory_bounds::BackgroundTaskKind::Prefetch,
            hermes_tools::memory_bounds::BackgroundTaskKind::Write,
        ]
    );
    assert!(events.lock().unwrap().is_empty());
    assert!(!manager.flush_pending_timeout(Duration::ZERO));
    assert_eq!(executor.run_all(), 3);
    assert!(manager.flush_pending_timeout(Duration::from_secs(1)));
    assert_eq!(
        &*events.lock().unwrap(),
        &[
            "sync:turn".to_owned(),
            "queue:query".to_owned(),
            "end:1".to_owned(),
            "switch:new-sid:true".to_owned(),
        ]
    );

    manager.shutdown_all();
    let state = manager.shutdown_drain_state();
    assert_eq!(state.status.as_str(), "drained");
    assert_eq!(state.abandoned_writes, 0);
    assert_eq!(state.abandoned_prefetches, 0);
    assert_eq!(state.active_tasks, 0);
    assert_eq!(state.to_json()["status"], "drained");
    assert_eq!(
        events.lock().unwrap().last().map(String::as_str),
        Some("shutdown")
    );

    // Late submissions after shutdown are rejected rather than queued.
    manager.sync_all("late", "reply", "s1", None, None);
    assert_eq!(executor.pending(), 0);
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "sync:late")
    );
}

#[test]
fn background_gate_skips_calls_stuck_past_deadline_and_recovers_after_success() {
    let profile = tempfile::tempdir().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let executor = Arc::new(ManualBackgroundExecutor::new());
    let clock = Arc::new(ManualClock::new(100.0));
    let clock_trait: Arc<dyn MemoryClock> = clock.clone();
    let prefetch_gate = Arc::new(StuckCallGate::with_clock(Arc::clone(&clock_trait)));
    let background_gate = Arc::new(StuckCallGate::with_limits(
        Arc::clone(&clock_trait),
        GateLimits {
            max_stuck_calls: 1,
            probe_interval_seconds: 1e9,
            max_inflight_calls: 16,
        },
    ));
    let mut manager = MemoryManager::new()
        .with_background_executor(executor.clone())
        .with_call_gates(prefetch_gate, Arc::clone(&background_gate));
    manager
        .add_provider(Box::new(OrderingProvider {
            events: Arc::clone(&events),
        }))
        .unwrap();
    manager.initialize_all("s1", &MemoryProviderInit::new(profile.path(), "s1", "cli"));
    let key = manager.gate_key("ordering");
    assert!(background_gate.enter(&key, 999, 1.0).is_none());
    clock.advance(2.0);

    manager.sync_all("skipped", "reply", "s1", None, None);
    assert_eq!(
        executor.run_next(),
        Some(hermes_tools::memory_bounds::BackgroundTaskKind::Write)
    );
    assert!(events.lock().unwrap().is_empty());
    assert_eq!(background_gate.skips(&key), 1);

    background_gate.leave(&key, 999, true);
    assert_eq!(background_gate.in_flight(&key), 0);
    manager.sync_all("run", "reply", "s1", None, None);
    assert_eq!(executor.run_all(), 1);
    assert_eq!(&*events.lock().unwrap(), &["sync:run".to_owned()]);
}

#[test]
fn threaded_shutdown_drain_is_bounded_and_reports_abandoned_work() {
    struct BlockingProvider {
        events: Arc<Mutex<Vec<String>>>,
        started: Arc<(Mutex<bool>, Condvar)>,
        release: Arc<(Mutex<bool>, Condvar)>,
        finished: Arc<(Mutex<bool>, Condvar)>,
    }
    impl MemoryProvider for BlockingProvider {
        fn name(&self) -> &str {
            "wedge"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn sync_turn(
            &mut self,
            user: &str,
            _assistant: &str,
            _session_id: &str,
            _messages: Option<&[Value]>,
            _turn_author: Option<&Value>,
        ) {
            if user == "active" {
                let (flag, cond) = &*self.started;
                *flag.lock().unwrap() = true;
                cond.notify_all();
                let (flag, cond) = &*self.release;
                let mut released = flag.lock().unwrap();
                while !*released {
                    released = cond.wait(released).unwrap();
                }
            }
            self.events.lock().unwrap().push(user.to_owned());
            if user == "active" {
                let (flag, cond) = &*self.finished;
                *flag.lock().unwrap() = true;
                cond.notify_all();
            }
        }
        fn shutdown(&mut self) {
            self.events.lock().unwrap().push("shutdown".to_owned());
        }
    }
    let profile = tempfile::tempdir().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let started = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let finished = Arc::new((Mutex::new(false), Condvar::new()));
    let executor = Arc::new(ThreadedBackgroundExecutor::new());
    let mut manager = MemoryManager::new()
        .with_background_executor(executor)
        .with_drain_timeout(Duration::from_millis(30));
    manager
        .add_provider(Box::new(BlockingProvider {
            events: Arc::clone(&events),
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            finished: Arc::clone(&finished),
        }))
        .unwrap();
    manager.initialize_all("s1", &MemoryProviderInit::new(profile.path(), "s1", "cli"));
    manager.sync_all("active", "response", "s1", None, None);
    {
        let (flag, cond) = &*started;
        let guard = flag.lock().unwrap();
        let (guard, timeout) = cond
            .wait_timeout_while(guard, Duration::from_secs(2), |flag| !*flag)
            .unwrap();
        assert!(*guard && !timeout.timed_out());
    }
    manager.sync_all("queued", "response", "s1", None, None);
    let before = Instant::now();
    manager.shutdown_all();
    assert!(
        before.elapsed() < Duration::from_secs(2),
        "shutdown drain must be bounded"
    );
    let state = manager.shutdown_drain_state();
    assert_eq!(state.status.as_str(), "timed_out");
    assert_eq!(state.abandoned_writes, 1);
    assert_eq!(state.abandoned_prefetches, 0);
    assert_eq!(state.active_tasks, 1);
    assert!(!events.lock().unwrap().iter().any(|event| event == "queued"));

    {
        let (flag, cond) = &*release;
        *flag.lock().unwrap() = true;
        cond.notify_all();
    }
    {
        let (flag, cond) = &*finished;
        let guard = flag.lock().unwrap();
        let (guard, timeout) = cond
            .wait_timeout_while(guard, Duration::from_secs(2), |flag| !*flag)
            .unwrap();
        assert!(*guard && !timeout.timed_out());
    }
    assert_eq!(&*events.lock().unwrap(), &["active".to_owned()]);
}

struct ScopedProvider {
    calls: Arc<Mutex<Vec<String>>>,
}

impl ScopedProvider {
    fn new(calls: Arc<Mutex<Vec<String>>>) -> Self {
        Self { calls }
    }
}

impl MemoryProvider for ScopedProvider {
    fn name(&self) -> &str {
        "scoped"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn get_tool_schemas(&self) -> Result<Vec<Value>, String> {
        Ok(vec![json!({
            "name": "scoped_tool",
            "description": "Scoped tool",
            "parameters": {"type": "object", "properties": {}}
        })])
    }
    fn handle_tool_call(
        &mut self,
        tool_name: &str,
        _args: &Value,
        _context: &ProviderToolContext,
    ) -> String {
        self.calls.lock().unwrap().push(tool_name.to_owned());
        json!({"handled": tool_name}).to_string()
    }
    fn on_session_end(&mut self, messages: &[Value]) {
        self.calls
            .lock()
            .unwrap()
            .push(format!("end:{}", messages.len()));
    }
}

#[test]
fn caller_profile_scope_refuses_another_profile_and_allows_the_bound_profile() {
    let profile_a = tempfile::tempdir().unwrap();
    let profile_b = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut manager = MemoryManager::new();
    manager
        .add_provider(Box::new(ScopedProvider::new(Arc::clone(&calls))))
        .unwrap();
    manager.initialize_all(
        "s1",
        &MemoryProviderInit::new(profile_a.path(), "s1", "cli"),
    );

    let refused = manager.handle_tool_call(
        "scoped_tool",
        &json!({}),
        &ProviderToolContext {
            session_id: Some("s1".to_owned()),
            hermes_home: Some(profile_b.path().to_path_buf()),
            agent_identity: None,
        },
    );
    let refused: Value = serde_json::from_str(&refused).unwrap();
    let error = refused["error"].as_str().unwrap();
    assert!(
        error.contains("refused") && error.contains("hermes logs errors"),
        "{error}"
    );
    assert!(calls.lock().unwrap().is_empty());

    let allowed = manager.handle_tool_call(
        "scoped_tool",
        &json!({}),
        &ProviderToolContext {
            session_id: Some("s1".to_owned()),
            hermes_home: Some(profile_a.path().to_path_buf()),
            agent_identity: None,
        },
    );
    let allowed: Value = serde_json::from_str(&allowed).unwrap();
    assert_eq!(allowed["handled"], "scoped_tool");
    assert_eq!(&*calls.lock().unwrap(), &["scoped_tool".to_owned()]);

    let scope_b = ProfileSecretScope::from_profile(profile_b.path());
    with_secret_scope(scope_b, || {
        manager.on_session_end(&[json!({"role": "user", "content": "stray"})]);
    });
    assert_eq!(calls.lock().unwrap().len(), 1, "foreign hook refused");
    let scope_a = ProfileSecretScope::from_profile(profile_a.path());
    with_secret_scope(scope_a, || {
        manager.on_session_end(&[json!({"role": "user", "content": "owner"})]);
    });
    assert_eq!(
        &*calls.lock().unwrap(),
        &["scoped_tool".to_owned(), "end:1".to_owned()]
    );
}

#[test]
fn instance_claim_guard_refuses_shared_instance_for_another_profile() {
    let profile_a = tempfile::tempdir().unwrap();
    let profile_b = tempfile::tempdir().unwrap();
    let claims = Arc::new(InstanceClaimRegistry::new());
    let provider = Box::new(ScopedProvider::new(Arc::new(Mutex::new(Vec::new()))));
    let address = {
        let reference: &dyn MemoryProvider = provider.as_ref();
        reference as *const dyn MemoryProvider as *const () as usize
    };
    claims.claim(address, profile_b.path(), 999).unwrap();
    let mut manager = MemoryManager::new().with_instance_claims(Arc::clone(&claims));
    manager.add_provider(provider).unwrap();
    let mut warnings = Vec::new();
    let has_external = manager.initialize_for_agent(
        "s1",
        &MemoryProviderInit::new(profile_a.path(), "s1", "cli"),
        Some(&mut |message| warnings.push(message.to_owned())),
    );
    assert!(!has_external);
    assert!(manager.providers().is_empty());
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("disabled for this profile") && warnings[0].contains("scoped"),
        "{warnings:?}"
    );
    assert_eq!(claims.owner_home(address), home_key(profile_b.path()));
    drop(manager);
    assert_eq!(
        claims.owner_home(address),
        home_key(profile_b.path()),
        "the other profile's claim survives"
    );

    let claims = Arc::new(InstanceClaimRegistry::new());
    let provider = Box::new(ScopedProvider::new(Arc::new(Mutex::new(Vec::new()))));
    let address = {
        let reference: &dyn MemoryProvider = provider.as_ref();
        reference as *const dyn MemoryProvider as *const () as usize
    };
    let mut manager = MemoryManager::new().with_instance_claims(Arc::clone(&claims));
    manager.add_provider(provider).unwrap();
    manager.initialize_all(
        "s1",
        &MemoryProviderInit::new(profile_a.path(), "s1", "cli"),
    );
    assert_eq!(claims.owner_home(address), home_key(profile_a.path()));
    assert_eq!(manager.providers(), vec!["scoped"]);
    drop(manager);
    assert_eq!(claims.owner_home(address), None);
}
