//! Production one-shot auxiliary task calls (`auxiliary.<task>` → `call_llm(task=...)`).
//!
//! Goal judging, `/loop --until` and `/goal draft` share this client. It resolves the task's
//! `provider/model/base_url/api_key/key_env/api_mode` route through [`crate::auxiliary`] (named
//! custom providers with `key_cmd`/TLS/affinity, OAuth providers, builtin credential pools and
//! environment credentials), falls back to the profile's main route with a task model override,
//! applies `extra_body`/`reasoning_effort`, and bounds the call with `auxiliary.<task>.timeout`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_config::auxiliary_config::task_settings_for_profile;
use hermes_config::credentials;
use hermes_config::model::{AuxiliaryRoute, ModelConfig};
use hermes_config::profile_config::read_config;
use hermes_config::secret_refs::aux_api_key_env;
use hermes_contracts::{Message, ModelReply, SessionId, TokenUsage, ToolCall};
use hermes_runtime::Model as _;
use hermes_runtime::goal::{AsyncGoalJudge, JudgeError};
use serde_json::{Value, json};

use crate::auxiliary;
use crate::model::ChatModel;

const DEFAULT_AUX_TIMEOUT_SECONDS: f64 = 30.0;

/// One auxiliary chat request (`call_llm(task=..., messages=..., tools=..., ...)`): the
/// history, optional system prompt, explicit model override, tool schemas, token cap,
/// temperature and call timeout. Used by MCP sampling and other multi-message side calls.
#[derive(Clone, Debug, Default)]
pub struct AuxiliaryChatRequest {
    pub messages: Vec<Message>,
    pub system_prompt: Option<String>,
    /// Explicit per-call model override (wins over `auxiliary.<task>.model`).
    pub model: Option<String>,
    /// Provider tool definitions (`{"type":"function","function":{...}}`).
    pub tools: Vec<Value>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub timeout: Option<Duration>,
}

/// One structured auxiliary chat reply, keeping tool calls and finish reason visible to
/// callers like MCP sampling.
#[derive(Clone, Debug)]
pub struct AuxiliaryChatReply {
    pub model: String,
    /// Resolved provider label (route profile/provider name).
    pub provider: String,
    pub text: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    /// `stop`, `tool_calls` or `length`.
    pub finish_reason: String,
    pub usage: TokenUsage,
}

/// A profile-scoped auxiliary task caller. Reading config per call keeps a `/model` or config edit
/// effective without rebuilding callers.
#[derive(Clone, Debug)]
pub struct AuxiliaryTaskClient {
    profile_root: PathBuf,
    session_id: Option<String>,
    task: String,
}

impl AuxiliaryTaskClient {
    pub fn new(profile_root: impl Into<PathBuf>, session_id: Option<String>, task: &str) -> Self {
        Self {
            profile_root: profile_root.into(),
            session_id,
            task: task.to_owned(),
        }
    }

    pub fn task(&self) -> &str {
        &self.task
    }

    pub fn profile_root(&self) -> &Path {
        &self.profile_root
    }

    pub fn with_task(&self, task: &str) -> Self {
        Self {
            task: task.to_owned(),
            ..self.clone()
        }
    }

    /// Send one system/user prompt pair and return the visible reply text.
    pub async fn complete(
        &self,
        system_prompt: Option<&str>,
        user_prompt: &str,
    ) -> Result<String, String> {
        let raw = read_config(&self.profile_root).map_err(|error| error.to_string())?;
        let config = ModelConfig::parse_for_profile(&self.profile_root, &raw)
            .map_err(|error| error.to_string())?;
        let settings = task_settings_for_profile(&self.profile_root, &raw, &self.task)?;
        let timeout = Duration::from_secs_f64(
            settings
                .timeout_seconds
                .unwrap_or(DEFAULT_AUX_TIMEOUT_SECONDS)
                .max(0.001),
        );
        let (mut model, provider_label) = self.build_model(
            &config,
            &settings,
            system_prompt.map(str::to_owned),
            Vec::new(),
            None,
        )?;
        if let Some(extra_body) = settings.extra_body.clone() {
            model = model.with_extra_body(Some(extra_body));
        }
        if let Some(reasoning) = settings.reasoning_effort.clone() {
            model.set_reasoning(Some(reasoning));
        }
        let messages = [Message::User {
            content: user_prompt.to_owned(),
        }];
        match tokio::time::timeout(
            timeout,
            hermes_runtime::complete_text(&mut model, &messages),
        )
        .await
        {
            Err(_) => Err(format!(
                "auxiliary {} call timed out after {:.1}s",
                self.task,
                timeout.as_secs_f64()
            )),
            Ok(Err(error)) => Err(error.to_string()),
            Ok(Ok((text, usage))) => {
                if let Some(usage) = usage {
                    self.record_usage(&model, &provider_label, usage).await;
                }
                Ok(text)
            }
        }
    }

    /// Run one structured chat call under this task's route: forwards messages, tools, model
    /// override, temperature and timeout, and returns the full reply (text or tool calls) with
    /// usage. Bounded by the explicit timeout or `auxiliary.<task>.timeout` (30s default).
    pub async fn complete_chat(
        &self,
        request: AuxiliaryChatRequest,
    ) -> Result<AuxiliaryChatReply, String> {
        let raw = read_config(&self.profile_root).map_err(|error| error.to_string())?;
        let config = ModelConfig::parse_for_profile(&self.profile_root, &raw)
            .map_err(|error| error.to_string())?;
        let settings = task_settings_for_profile(&self.profile_root, &raw, &self.task)?;
        let timeout = request.timeout.unwrap_or_else(|| {
            Duration::from_secs_f64(
                settings
                    .timeout_seconds
                    .unwrap_or(DEFAULT_AUX_TIMEOUT_SECONDS)
                    .max(0.001),
            )
        });
        let (mut model, provider_label) = self.build_model(
            &config,
            &settings,
            request.system_prompt.clone(),
            request.tools.clone(),
            request.model.as_deref(),
        )?;
        let mut extra_body = settings
            .extra_body
            .clone()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        if let Some(temperature) = request.temperature {
            extra_body.insert("temperature".to_owned(), json!(temperature));
        }
        if !extra_body.is_empty() {
            model = model.with_extra_body(Some(Value::Object(extra_body)));
        }
        if let Some(reasoning) = settings.reasoning_effort.clone() {
            model.set_reasoning(Some(reasoning));
        }
        if request.max_tokens.is_some() {
            model.set_max_output_tokens(request.max_tokens);
        } else if settings.max_tokens.is_some() {
            model.set_max_output_tokens(settings.max_tokens);
        }
        let model_name = model
            .name()
            .map(str::to_owned)
            .filter(|name| !name.trim().is_empty())
            .or_else(|| request.model.clone())
            .or_else(|| settings.model.clone())
            .or_else(|| config.model.clone())
            .unwrap_or_else(|| "unknown".to_owned());
        let outcome = tokio::time::timeout(
            timeout,
            hermes_runtime::complete_model_reply(&mut model, &request.messages),
        )
        .await;
        match outcome {
            Err(_) => Err(format!(
                "auxiliary {} call timed out after {:.1}s",
                self.task,
                timeout.as_secs_f64()
            )),
            Ok(Err(error)) => Err(error.to_string()),
            Ok(Ok((reply, streamed, usage))) => {
                if let Some(usage) = usage {
                    self.record_usage(&model, &provider_label, usage).await;
                }
                let mut reply = match reply {
                    ModelReply::Text { chunks, .. } => {
                        let chunks = chunks.concat();
                        let text = join_streamed(streamed, chunks);
                        AuxiliaryChatReply {
                            model: model_name,
                            provider: provider_label.clone(),
                            text: Some(text),
                            tool_calls: Vec::new(),
                            finish_reason: "stop".to_owned(),
                            usage: usage.unwrap_or_default(),
                        }
                    }
                    ModelReply::ToolCalls { calls, content, .. } => AuxiliaryChatReply {
                        model: model_name,
                        provider: provider_label.clone(),
                        text: content,
                        tool_calls: calls,
                        finish_reason: "tool_calls".to_owned(),
                        usage: usage.unwrap_or_default(),
                    },
                    ModelReply::Truncated { text, .. } => AuxiliaryChatReply {
                        model: model_name,
                        provider: provider_label.clone(),
                        text: Some(join_streamed(streamed, text)),
                        tool_calls: Vec::new(),
                        finish_reason: "length".to_owned(),
                        usage: usage.unwrap_or_default(),
                    },
                };
                if reply.text.is_none() && reply.tool_calls.is_empty() {
                    reply.text = Some(String::new());
                }
                Ok(reply)
            }
        }
    }

    /// Best-effort accounting for one auxiliary task call: a `session_model_usage` delta under
    /// this client's task (the session counters and route stay untouched).
    async fn record_usage(
        &self,
        model: &ChatModel,
        provider_label: &str,
        usage: hermes_contracts::TokenUsage,
    ) {
        let Some(session_id) = self
            .session_id
            .as_deref()
            .and_then(|id| id.parse::<SessionId>().ok())
        else {
            return;
        };
        let mut route = model.billing_route().unwrap_or_default();
        route.provider = provider_label.to_owned();
        if route.model.is_empty()
            && let Some(name) = model.name()
        {
            route.model = name.to_owned();
        }
        let mut record = hermes_runtime::pricing::usage_record(Some(&route), usage);
        record.billing_mode = None;
        let _ = hermes_sqlite::record_auxiliary_usage(
            self.profile_root.clone(),
            session_id,
            self.task.clone(),
            record,
        )
        .await;
    }

    fn build_model(
        &self,
        config: &ModelConfig,
        settings: &hermes_config::auxiliary_config::AuxiliaryTaskSettings,
        system_prompt: Option<String>,
        definitions: Vec<Value>,
        model_override: Option<&str>,
    ) -> Result<(ChatModel, String), String> {
        let main_model = config.model.clone().unwrap_or_default();
        let main_reasoning = config.reasoning_for_model(&main_model);
        let task_key = credentials::secret(&aux_api_key_env(&self.task));
        if let Some(route) = settings.route.clone() {
            let mut route: AuxiliaryRoute = route;
            if let Some(model) = model_override {
                route.model = Some(model.to_owned());
            } else if route.model.is_none() {
                route.model = settings.model.clone();
            }
            if route.api_key.is_none() {
                route.api_key = task_key;
            }
            if let Some((mut model, label)) = auxiliary::resolve_for_native(
                &self.profile_root,
                self.session_id.as_deref(),
                &route,
                &main_model,
                &config.custom_providers,
                definitions.clone(),
                system_prompt.clone(),
                &config.native,
            ) {
                if settings.reasoning_effort.is_none() {
                    model.set_reasoning(main_reasoning);
                }
                return Ok((model, label));
            }
            return Err(format!(
                "auxiliary {} route provider={:?} model={:?} could not be resolved (check config.yaml)",
                self.task, route.provider, route.model
            ));
        }

        let provider = config
            .provider
            .clone()
            .map(|provider| provider.trim().to_owned())
            .filter(|provider| !provider.is_empty() && !provider.eq_ignore_ascii_case("auto"));
        let route = AuxiliaryRoute {
            provider,
            model: model_override
                .map(str::to_owned)
                .or_else(|| settings.model.clone())
                .or_else(|| config.model.clone())
                .filter(|model| !model.trim().is_empty()),
            base_url: config.base_url.clone(),
            api_mode: config.api_mode.clone(),
            api_key: task_key.or_else(|| config.native.api_key.clone()),
            key_env: config.native.key_env.clone(),
            region: config.native.region.clone(),
            deployment: config.native.deployment.clone(),
            api_version: config.native.api_version.clone(),
            auth_mode: config.native.auth_mode.clone(),
            credentials: config.native.credentials.clone(),
            profile: config.native.profile.clone(),
            project_id: config.native.project_id.clone(),
            entra_scope: config.native.entra_scope.clone(),
        };
        let Some((mut model, label)) = auxiliary::resolve_for_native(
            &self.profile_root,
            self.session_id.as_deref(),
            &route,
            &main_model,
            &config.custom_providers,
            definitions,
            system_prompt,
            &config.native,
        ) else {
            return Err(format!(
                "auxiliary {} unavailable: no provider/key configured in the selected profile",
                self.task
            ));
        };
        if settings.reasoning_effort.is_none() {
            model.set_reasoning(main_reasoning);
        }
        Ok((model, label))
    }
}

#[async_trait::async_trait]
impl AsyncGoalJudge for AuxiliaryTaskClient {
    async fn judge_prompt(
        &self,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<String, JudgeError> {
        self.complete(Some(system_prompt), user_prompt)
            .await
            .map_err(JudgeError::transport)
    }
}

/// Convenience entry point for one one-shot auxiliary call under `task`.
pub async fn call_task_text(
    profile_root: &Path,
    session_id: Option<&str>,
    task: &str,
    system_prompt: Option<&str>,
    user_prompt: &str,
) -> Result<String, String> {
    AuxiliaryTaskClient::new(
        profile_root.to_path_buf(),
        session_id.map(str::to_owned),
        task,
    )
    .complete(system_prompt, user_prompt)
    .await
}

fn join_streamed(streamed: String, chunks: String) -> String {
    if streamed.is_empty() {
        chunks
    } else if chunks.is_empty() {
        streamed
    } else {
        format!("{streamed}{chunks}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::http::HeaderMap;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::{Value, json};

    type CapturedRequests = Arc<Mutex<Vec<(Option<String>, Value)>>>;

    #[derive(Clone)]
    struct Capture {
        requests: CapturedRequests,
    }

    #[derive(Clone)]
    struct Scripted {
        capture: Capture,
        reply: Value,
    }

    async fn respond(
        State(capture): State<Capture>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let auth = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        capture.requests.lock().unwrap().push((auth, body));
        Json(json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"role": "assistant", "content": "done"}
            }],
            "usage": {"prompt_tokens": 120, "completion_tokens": 30,
                      "prompt_tokens_details": {"cached_tokens": 20}}
        }))
    }

    async fn respond_scripted(
        State(state): State<Scripted>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let auth = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        state.capture.requests.lock().unwrap().push((auth, body));
        Json(state.reply.clone())
    }

    async fn serve_with(reply: Value) -> (String, Capture) {
        let capture = Capture {
            requests: Arc::new(Mutex::new(Vec::new())),
        };
        let app = Router::new()
            .route("/v1/chat/completions", post(respond_scripted))
            .with_state(Scripted {
                capture: capture.clone(),
                reply,
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}/v1"), capture)
    }

    async fn serve() -> (String, Capture) {
        let capture = Capture {
            requests: Arc::new(Mutex::new(Vec::new())),
        };
        let app = Router::new()
            .route("/v1/chat/completions", post(respond))
            .with_state(capture.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}/v1"), capture)
    }

    #[tokio::test]
    async fn complete_chat_forwards_tools_model_cap_temperature_and_tool_calls() {
        let (base_url, capture) = serve_with(json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "get_weather", "arguments": "{\"city\":\"London\"}"}
                    }]
                }
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let session_id = hermes_contracts::SessionId::try_from("sess-mcp-1".to_owned()).unwrap();
        let session =
            hermes_sqlite::SqliteSession::open(dir.path().to_path_buf(), session_id.clone(), false)
                .await
                .unwrap();
        drop(session);
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "model:\n  provider: custom\n  base_url: {base_url}\n  default: main-model\nauxiliary:\n  mcp:\n    provider: auto\n    model: aux-model\n    timeout: 10\n"
            ),
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(
            dir.path().to_path_buf(),
            Some(session_id.as_str().to_owned()),
            "mcp",
        );
        let reply = client
            .complete_chat(AuxiliaryChatRequest {
                messages: vec![hermes_contracts::Message::User {
                    content: "hello".to_owned(),
                }],
                system_prompt: Some("be nice".to_owned()),
                model: Some("hint-model".to_owned()),
                tools: vec![json!({
                    "type": "function",
                    "function": {
                        "name": "get_weather",
                        "description": "Weather",
                        "parameters": {
                            "type": "object",
                            "properties": {"city": {"type": "string"}},
                            "required": ["city"]
                        }
                    }
                })],
                max_tokens: Some(50),
                temperature: Some(0.25),
                timeout: Some(Duration::from_secs(5)),
            })
            .await
            .unwrap();
        assert_eq!(reply.model, "hint-model");
        assert_eq!(reply.finish_reason, "tool_calls");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].name, "get_weather");
        assert_eq!(reply.tool_calls[0].arguments, json!({"city": "London"}));
        assert_eq!(reply.usage.input_tokens, 10);
        assert_eq!(reply.usage.output_tokens, 5);
        {
            let requests = capture.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let body = &requests[0].1;
            assert_eq!(body["model"], "hint-model");
            assert_eq!(body["max_tokens"], 50);
            assert_eq!(body["temperature"], 0.25);
            assert_eq!(body["tools"][0]["function"]["name"], "get_weather");
            assert!(body["messages"].to_string().contains("be nice"));
            assert!(body["messages"].to_string().contains("hello"));
        }
        let session =
            hermes_sqlite::SqliteSession::open(dir.path().to_path_buf(), session_id, true)
                .await
                .unwrap();
        let rows = session.model_usage().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].task, "mcp");
        assert_eq!(rows[0].model, "hint-model");
        assert_eq!((rows[0].input_tokens, rows[0].output_tokens), (10, 5));
    }

    #[tokio::test]
    async fn complete_chat_timeout_is_bounded_and_redacted() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _hold = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = std::future::pending::<()>().await;
            drop(stream);
        });
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "model:\n  provider: custom\n  base_url: http://{address}/v1\n  default: main-model\n  api_key: secret-key-value\n"
            ),
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(dir.path().to_path_buf(), None, "mcp");
        let error = client
            .complete_chat(AuxiliaryChatRequest {
                messages: vec![hermes_contracts::Message::User {
                    content: "hi".to_owned(),
                }],
                timeout: Some(Duration::from_millis(40)),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(!error.contains("secret-key-value"), "{error}");
    }

    #[tokio::test]
    async fn named_custom_task_route_uses_key_cmd_and_extra_body() {
        let (base_url, capture) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "providers:\n  judge_proxy:\n    api: {base_url}\n    key_cmd: echo minted-judge-token\nauxiliary:\n  goal_judge:\n    provider: judge_proxy\n    model: judge-model\n    timeout: 10\n    extra_body: {{temperature: 0}}\n"
            ),
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(dir.path(), Some("sess-1".into()), "goal_judge");
        let reply = client
            .complete(Some("judge system"), "judge user prompt")
            .await
            .unwrap();
        assert_eq!(reply, "done");
        let requests = capture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let (auth, body) = &requests[0];
        assert_eq!(auth.as_deref(), Some("Bearer minted-judge-token"));
        assert_eq!(body["model"], "judge-model");
        assert_eq!(body["temperature"], 0);
        assert!(body["messages"].to_string().contains("judge system"));
        assert!(body["messages"].to_string().contains("judge user prompt"));
    }

    #[tokio::test]
    async fn builtin_task_route_leases_pooled_credential_and_base_url() {
        let (base_url, capture) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            crate::pool::auth_path(dir.path()),
            json!({"credential_pool": {"openrouter": [{
                "id": "k1",
                "label": "primary",
                "auth_type": "api_key",
                "priority": 0,
                "source": "manual",
                "access_token": "sk-pooled-judge",
                "base_url": base_url,
            }]}})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "auxiliary:\n  goal_judge:\n    provider: openrouter\n    model: judge-model\n    timeout: 10\n",
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(dir.path(), None, "goal_judge");
        let reply = client.complete(None, "judge prompt").await.unwrap();
        assert_eq!(reply, "done");
        let requests = capture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0.as_deref(), Some("Bearer sk-pooled-judge"));
        assert_eq!(requests[0].1["model"], "judge-model");
    }

    #[tokio::test]
    async fn auto_task_route_falls_back_to_main_route_with_model_override() {
        let (base_url, capture) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "model:\n  provider: custom\n  base_url: {base_url}\n  default: main-model\nauxiliary:\n  goal_judge:\n    provider: auto\n    model: cheap-judge\n    timeout: 10\n"
            ),
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(dir.path(), None, "goal_judge");
        let reply = client.complete(Some("system"), "user").await.unwrap();
        assert_eq!(reply, "done");
        let requests = capture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1["model"], "cheap-judge");
    }
    #[tokio::test]
    async fn complete_records_goal_judge_usage_under_task() {
        let (base_url, _capture) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        // Initialize the session store/schema, like an open CLI/RPC session would.
        let session_id = hermes_contracts::SessionId::try_from("sess-aux-1".to_owned()).unwrap();
        let session =
            hermes_sqlite::SqliteSession::open(dir.path().to_path_buf(), session_id.clone(), false)
                .await
                .unwrap();
        drop(session);
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "model:\n  provider: custom\n  base_url: {base_url}\n  default: main-model\nauxiliary:\n  goal_judge:\n    provider: auto\n    model: judge-model\n    timeout: 10\n"
            ),
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(
            dir.path().to_path_buf(),
            Some(session_id.as_str().to_owned()),
            "goal_judge",
        );
        let reply = client
            .complete(Some("system"), "judge prompt")
            .await
            .unwrap();
        assert_eq!(reply, "done");
        let session =
            hermes_sqlite::SqliteSession::open(dir.path().to_path_buf(), session_id.clone(), true)
                .await
                .unwrap();
        let rows = session.model_usage().await.unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.task, "goal_judge");
        assert_eq!(row.model, "judge-model");
        assert!(!row.billing_provider.is_empty(), "provider recorded");
        assert_eq!(
            (
                row.api_call_count,
                row.input_tokens,
                row.output_tokens,
                row.cache_read_tokens
            ),
            (1, 100, 30, 20)
        );
        // Auxiliary accounting never touches the session's own counters.
        let totals = session.usage_totals().await.unwrap();
        assert_eq!((totals.api_call_count, totals.input_tokens), (0, 0));
    }
}
