//! Native fire-sites for gateway prompt observers: `on_human_input_request` /
//! `on_human_input_resolved` and `on_session_prompt` / `on_session_prompt_settled`.
//!
//! Mirrors upstream `approval/human_input_hooks.py` and `gateway/session_prompt_hooks.py`:
//! approval and clarify registries report each prompt they open and settle, and observers run
//! off the prompt path in registration order on a single per-observer worker queue. Payloads
//! never carry an answer and every string in `prompt` / `params` is force-redacted.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use hermes_runtime::TurnHooks;
use hermes_tools::prompt_hooks::{
    human_input_request_payload, human_input_resolved_payload, session_prompt_opened_payload,
    session_prompt_settled_payload,
};
use serde_json::Value;
use tokio::sync::{OnceCell, mpsc};

use hermes_tools::plugins::ProfileHookRuntime;

/// One prompt opened by an approval or clarify registry.
#[derive(Debug, Clone)]
pub struct PromptOpened {
    /// `"approval"` or `"clarify"`.
    pub kind: &'static str,
    pub prompt_id: String,
    pub session_id: String,
    pub session_key: String,
    /// Gateway platform id, or `"gateway"` when the prompt is not tied to one adapter.
    pub platform: String,
    /// Prompt text (command/description for approval, question for clarify).
    pub prompt: String,
    /// Event-shaped parameters exposed to `on_session_prompt` (redacted before dispatch).
    pub params: Value,
}

/// One prompt settled (answered, timed out, withdrawn, cleared or dropped).
#[derive(Debug, Clone)]
pub struct PromptSettled {
    pub kind: &'static str,
    pub prompt_id: String,
    pub session_id: String,
    pub session_key: String,
    /// Gateway platform id, or `"gateway"` when the prompt is not tied to one adapter.
    pub platform: String,
    /// Prompt text repeated from the matching request (force-redacted before dispatch).
    pub prompt: String,
    /// `on_human_input_resolved` outcome (`once`, `deny`, `timeout`, `cancelled`, ...).
    pub outcome: &'static str,
    /// `on_session_prompt_settled` reason (`settled` for approval/clarify events).
    pub reason: &'static str,
}

/// Injectable observer interface used by gateway prompt registries.
pub trait PromptHookObserver: Send + Sync {
    fn opened(&self, event: PromptOpened);
    fn settled(&self, event: PromptSettled);
}

/// Dispatches both prompt hook pairs to a shared [`TurnHooks`] chain.
///
/// Calls are queued and drained in order by one background task, so a slow callback delays
/// later observer events but never blocks the prompt path. When no Tokio runtime exists the
/// queued events are dropped unless a runtime is present when one arrives.
pub struct RuntimePromptHookObserver {
    hooks: Arc<dyn TurnHooks>,
    sender: mpsc::UnboundedSender<(&'static str, Value)>,
    receiver: StdMutex<Option<mpsc::UnboundedReceiver<(&'static str, Value)>>>,
    started: AtomicBool,
}

impl RuntimePromptHookObserver {
    pub fn new(hooks: Arc<dyn TurnHooks>) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        Self {
            hooks,
            sender,
            receiver: StdMutex::new(Some(receiver)),
            started: AtomicBool::new(false),
        }
    }

    fn ensure_worker(&self) {
        if self.started.load(Ordering::Acquire) {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let receiver = self
            .receiver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(mut receiver) = receiver else {
            return;
        };
        let hooks = Arc::clone(&self.hooks);
        handle.spawn(async move {
            while let Some((name, payload)) = receiver.recv().await {
                let _ = hooks.invoke_hook(name, payload).await;
            }
        });
    }

    fn enqueue(&self, name: &'static str, payload: Value) {
        self.ensure_worker();
        if self.started.load(Ordering::Acquire) {
            let _ = self.sender.send((name, payload));
        }
    }
}

impl PromptHookObserver for RuntimePromptHookObserver {
    fn opened(&self, event: PromptOpened) {
        self.enqueue(
            "on_human_input_request",
            human_input_request_payload(
                event.kind,
                &event.prompt_id,
                &event.session_id,
                &event.session_key,
                &event.platform,
                &event.prompt,
            ),
        );
        self.enqueue(
            "on_session_prompt",
            session_prompt_opened_payload(
                &event.session_id,
                event.kind,
                &event.prompt_id,
                None,
                event.params,
            ),
        );
    }

    fn settled(&self, event: PromptSettled) {
        self.enqueue(
            "on_human_input_resolved",
            human_input_resolved_payload(
                event.kind,
                &event.prompt_id,
                &event.session_id,
                &event.session_key,
                &event.platform,
                &event.prompt,
                event.outcome,
            ),
        );
        self.enqueue(
            "on_session_prompt_settled",
            session_prompt_settled_payload(
                &event.session_id,
                event.kind,
                &event.prompt_id,
                None,
                event.reason,
            ),
        );
    }
}

/// Lazily loads the profile's shared [`ProfileHookRuntime`] on first hook invocation and keeps
/// it cached for the process (gateway API server prompt observers / platform events).
#[derive(Clone)]
pub struct LazyProfileHookRuntime {
    profile: PathBuf,
    runtime: Arc<OnceCell<Arc<ProfileHookRuntime>>>,
}

impl LazyProfileHookRuntime {
    pub fn new(profile: impl Into<PathBuf>) -> Self {
        Self {
            profile: profile.into(),
            runtime: Arc::new(OnceCell::new()),
        }
    }

    /// Load (once) and return the shared runtime.
    pub async fn runtime(&self) -> Arc<ProfileHookRuntime> {
        Arc::clone(
            self.runtime
                .get_or_init(|| async {
                    Arc::new(ProfileHookRuntime::load_profile(&self.profile, false).await)
                })
                .await,
        )
    }
}

#[async_trait]
impl TurnHooks for LazyProfileHookRuntime {
    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        self.runtime().await.invoke_hook(name, payload).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct RecordingHooks {
        sender: mpsc::UnboundedSender<(String, Value)>,
    }

    #[async_trait]
    impl TurnHooks for RecordingHooks {
        async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
            let _ = self.sender.send((name.to_owned(), payload));
            Vec::new()
        }
    }

    #[tokio::test]
    async fn observer_dispatches_both_hook_pairs_in_order_with_redaction() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let observer = RuntimePromptHookObserver::new(Arc::new(RecordingHooks { sender }));
        observer.opened(PromptOpened {
            kind: "approval",
            prompt_id: "req-1".to_owned(),
            session_id: "sess-1".to_owned(),
            session_key: "agent:main:telegram:1".to_owned(),
            platform: "telegram".to_owned(),
            prompt: "rm -rf / with sk-abcdefghijklmnopqrstuvwxyz".to_owned(),
            params: json!({
                "event": "approval.request",
                "request_id": "req-1",
                "command": "sk-abcdefghijklmnopqrstuvwxyz",
            }),
        });
        observer.settled(PromptSettled {
            kind: "approval",
            prompt_id: "req-1".to_owned(),
            session_id: "sess-1".to_owned(),
            session_key: "agent:main:telegram:1".to_owned(),
            platform: "telegram".to_owned(),
            prompt: "rm -rf / with sk-abcdefghijklmnopqrstuvwxyz".to_owned(),
            outcome: "once",
            reason: "settled",
        });
        let mut events = Vec::new();
        for _ in 0..4 {
            events.push(
                tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
                    .await
                    .expect("hook dispatch timed out")
                    .expect("worker open"),
            );
        }
        let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "on_human_input_request",
                "on_session_prompt",
                "on_human_input_resolved",
                "on_session_prompt_settled",
            ]
        );
        assert_eq!(events[0].1["kind"], "approval");
        assert_eq!(events[0].1["request_id"], "req-1");
        assert_eq!(events[0].1["session_id"], "sess-1");
        assert!(
            !events[0].1["prompt"]
                .as_str()
                .unwrap()
                .contains("sk-abcdefghijklmnopqrstuvwxyz")
        );
        assert_eq!(events[1].1["prompt_id"], "req-1");
        assert!(
            !events[1].1["params"]
                .to_string()
                .contains("sk-abcdefghijklmnopqrstuvwxyz")
        );
        assert_eq!(events[2].1["outcome"], "once");
        assert_eq!(events[3].1["reason"], "settled");
    }
}
