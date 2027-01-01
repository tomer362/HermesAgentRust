//! HTTP replay transport for prompt-cache keep-alives (`agent/prompt_cache_lifecycle/warmer.py::_send`).
//!
//! The warmer controller is transport-agnostic; this module supplies the production Chat
//! Completions and Anthropic Messages replay path with an injectable [`ReplayHttp`] seam
//! (blocking `reqwest` in production, a fake in tests). The replay sends the exact bounded
//! payload the warmer built (small output cap, non-streamed), carries the route credentials
//! only in request headers, never logs secrets, and parses the response usage back into the
//! shared [`TokenUsage`] shape.

use std::sync::Arc;
use std::time::Duration;

use hermes_contracts::TokenUsage;
use hermes_runtime::auxiliary_hooks::{
    AuxCallBase, AuxCallOutcome, AuxCallRequest, AuxiliaryCallObserver, POST_AUXILIARY_CALL,
    PRE_AUXILIARY_CALL, build_post_auxiliary_payload, build_pre_auxiliary_payload,
    invoke_observer_fail_open,
};
use serde_json::{Value, json};

use crate::model::{UsageMode, normalize_usage};

use super::warmer::{WARM_REQUEST_TIMEOUT_S, WarmResponse};

/// Route and credential context for one replay target.
#[derive(Clone, Debug)]
pub struct ReplayTarget {
    pub api_mode: String,
    pub base_url: String,
    pub provider: String,
    pub model: String,
    pub api_key: String,
    pub extra_headers: Vec<(String, String)>,
    pub timeout: Duration,
}

impl ReplayTarget {
    pub fn new(api_mode: &str, base_url: &str, provider: &str, model: &str) -> Self {
        Self {
            api_mode: api_mode.to_owned(),
            base_url: base_url.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            api_key: String::new(),
            extra_headers: Vec::new(),
            timeout: Duration::from_secs_f64(WARM_REQUEST_TIMEOUT_S),
        }
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = api_key.into();
        self
    }

    pub fn with_headers(mut self, headers: impl IntoIterator<Item = (String, String)>) -> Self {
        self.extra_headers.extend(headers);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Resolve the wire endpoint for the configured `base_url` and `api_mode`.
    pub fn endpoint(&self) -> Result<String, String> {
        let base = self.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err("replay route has no base_url".to_owned());
        }
        match self.api_mode.as_str() {
            "chat_completions" => {
                if base.ends_with("/chat/completions") {
                    Ok(base.to_owned())
                } else {
                    Ok(format!("{base}/chat/completions"))
                }
            }
            "anthropic_messages" => {
                if base.ends_with("/v1/messages") || base.ends_with("/messages") {
                    Ok(base.to_owned())
                } else if base.ends_with("/v1") {
                    Ok(format!("{base}/messages"))
                } else {
                    Ok(format!("{base}/v1/messages"))
                }
            }
            other => Err(format!("unsupported replay api_mode {other:?}")),
        }
    }

    fn request_headers(&self, payload: &Value) -> Vec<(String, String)> {
        let mut headers: Vec<(String, String)> = Vec::new();
        let mut set = |name: &str, value: String| {
            if let Some((_, existing)) = headers
                .iter_mut()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
            {
                *existing = value;
            } else {
                headers.push((name.to_owned(), value));
            }
        };
        set("Content-Type", "application/json".to_owned());
        if !self.api_key.trim().is_empty() {
            match self.api_mode.as_str() {
                "anthropic_messages" => {
                    set("x-api-key", self.api_key.trim().to_owned());
                    set("anthropic-version", "2023-06-01".to_owned());
                }
                _ => set("Authorization", format!("Bearer {}", self.api_key.trim())),
            }
        }
        for (key, value) in &self.extra_headers {
            set(key, value.clone());
        }
        if let Some(extra) = payload.get("extra_headers").and_then(Value::as_object) {
            for (key, value) in extra {
                if let Some(value) = value.as_str() {
                    set(key, value.to_owned());
                }
            }
        }
        headers
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayHttpResponse {
    pub status: u16,
    pub body: String,
}

/// Injectable POST-JSON transport for keep-alive replays.
pub trait ReplayHttp: Send + Sync {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
        timeout: Duration,
    ) -> Result<ReplayHttpResponse, String>;
}

/// Production blocking HTTP client; bound to one replay's short timeout.
#[derive(Default)]
pub struct ReqwestReplayHttp;

impl ReplayHttp for ReqwestReplayHttp {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
        timeout: Duration,
    ) -> Result<ReplayHttpResponse, String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| format!("replay client init failed: {error}"))?;
        let mut request = client.post(url).json(body);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = request
            .send()
            .map_err(|error| format!("replay request failed: {error}"))?;
        let status = response.status().as_u16();
        let bytes = response
            .bytes()
            .map_err(|error| format!("replay response read failed: {error}"))?;
        if bytes.len() > 1024 * 1024 {
            return Err("replay response exceeded 1 MiB".to_owned());
        }
        Ok(ReplayHttpResponse {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }
}

/// [`WarmReplay`] implementation for a route: bounded payload preparation, HTTP POST,
/// usage parsing, and fail-open `pre_auxiliary_call` / `post_auxiliary_call` hooks with
/// `aux_task = "cache_warm"` bracketing each physical replay.
pub struct HttpWarmReplay {
    target: ReplayTarget,
    http: Arc<dyn ReplayHttp>,
    observer: Option<Arc<dyn AuxiliaryCallObserver>>,
    clock: Option<Arc<dyn Fn() -> f64 + Send + Sync>>,
}

impl HttpWarmReplay {
    pub fn new(target: ReplayTarget, http: Arc<dyn ReplayHttp>) -> Self {
        Self {
            target,
            http,
            observer: None,
            clock: None,
        }
    }

    pub fn target(&self) -> &ReplayTarget {
        &self.target
    }

    /// Attach the plugin auxiliary-call observer; cache warm replays emit the same event pair as
    /// other auxiliary LLM calls (`aux_task="cache_warm"`).
    pub fn with_aux_hooks(mut self, observer: Arc<dyn AuxiliaryCallObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Deterministic clock injection for tests (seconds).
    pub fn with_aux_clock(mut self, clock: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        self.clock = Some(clock);
        self
    }

    fn now(&self) -> f64 {
        match &self.clock {
            Some(clock) => clock(),
            None => super::host::now_seconds(),
        }
    }

    fn hook_request(body: &Value) -> AuxCallRequest {
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let system_prompt = match body.get("system") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(
                    "
",
                ),
            _ => String::new(),
        };
        AuxCallRequest {
            messages,
            system_prompt,
            tool_count: body
                .get("tools")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
            max_tokens: body.get("max_tokens").and_then(Value::as_u64),
            body: Some(body.clone()),
        }
    }

    fn hook_outcome(&self, parsed: &Value, usage: &TokenUsage) -> AuxCallOutcome {
        let choice = parsed
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first());
        let finish_reason = choice
            .and_then(|choice| choice.get("finish_reason"))
            .and_then(Value::as_str)
            .or_else(|| parsed.get("stop_reason").and_then(Value::as_str))
            .map(str::to_owned);
        let message = choice
            .and_then(|choice| choice.get("message"))
            .cloned()
            .or_else(|| {
                parsed.get("content").map(|content| {
                    json!({
                        "role": "assistant",
                        "content": content,
                        "tool_calls": parsed.get("tool_calls").cloned().unwrap_or_else(|| json!([])),
                    })
                })
            })
            .unwrap_or_else(|| json!({"role": "assistant", "content": Value::Null, "tool_calls": []}));
        let content = message.get("content");
        let assistant_content_chars = match content {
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
        };
        let assistant_tool_call_count = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        AuxCallOutcome {
            finish_reason,
            response_model: parsed
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned),
            usage: Some(*usage),
            response: Some(message),
            assistant_content_chars,
            assistant_tool_call_count,
            ..AuxCallOutcome::default()
        }
    }

    fn emit_pre(&self, base: &AuxCallBase, body: &Value) {
        if let Some(observer) = &self.observer {
            let request = Self::hook_request(body);
            let payload = build_pre_auxiliary_payload(base, &request);
            invoke_observer_fail_open(observer, PRE_AUXILIARY_CALL, payload);
        }
    }

    fn emit_post(&self, base: &AuxCallBase, ended_at: f64, outcome: &AuxCallOutcome) {
        if let Some(observer) = &self.observer {
            let payload = build_post_auxiliary_payload(base, ended_at, outcome);
            invoke_observer_fail_open(observer, POST_AUXILIARY_CALL, payload);
        }
    }

    /// Prepare the wire body: flatten `extra_body` into the top-level body and drop
    /// client-only fields (`extra_headers`, `extra_body`) before sending.
    fn wire_body(&self, payload: &Value) -> Value {
        let bounded = if self.target.api_mode == "chat_completions" {
            super::replay::bounded_chat_replay(payload, &self.target.model)
        } else {
            let mut value = payload.clone();
            if let Some(object) = value.as_object_mut() {
                object.remove("stream");
                object.remove("timeout");
            }
            value["max_tokens"] = json!(1);
            value
        };
        let mut body = bounded.as_object().cloned().unwrap_or_default();
        body.remove("extra_headers");
        body.remove("stream_options");
        body.remove("timeout");
        if let Some(extra) = body.remove("extra_body").and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        }) {
            for (key, value) in extra {
                body.entry(key).or_insert(value);
            }
        }
        if body.get("model").is_none() && !self.target.model.is_empty() {
            body.insert("model".to_owned(), json!(self.target.model));
        }
        Value::Object(body)
    }
}

impl super::host::WarmReplay for HttpWarmReplay {
    fn send(&self, payload: &Value) -> Result<WarmResponse, String> {
        let started_at = self.now();
        let url = self.target.endpoint()?;
        let body = self.wire_body(payload);
        let headers = self.target.request_headers(payload);
        let base = AuxCallBase::new(
            "cache_warm",
            &self.target.model,
            &self.target.provider,
            &self.target.api_mode,
        )
        .with_request_id(format!("cache-warm-{}", uuid::Uuid::new_v4().simple()))
        .with_base_url(&self.target.base_url)
        .with_started_at(started_at)
        .with_message_count(
            body.get("messages")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
        );
        self.emit_pre(&base, &body);
        let response = match self.http.post(&url, &headers, &body, self.target.timeout) {
            Ok(response) => response,
            Err(error) => {
                self.emit_post(
                    &base,
                    self.now(),
                    &AuxCallOutcome::error("ReplayError", &error),
                );
                return Err(error);
            }
        };
        if !(200..300).contains(&response.status) {
            let error = format!("replay failed (HTTP {})", response.status);
            self.emit_post(
                &base,
                self.now(),
                &AuxCallOutcome::error("ReplayError", &error),
            );
            return Err(error);
        }
        let parsed: Value = match serde_json::from_str(&response.body) {
            Ok(parsed) => parsed,
            Err(error) => {
                let message = format!("replay response was not JSON: {error}");
                self.emit_post(
                    &base,
                    self.now(),
                    &AuxCallOutcome::error("ReplayError", &message),
                );
                return Err(message);
            }
        };
        let mode = match self.target.api_mode.as_str() {
            "anthropic_messages" => UsageMode::Anthropic,
            _ => UsageMode::Chat,
        };
        let Some(usage) = normalize_usage(parsed.get("usage"), mode) else {
            let message = "replay response carried no usage".to_owned();
            self.emit_post(
                &base,
                self.now(),
                &AuxCallOutcome::error("ReplayError", &message),
            );
            return Err(message);
        };
        let upstream = super::clock::response_upstream(&parsed);
        let outcome = self.hook_outcome(&parsed, &usage);
        self.emit_post(&base, self.now(), &outcome);
        Ok(WarmResponse {
            usage: Some(usage),
            upstream,
        })
    }
}

/// Parse a response body without the HTTP seam (helper for tests and callers).
pub fn parse_replay_usage(api_mode: &str, body: &str) -> Result<TokenUsage, String> {
    let parsed: Value = serde_json::from_str(body)
        .map_err(|error| format!("replay response was not JSON: {error}"))?;
    let mode = if api_mode == "anthropic_messages" {
        UsageMode::Anthropic
    } else {
        UsageMode::Chat
    };
    normalize_usage(parsed.get("usage"), mode)
        .ok_or_else(|| "replay response carried no usage".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    type RecordedCall = (String, Vec<(String, String)>, Value, Duration);

    struct FakeHttp {
        response: Result<ReplayHttpResponse, String>,
        calls: Mutex<Vec<RecordedCall>>,
    }

    impl FakeHttp {
        fn ok(body: Value) -> Arc<Self> {
            Arc::new(Self {
                response: Ok(ReplayHttpResponse {
                    status: 200,
                    body: body.to_string(),
                }),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn status(status: u16) -> Arc<Self> {
            Arc::new(Self {
                response: Ok(ReplayHttpResponse {
                    status,
                    body: "{\"error\":\"nope\"}".into(),
                }),
                calls: Mutex::new(Vec::new()),
            })
        }
    }

    impl ReplayHttp for FakeHttp {
        fn post(
            &self,
            url: &str,
            headers: &[(String, String)],
            body: &Value,
            timeout: Duration,
        ) -> Result<ReplayHttpResponse, String> {
            self.calls.lock().unwrap().push((
                url.to_owned(),
                headers.to_vec(),
                body.clone(),
                timeout,
            ));
            self.response.clone()
        }
    }

    #[test]
    fn chat_replay_posts_bounded_body_with_bearer_and_parses_cached_usage() {
        let http = FakeHttp::ok(json!({
            "id": "gen-123",
            "provider": "openrouter",
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 1,
                "prompt_tokens_details": {"cached_tokens": 60, "cache_write_tokens": 10}
            }
        }));
        let target = ReplayTarget::new(
            "chat_completions",
            "https://openrouter.ai/api/v1/",
            "openrouter",
            "openai/gpt-5.4",
        )
        .with_api_key("sk-secret")
        .with_headers([("X-Title".to_owned(), "Hermes".to_owned())]);
        let replay = HttpWarmReplay::new(target, http.clone());
        let payload = json!({
            "model": "openai/gpt-5.4",
            "max_tokens": 4096,
            "stream": true,
            "stream_options": {"include_usage": true},
            "extra_body": {"top_k": 5},
            "extra_headers": {"X-OpenRouter-Cache": "false"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let response = super::super::host::WarmReplay::send(&replay, &payload).unwrap();
        let usage = response.usage.unwrap();
        assert_eq!(usage.input_tokens, 30);
        assert_eq!(usage.output_tokens, 1);
        assert_eq!(usage.cache_read_tokens, 60);
        assert_eq!(usage.cache_write_tokens, 10);
        assert_eq!(response.upstream.as_deref(), Some("openrouter"));
        let calls = http.calls.lock().unwrap();
        let (url, headers, body, timeout) = &calls[0];
        assert_eq!(url, "https://openrouter.ai/api/v1/chat/completions");
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "Authorization" && v == "Bearer sk-secret")
        );
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "X-OpenRouter-Cache" && v == "false")
        );
        assert!(headers.iter().any(|(k, v)| k == "X-Title" && v == "Hermes"));
        assert_eq!(body["max_tokens"], 16);
        assert_eq!(body["top_k"], 5);
        assert!(body.get("stream").is_none());
        assert!(body.get("extra_body").is_none());
        assert!(body.get("extra_headers").is_none());
        assert_eq!(*timeout, Duration::from_secs_f64(WARM_REQUEST_TIMEOUT_S));
    }

    #[test]
    fn anthropic_replay_uses_x_api_key_and_messages_endpoint() {
        let http = FakeHttp::ok(json!({
            "id": "msg_1",
            "usage": {
                "input_tokens": 12,
                "output_tokens": 1,
                "cache_read_input_tokens": 400,
                "cache_creation_input_tokens": 0,
                "cache_creation": {"ephemeral_1h_input_tokens": 0}
            }
        }));
        let target = ReplayTarget::new(
            "anthropic_messages",
            "https://api.anthropic.com",
            "anthropic",
            "claude-opus-4-7",
        )
        .with_api_key("sk-ant");
        let replay = HttpWarmReplay::new(target, http.clone());
        let response = super::super::host::WarmReplay::send(
            &replay,
            &json!({"model": "claude-opus-4-7", "max_tokens": 1, "messages": []}),
        )
        .unwrap();
        assert_eq!(response.usage.unwrap().cache_read_tokens, 400);
        let calls = http.calls.lock().unwrap();
        assert_eq!(calls[0].0, "https://api.anthropic.com/v1/messages");
        assert!(
            calls[0]
                .1
                .iter()
                .any(|(k, v)| k == "x-api-key" && v == "sk-ant")
        );
        assert!(calls[0].1.iter().any(|(k, _v)| k == "anthropic-version"));
    }

    #[test]
    fn endpoint_variants_and_non_2xx_errors_do_not_leak_keys() {
        let mut target =
            ReplayTarget::new("anthropic_messages", "https://gw.example/v1/", "p", "m");
        assert_eq!(target.endpoint().unwrap(), "https://gw.example/v1/messages");
        target.base_url = "https://gw.example/custom/messages".into();
        assert_eq!(
            target.endpoint().unwrap(),
            "https://gw.example/custom/messages"
        );
        let target = ReplayTarget::new("chat_completions", "", "p", "m");
        assert!(target.endpoint().is_err());
        let replay = HttpWarmReplay::new(
            ReplayTarget::new("chat_completions", "https://api.example/v1", "p", "m")
                .with_api_key("sk-never-print"),
            FakeHttp::status(500),
        );
        let error =
            super::super::host::WarmReplay::send(&replay, &json!({"messages": []})).unwrap_err();
        assert_eq!(error, "replay failed (HTTP 500)");
        assert!(!error.contains("sk-never-print"));
        assert!(parse_replay_usage("chat_completions", "{}").is_err());
    }

    #[test]
    fn cache_warm_replay_fires_matching_pre_and_post_auxiliary_hook_events() {
        let http = FakeHttp::ok(json!({
            "id": "gen-1",
            "model": "openai/gpt-5.4",
            "provider": "openrouter",
            "choices": [{
                "finish_reason": "length",
                "message": {"role": "assistant", "content": "ok", "tool_calls": []}
            }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 1,
                "prompt_tokens_details": {"cached_tokens": 60}
            }
        }));
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        let observer: Arc<dyn AuxiliaryCallObserver> =
            Arc::new(move |event: &str, payload: Value| {
                captured.lock().unwrap().push((event.to_owned(), payload));
            });
        let clock = Arc::new(|| 100.0_f64);
        let target = ReplayTarget::new(
            "chat_completions",
            "https://openrouter.ai/api/v1",
            "openrouter",
            "openai/gpt-5.4",
        );
        let replay = HttpWarmReplay::new(target, http)
            .with_aux_hooks(observer)
            .with_aux_clock(clock);
        let payload = json!({
            "model": "openai/gpt-5.4",
            "max_tokens": 4096,
            "stream": true,
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hi"}
            ],
            "tools": [{"type": "function", "function": {"name": "t"}}]
        });
        let response = super::super::host::WarmReplay::send(&replay, &payload).unwrap();
        assert_eq!(response.usage.unwrap().cache_read_tokens, 60);
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, PRE_AUXILIARY_CALL);
        assert_eq!(events[1].0, POST_AUXILIARY_CALL);
        let pre = &events[0].1;
        let post = &events[1].1;
        assert_eq!(pre["aux_task"], "cache_warm");
        assert_eq!(post["aux_task"], "cache_warm");
        assert_eq!(pre["api_request_id"], post["api_request_id"]);
        assert!(
            pre["api_request_id"]
                .as_str()
                .unwrap()
                .starts_with("cache-warm-")
        );
        assert_eq!(pre["request"]["body"]["max_tokens"], 16);
        assert_eq!(pre["max_tokens"], 16);
        assert_eq!(pre["message_count"], 2);
        assert_eq!(pre["tool_count"], 1);
        assert!(post["error"].is_null());
        assert_eq!(post["finish_reason"], "length");
        assert_eq!(post["response_model"], "openai/gpt-5.4");
        assert_eq!(post["usage"]["cache_read_tokens"], 60);
        assert_eq!(post["assistant_content_chars"], 2);
        assert_eq!(post["api_duration"], 0.0);
    }

    #[test]
    fn failed_cache_warm_replay_still_brackets_with_error_post_and_isolates_panics() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        let observer: Arc<dyn AuxiliaryCallObserver> =
            Arc::new(move |event: &str, payload: Value| {
                captured.lock().unwrap().push((event.to_owned(), payload));
            });
        let replay = HttpWarmReplay::new(
            ReplayTarget::new("chat_completions", "https://api.example/v1", "p", "m"),
            FakeHttp::status(500),
        )
        .with_aux_hooks(observer);
        let error =
            super::super::host::WarmReplay::send(&replay, &json!({"messages": []})).unwrap_err();
        assert_eq!(error, "replay failed (HTTP 500)");
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        let post = &events[1].1;
        assert!(post["error"].as_str().unwrap().contains("HTTP 500"));
        assert!(post["usage"].is_null());

        let panicking: Arc<dyn AuxiliaryCallObserver> =
            Arc::new(|_: &str, _: Value| panic!("observer boom"));
        let ok = FakeHttp::ok(json!({
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }));
        let replay = HttpWarmReplay::new(
            ReplayTarget::new("chat_completions", "https://api.example/v1", "p", "m"),
            ok,
        )
        .with_aux_hooks(panicking);
        super::super::host::WarmReplay::send(&replay, &json!({"messages": []})).unwrap();
    }
}
