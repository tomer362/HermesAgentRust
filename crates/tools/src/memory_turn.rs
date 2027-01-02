//! Turn-loop integration for external memory providers.
//!
//! [`MemoryTurnHooks`] implements the runtime [`TurnHooks`] seam so the native turn loop
//! drives `on_turn_start` + `prefetch` before the model call and `sync_turn` +
//! `queue_prefetch` after a committed reply. The prefetched context is returned as a
//! `<memory-context>` fenced context string and appended to the live request only (the
//! durable transcript keeps the clean user message).
//!
//! [`CompositeTurnHooks`] chains the plugin host hooks with memory hooks so hosts keep a
//! single `Arc<dyn TurnHooks>` on `Tools`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::memory_context::build_memory_context_block;
use crate::memory_provider::{
    MemoryManager, MemoryProviderInit, QueryRewriter, TurnStartContext, is_trivial_prompt,
    with_manager,
};
use hermes_runtime::TurnHooks;

/// Drive a [`MemoryManager`] from the runtime turn loop.
pub struct MemoryTurnHooks {
    manager: Arc<std::sync::Mutex<MemoryManager>>,
    last_user: std::sync::Mutex<String>,
    last_recall_indicator: std::sync::Mutex<String>,
    turn_counter: AtomicU64,
    root: Option<std::path::PathBuf>,
    platform: &'static str,
}

impl MemoryTurnHooks {
    pub fn new(manager: Arc<std::sync::Mutex<MemoryManager>>) -> Self {
        Self::with(manager, None, "cli")
    }

    pub fn with_profile(
        manager: Arc<std::sync::Mutex<MemoryManager>>,
        root: std::path::PathBuf,
        platform: &'static str,
    ) -> Self {
        Self::with(manager, Some(root), platform)
    }

    fn with(
        manager: Arc<std::sync::Mutex<MemoryManager>>,
        root: Option<std::path::PathBuf>,
        platform: &'static str,
    ) -> Self {
        Self {
            manager,
            last_user: std::sync::Mutex::new(String::new()),
            last_recall_indicator: std::sync::Mutex::new(String::new()),
            turn_counter: AtomicU64::new(0),
            root,
            platform,
        }
    }

    pub fn with_query_rewriter(self, rewriter: Arc<dyn QueryRewriter>) -> Self {
        with_manager(&self.manager, |manager| {
            manager.set_query_rewriter(rewriter)
        });
        self
    }

    /// Last user message captured before the current model call.
    pub fn last_user_message(&self) -> String {
        self.last_user
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Deterministic recall indicator of the most recent `pre_llm_call` prefetch ("" if none).
    pub fn last_recall_indicator(&self) -> String {
        self.last_recall_indicator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl TurnHooks for MemoryTurnHooks {
    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        match name {
            "pre_llm_call" => {
                let session_id = payload
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let message = payload
                    .get("user_message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let model = payload
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let platform = payload
                    .get("platform")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or(self.platform)
                    .to_owned();
                let text = |key: &str| payload.get(key).and_then(Value::as_str).map(str::to_owned);
                let context = TurnStartContext {
                    model,
                    platform,
                    message_count: payload
                        .get("message_count")
                        .and_then(Value::as_u64)
                        .and_then(|value| usize::try_from(value).ok())
                        .unwrap_or_default(),
                    tool_count: payload
                        .get("tool_count")
                        .and_then(Value::as_u64)
                        .and_then(|value| usize::try_from(value).ok())
                        .unwrap_or_default(),
                    author_id: text("author_id"),
                    author_name: text("author_name"),
                    author_is_bot: payload
                        .get("author_is_bot")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    previous_message: text("previous_message").unwrap_or_default(),
                };
                *self
                    .last_user
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = message.clone();
                let turn = self.turn_counter.fetch_add(1, Ordering::Relaxed) + 1;
                let (recall, indicator) = with_manager(&self.manager, |manager| {
                    if let Some(root) = &self.root
                        && manager.bound_home().is_none()
                    {
                        let init = MemoryProviderInit::new(root, &session_id, self.platform);
                        manager.initialize_all(&session_id, &init);
                    }
                    manager.on_turn_start(turn, &message, &context);
                    let recall = if is_trivial_prompt(&message) {
                        String::new()
                    } else {
                        manager.prefetch_all(&message, &session_id)
                    };
                    let indicator = if recall.trim().is_empty() {
                        String::new()
                    } else {
                        manager.describe_recall()
                    };
                    (recall, indicator)
                });
                *self
                    .last_recall_indicator
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = indicator.clone();
                if recall.trim().is_empty() {
                    Vec::new()
                } else {
                    let block = build_memory_context_block(&recall);
                    if block.is_empty() {
                        Vec::new()
                    } else {
                        vec![json!({"context": block, "recall_indicator": indicator})]
                    }
                }
            }
            "post_llm_call" => {
                let session_id = payload
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let response = payload
                    .get("assistant_response")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let user = std::mem::take(
                    &mut *self
                        .last_user
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                if !user.trim().is_empty() && !response.trim().is_empty() {
                    with_manager(&self.manager, |manager| {
                        manager.sync_all(&user, &response, &session_id, None, None);
                        if !is_trivial_prompt(&user) {
                            manager.queue_prefetch_all(&user, &session_id);
                        }
                    });
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }
}

/// Chain several [`TurnHooks`] implementations (plugin host + memory manager).
pub struct CompositeTurnHooks {
    layers: Vec<Arc<dyn TurnHooks>>,
}

impl CompositeTurnHooks {
    pub fn new(layers: Vec<Arc<dyn TurnHooks>>) -> Self {
        Self { layers }
    }
}

#[async_trait]
impl TurnHooks for CompositeTurnHooks {
    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        let mut results = Vec::new();
        for layer in &self.layers {
            results.extend(layer.invoke_hook(name, payload.clone()).await);
        }
        results
    }

    async fn apply_middleware(&self, kind: &str, mut payload: Value) -> Value {
        for layer in &self.layers {
            payload = layer.apply_middleware(kind, payload).await;
        }
        payload
    }

    fn stream_reasoning_deltas(&self) -> bool {
        self.layers
            .iter()
            .any(|layer| layer.stream_reasoning_deltas())
    }

    async fn resolve_session_env(
        &self,
        session_id: &str,
    ) -> std::collections::BTreeMap<String, Option<String>> {
        let mut resolved = std::collections::BTreeMap::new();
        for layer in &self.layers {
            resolved.extend(layer.resolve_session_env(session_id).await);
        }
        resolved
    }

    async fn session_env_names(&self) -> std::collections::BTreeSet<String> {
        let mut names = std::collections::BTreeSet::new();
        for layer in &self.layers {
            names.extend(layer.session_env_names().await);
        }
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_provider::{MemoryProvider, ProviderToolContext, RecallStatus};

    struct Recording {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
        block: String,
    }

    impl MemoryProvider for Recording {
        fn name(&self) -> &str {
            "fake"
        }

        fn is_available(&self) -> bool {
            true
        }

        fn system_prompt_block(&self) -> String {
            self.block.clone()
        }

        fn prefetch(&mut self, query: &str, session_id: &str) -> String {
            self.seen
                .lock()
                .unwrap()
                .push(format!("prefetch:{session_id}:{query}"));
            "- recalled fact".to_owned()
        }

        fn queue_prefetch(&mut self, query: &str, session_id: &str) {
            self.seen
                .lock()
                .unwrap()
                .push(format!("queue:{session_id}:{query}"));
        }

        fn sync_turn(
            &mut self,
            user: &str,
            assistant: &str,
            session_id: &str,
            _messages: Option<&[Value]>,
            _turn_author: Option<&Value>,
        ) {
            self.seen
                .lock()
                .unwrap()
                .push(format!("sync:{session_id}:{user}:{assistant}"));
        }

        fn recall_status(&self) -> Option<RecallStatus> {
            Some(RecallStatus::new("Fake", 1))
        }

        fn on_turn_start(&mut self, turn_number: u64, message: &str, _context: &TurnStartContext) {
            self.seen
                .lock()
                .unwrap()
                .push(format!("turn:{turn_number}:{message}"));
        }

        fn handle_tool_call(
            &mut self,
            _tool_name: &str,
            _args: &Value,
            _context: &ProviderToolContext,
        ) -> String {
            "{}".to_owned()
        }
    }

    #[tokio::test]
    async fn hooks_prefetch_before_and_sync_after_a_committed_turn() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut manager = MemoryManager::new();
        manager
            .add_provider(Box::new(Recording {
                seen: Arc::clone(&seen),
                block: "STATIC BLOCK".to_owned(),
            }))
            .unwrap();
        let manager = Arc::new(std::sync::Mutex::new(manager));
        let hooks = MemoryTurnHooks::new(Arc::clone(&manager));
        let results = hooks
            .invoke_hook(
                "pre_llm_call",
                json!({"session_id": "s1", "user_message": "remember tea", "model": "m"}),
            )
            .await;
        assert_eq!(results.len(), 1);
        let context = results[0]["context"].as_str().unwrap();
        assert!(context.contains("<memory-context>"));
        assert!(context.contains("- recalled fact"));
        assert!(
            hooks
                .invoke_hook(
                    "pre_llm_call",
                    json!({"session_id":"s1","user_message":"hi"})
                )
                .await
                .is_empty()
        );
        hooks
            .invoke_hook(
                "post_llm_call",
                json!({"session_id": "s1", "assistant_response": "noted"}),
            )
            .await;
        let seen = seen.lock().unwrap().clone();
        assert!(seen.contains(&"turn:1:remember tea".to_owned()), "{seen:?}");
        assert!(
            seen.contains(&"prefetch:s1:remember tea".to_owned()),
            "{seen:?}"
        );
        assert!(seen.contains(&"sync:s1:hi:noted".to_owned()), "{seen:?}");
    }

    #[tokio::test]
    async fn composite_runs_layers_in_order() {
        struct Layer(&'static str, Arc<std::sync::Mutex<Vec<&'static str>>>);
        #[async_trait]
        impl TurnHooks for Layer {
            async fn invoke_hook(&self, _name: &str, _payload: Value) -> Vec<Value> {
                self.1.lock().unwrap().push(self.0);
                vec![json!(self.0)]
            }
        }
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let composite = CompositeTurnHooks::new(vec![
            Arc::new(Layer("a", Arc::clone(&order))),
            Arc::new(Layer("b", Arc::clone(&order))),
        ]);
        let results = composite.invoke_hook("pre_llm_call", json!({})).await;
        assert_eq!(results, vec![json!("a"), json!("b")]);
        assert_eq!(&*order.lock().unwrap(), &["a", "b"]);
    }
}
