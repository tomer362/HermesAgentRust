//! Plugin events for auxiliary LLM calls (`agent/auxiliary_hooks.py`).
//!
//! `pre_auxiliary_call` / `post_auxiliary_call` fire once per physical provider attempt at the
//! auxiliary call funnel — titling, compression, goal judging, MoA, vision, approval, MCP
//! sampling, retries and fallbacks included — carrying the `pre_api_request` /
//! `post_api_request` payload shape plus `aux_task`. They are observer-only and fail-open: a
//! raising observer is isolated and the auxiliary call proceeds untouched.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use hermes_contracts::TokenUsage;
use serde_json::{Value, json};

pub const PRE_AUXILIARY_CALL: &str = "pre_auxiliary_call";
pub const POST_AUXILIARY_CALL: &str = "post_auxiliary_call";
const ERROR_MESSAGE_LIMIT: usize = 2000;

/// Observer sink for auxiliary hook events (a plugin hook runtime adapter, a test recorder).
pub trait AuxiliaryCallObserver: Send + Sync {
    fn invoke(&self, event: &str, payload: Value);
}

impl<F> AuxiliaryCallObserver for F
where
    F: Fn(&str, Value) + Send + Sync,
{
    fn invoke(&self, event: &str, payload: Value) {
        self(event, payload);
    }
}

/// Invoke an observer fail-open: a panic is swallowed, never affecting the auxiliary call.
pub fn invoke_observer_fail_open(
    observer: &Arc<dyn AuxiliaryCallObserver>,
    event: &str,
    payload: Value,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| observer.invoke(event, payload)));
}

/// Adapts the async [`crate::TurnHooks`] chain to the synchronous auxiliary-call observer
/// interface (`agent/auxiliary_hooks.py` -> `hermes_cli.lifecycle.invoke_hook`). Events are
/// fire-and-forget on the current Tokio runtime (or a short-lived thread when called outside
/// one); observer failures never affect the auxiliary call.
pub struct TurnHooksAuxiliaryObserver {
    hooks: Arc<dyn crate::TurnHooks>,
}

impl TurnHooksAuxiliaryObserver {
    pub fn new(hooks: Arc<dyn crate::TurnHooks>) -> Self {
        Self { hooks }
    }
}

impl AuxiliaryCallObserver for TurnHooksAuxiliaryObserver {
    fn invoke(&self, event: &str, payload: Value) {
        let hooks = Arc::clone(&self.hooks);
        let event = event.to_owned();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = hooks.invoke_hook(&event, payload).await;
            });
        } else {
            let _ = std::thread::Builder::new()
                .name("hermes-aux-hook".into())
                .spawn(move || {
                    if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        runtime.block_on(async move {
                            let _ = hooks.invoke_hook(&event, payload).await;
                        });
                    }
                });
        }
    }
}

/// Parent turn identity (`session_id`, `task_id`, `turn_id`, `platform`); empty strings for
/// turn-less callers (cron, gateway idle work).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParentTurnIdentity {
    pub session_id: String,
    pub task_id: String,
    pub turn_id: String,
    pub platform: String,
}

/// Base event fields built once for one provider attempt.
#[derive(Clone, Debug)]
pub struct AuxCallBase {
    pub aux_task: String,
    pub api_request_id: String,
    pub retry_count: u32,
    pub model: String,
    pub provider: String,
    pub base_url: String,
    pub api_mode: String,
    pub streaming: bool,
    pub started_at: f64,
    pub message_count: usize,
    pub plugin_id: Option<String>,
    pub parent: ParentTurnIdentity,
}

impl AuxCallBase {
    pub fn new(aux_task: &str, model: &str, provider: &str, api_mode: &str) -> Self {
        Self {
            aux_task: aux_task.to_owned(),
            api_request_id: String::new(),
            retry_count: 0,
            model: model.to_owned(),
            provider: provider.to_owned(),
            base_url: String::new(),
            api_mode: api_mode.to_owned(),
            streaming: false,
            started_at: 0.0,
            message_count: 0,
            plugin_id: None,
            parent: ParentTurnIdentity::default(),
        }
    }

    pub fn with_request_id(mut self, id: impl Into<String>) -> Self {
        self.api_request_id = id.into();
        self
    }

    pub fn with_retry_count(mut self, retry_count: u32) -> Self {
        self.retry_count = retry_count;
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_started_at(mut self, started_at: f64) -> Self {
        self.started_at = started_at;
        self
    }

    pub fn with_message_count(mut self, message_count: usize) -> Self {
        self.message_count = message_count;
        self
    }

    pub fn with_plugin_id(mut self, plugin_id: Option<&str>) -> Self {
        self.plugin_id = plugin_id.filter(|id| !id.is_empty()).map(str::to_owned);
        self
    }

    pub fn with_parent(mut self, parent: ParentTurnIdentity) -> Self {
        self.parent = parent;
        self
    }

    fn base_fields(&self) -> Value {
        let mut value = json!({
            "session_id": self.parent.session_id,
            "task_id": self.parent.task_id,
            "turn_id": self.parent.turn_id,
            "platform": self.parent.platform,
            "aux_task": self.aux_task,
            "api_request_id": self.api_request_id,
            "retry_count": self.retry_count,
            "api_call_count": self.retry_count.saturating_add(1),
            "model": self.model,
            "provider": self.provider,
            "base_url": self.base_url,
            "api_mode": self.api_mode,
            "streaming": self.streaming,
            "started_at": self.started_at,
            "message_count": self.message_count,
        });
        if let Some(plugin_id) = &self.plugin_id {
            value["plugin_id"] = json!(plugin_id);
        }
        value
    }
}

/// Request-side inputs for `pre_auxiliary_call`.
#[derive(Clone, Debug, Default)]
pub struct AuxCallRequest {
    pub messages: Vec<Value>,
    pub system_prompt: String,
    pub tool_count: usize,
    pub max_tokens: Option<u64>,
    pub body: Option<Value>,
}

fn message_content_chars(message: &Value) -> usize {
    match message.get("content") {
        Some(Value::String(text)) => text.chars().count(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("text").and_then(Value::as_str))
            })
            .map(|text| text.chars().count())
            .sum(),
        _ => 0,
    }
}

/// Build the `pre_auxiliary_call` payload (upstream `_AuxCallHooks.pre`).
pub fn build_pre_auxiliary_payload(base: &AuxCallBase, request: &AuxCallRequest) -> Value {
    let total_chars: usize = request.messages.iter().map(message_content_chars).sum();
    let mut payload = base.base_fields();
    payload["request_messages"] = Value::Array(request.messages.clone());
    payload["system_prompt"] = json!(request.system_prompt);
    payload["tool_count"] = json!(request.tool_count);
    payload["approx_input_tokens"] = json!(total_chars / 4);
    payload["request_char_count"] = json!(total_chars);
    payload["max_tokens"] = match request.max_tokens {
        Some(tokens) => json!(tokens),
        None => Value::Null,
    };
    payload["request"] = json!({
        "method": "POST",
        "body": request.body.clone().unwrap_or_else(|| json!({})),
    });
    payload
}

/// Response/error inputs for `post_auxiliary_call`.
#[derive(Clone, Debug, Default)]
pub struct AuxCallOutcome {
    pub error: Option<String>,
    pub error_type: Option<String>,
    pub finish_reason: Option<String>,
    pub response_model: Option<String>,
    pub usage: Option<TokenUsage>,
    pub response: Option<Value>,
    pub assistant_content_chars: usize,
    pub assistant_tool_call_count: usize,
}

impl AuxCallOutcome {
    pub fn error(kind: &str, message: &str) -> Self {
        let message: String = message.chars().take(ERROR_MESSAGE_LIMIT).collect();
        Self {
            error: Some(format!("{kind}: {message}")),
            error_type: Some(kind.to_owned()),
            ..Self::default()
        }
    }
}

/// Build the `post_auxiliary_call` payload (upstream `_AuxCallHooks.post`).
pub fn build_post_auxiliary_payload(
    base: &AuxCallBase,
    ended_at: f64,
    outcome: &AuxCallOutcome,
) -> Value {
    let mut payload = base.base_fields();
    payload["ended_at"] = json!(ended_at);
    payload["api_duration"] = json!((ended_at - base.started_at).max(0.0));
    payload["error"] = json!(outcome.error);
    payload["error_type"] = json!(outcome.error_type);
    if outcome.error.is_some() || base.streaming {
        payload["finish_reason"] = Value::Null;
        payload["response_model"] = Value::Null;
        payload["usage"] = Value::Null;
        payload["response"] = Value::Null;
        payload["assistant_content_chars"] = json!(0);
        payload["assistant_tool_call_count"] = json!(0);
        return payload;
    }
    let usage = outcome.usage.map(|usage| {
        let mut value = serde_json::to_value(usage).unwrap_or_else(|_| json!({}));
        if let Some(object) = value.as_object_mut() {
            let prompt = usage
                .input_tokens
                .saturating_add(usage.cache_read_tokens)
                .saturating_add(usage.cache_write_tokens);
            object.insert("prompt_tokens".to_owned(), json!(prompt));
            object.insert(
                "total_tokens".to_owned(),
                json!(prompt.saturating_add(usage.output_tokens)),
            );
        }
        value
    });
    payload["finish_reason"] = json!(outcome.finish_reason);
    payload["response_model"] = json!(outcome.response_model);
    payload["usage"] = json!(usage);
    payload["response"] = json!({
        "model": outcome.response_model,
        "finish_reason": outcome.finish_reason,
        "assistant_message": {
            "role": "assistant",
            "content": outcome.response.as_ref().and_then(|value| value.get("content")).cloned().unwrap_or(Value::Null),
            "tool_calls": outcome.response.as_ref().and_then(|value| value.get("tool_calls")).cloned().unwrap_or_else(|| json!([])),
        },
        "usage": usage,
    });
    payload["assistant_content_chars"] = json!(outcome.assistant_content_chars);
    payload["assistant_tool_call_count"] = json!(outcome.assistant_tool_call_count);
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn pre_and_post_payloads_carry_aux_task_request_and_usage() {
        let base = AuxCallBase::new(
            "title_generation",
            "small-model",
            "openrouter",
            "chat_completions",
        )
        .with_request_id("req-1")
        .with_retry_count(1)
        .with_base_url("https://openrouter.ai/api/v1")
        .with_started_at(100.0)
        .with_message_count(2)
        .with_plugin_id(Some("plug"))
        .with_parent(ParentTurnIdentity {
            session_id: "s1".into(),
            task_id: "t1".into(),
            turn_id: "u1".into(),
            platform: "cli".into(),
        });
        let request = AuxCallRequest {
            messages: vec![
                json!({"role": "system", "content": "sys"}),
                json!({"role": "user", "content": "hello world"}),
            ],
            system_prompt: "sys".into(),
            tool_count: 2,
            max_tokens: Some(256),
            body: Some(json!({"model": "small-model"})),
        };
        let pre = build_pre_auxiliary_payload(&base, &request);
        assert_eq!(pre["aux_task"], "title_generation");
        assert_eq!(pre["api_call_count"], 2);
        assert_eq!(pre["retry_count"], 1);
        assert_eq!(pre["plugin_id"], "plug");
        assert_eq!(pre["session_id"], "s1");
        assert_eq!(pre["message_count"], 2);
        assert_eq!(pre["request_char_count"], 14);
        assert_eq!(pre["approx_input_tokens"], 3);
        assert_eq!(pre["request"]["method"], "POST");
        assert_eq!(pre["request"]["body"]["model"], "small-model");

        let outcome = AuxCallOutcome {
            finish_reason: Some("stop".into()),
            response_model: Some("small-model-1".into()),
            usage: Some(TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_tokens: 2,
                cache_write_tokens: 1,
                ..TokenUsage::default()
            }),
            response: Some(json!({"content": "hi", "tool_calls": [{"id": "a"}]})),
            assistant_content_chars: 2,
            assistant_tool_call_count: 1,
            ..AuxCallOutcome::default()
        };
        let post = build_post_auxiliary_payload(&base, 100.5, &outcome);
        assert_eq!(post["aux_task"], "title_generation");
        assert_eq!(post["api_duration"], 0.5);
        assert_eq!(post["finish_reason"], "stop");
        assert_eq!(post["usage"]["prompt_tokens"], 13);
        assert_eq!(post["usage"]["total_tokens"], 18);
        assert_eq!(post["assistant_content_chars"], 2);
        assert_eq!(post["assistant_tool_call_count"], 1);
        assert_eq!(post["response"]["assistant_message"]["content"], "hi");
        assert!(post["error"].is_null());

        let failed = build_post_auxiliary_payload(
            &base,
            101.0,
            &AuxCallOutcome::error("RateLimitError", &"x".repeat(3000)),
        );
        assert_eq!(failed["error_type"], "RateLimitError");
        assert!(failed["error"].as_str().unwrap().len() <= 2000 + "RateLimitError: ".len());
        assert_eq!(failed["assistant_content_chars"], 0);
    }

    #[test]
    fn observers_are_fail_open_and_receive_events() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let observer: Arc<dyn AuxiliaryCallObserver> =
            Arc::new(move |event: &str, payload: Value| {
                captured.lock().unwrap().push((event.to_owned(), payload));
            });
        invoke_observer_fail_open(&observer, PRE_AUXILIARY_CALL, json!({"aux_task": "x"}));
        assert_eq!(seen.lock().unwrap().len(), 1);
        let panicking: Arc<dyn AuxiliaryCallObserver> =
            Arc::new(|_: &str, _: Value| panic!("observer boom"));
        invoke_observer_fail_open(&panicking, POST_AUXILIARY_CALL, json!({}));
    }

    struct RecordingTurnHooks {
        sender: tokio::sync::mpsc::UnboundedSender<(String, Value)>,
    }

    #[async_trait::async_trait]
    impl crate::TurnHooks for RecordingTurnHooks {
        async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
            let _ = self.sender.send((name.to_owned(), payload));
            Vec::new()
        }
    }

    #[tokio::test]
    async fn turn_hooks_observer_bridges_auxiliary_events_off_path() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let hooks: Arc<dyn crate::TurnHooks> = Arc::new(RecordingTurnHooks { sender });
        let observer = Arc::new(TurnHooksAuxiliaryObserver::new(hooks));
        invoke_observer_fail_open(
            &(Arc::clone(&observer) as Arc<dyn AuxiliaryCallObserver>),
            PRE_AUXILIARY_CALL,
            json!({"aux_task": "title_generation"}),
        );
        let (event, payload) =
            tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
                .await
                .unwrap()
                .expect("event delivered");
        assert_eq!(event, PRE_AUXILIARY_CALL);
        assert_eq!(payload["aux_task"], "title_generation");
    }
}
