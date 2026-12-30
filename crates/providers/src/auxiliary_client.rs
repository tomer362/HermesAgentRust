//! Production one-shot auxiliary task calls (`auxiliary.<task>` → `call_llm(task=...)`).
//!
//! Goal judging, `/loop --until`, `/goal draft` and MCP sampling share this client. It resolves
//! the task's `provider/model/base_url/api_key/key_env/api_mode` route through [`crate::auxiliary`]
//! (named custom providers with `key_cmd`/TLS/affinity, OAuth providers, builtin credential pools
//! and environment credentials), layers plugin-registered task defaults / `inherit_from` read at
//! call time (`hermes_config::auxiliary_task`), falls back to the profile's main route with a task
//! model override, applies `extra_body`/`reasoning_effort`/`max_tokens`, tries configured
//! `fallback_chain` candidates with bounded transient retry/backoff on the remaining per-call
//! deadline, and bounds each call with `auxiliary.<task>.timeout`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_config::auxiliary_config::{
    AuxiliaryFallbackEntry, AuxiliaryTaskSettings, task_settings_for_profile_with_plugins,
};
use hermes_config::auxiliary_task::PluginAuxiliaryTask;
use hermes_config::credentials;
use hermes_config::model::{AuxiliaryRoute, ModelConfig, ReasoningConfig};
use hermes_config::profile_config::read_config;
use hermes_config::secret_refs::aux_api_key_env;
use hermes_contracts::{Message, ModelReply, SessionId, TokenUsage, ToolCall};
use hermes_runtime::AdapterError;
use hermes_runtime::Model as _;
use hermes_runtime::auxiliary_hooks::{
    AuxCallBase, AuxCallOutcome, AuxCallRequest, AuxiliaryCallObserver, POST_AUXILIARY_CALL,
    PRE_AUXILIARY_CALL, build_post_auxiliary_payload, build_pre_auxiliary_payload,
    invoke_observer_fail_open,
};
use hermes_runtime::goal::{AsyncGoalJudge, JudgeError};
use serde_json::{Value, json};

use crate::auxiliary;
use crate::auxiliary_recovery::{self, FailureClass, RetryPolicy};
use crate::auxiliary_structured_output;
use crate::model::ChatModel;

const DEFAULT_AUX_TIMEOUT_SECONDS: f64 = 30.0;
/// `DEFAULT_JUDGE_MAX_TOKENS` in upstream `hermes_cli/goals.py`: the judge and contract draft
/// share the `goal_judge` task route, whose one-line JSON verdict needs room for hidden reasoning.
const GOAL_JUDGE_DEFAULT_MAX_TOKENS: u64 = 4096;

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
    /// Per-call output cap; wins over `auxiliary.<task>.max_tokens`.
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
#[derive(Clone)]
pub struct AuxiliaryTaskClient {
    profile_root: PathBuf,
    session_id: Option<String>,
    task: String,
    /// Plugin auxiliary-task registrations for read-time defaults/`inherit_from` resolution.
    plugin_tasks: BTreeMap<String, PluginAuxiliaryTask>,
    /// Optional test/host override for the transient retry ladder.
    retry_policy: Option<RetryPolicy>,
    /// Optional observer for `pre_auxiliary_call` / `post_auxiliary_call` (fail-open).
    aux_hooks: Option<std::sync::Arc<dyn AuxiliaryCallObserver>>,
}

impl std::fmt::Debug for AuxiliaryTaskClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuxiliaryTaskClient")
            .field("profile_root", &self.profile_root)
            .field("session_id", &self.session_id)
            .field("task", &self.task)
            .field(
                "plugin_tasks",
                &self.plugin_tasks.keys().collect::<Vec<_>>(),
            )
            .field("retry_policy", &self.retry_policy.is_some())
            .field("aux_hooks", &self.aux_hooks.is_some())
            .finish()
    }
}

impl AuxiliaryTaskClient {
    pub fn new(profile_root: impl Into<PathBuf>, session_id: Option<String>, task: &str) -> Self {
        Self {
            profile_root: profile_root.into(),
            session_id,
            task: task.to_owned(),
            plugin_tasks: BTreeMap::new(),
            retry_policy: None,
            aux_hooks: None,
        }
    }

    /// Attach an observer for `pre_auxiliary_call` / `post_auxiliary_call`; events fire once
    /// per physical provider attempt (retries and fallback candidates included) and fail open.
    #[must_use]
    pub fn with_aux_hooks(mut self, observer: std::sync::Arc<dyn AuxiliaryCallObserver>) -> Self {
        self.aux_hooks = Some(observer);
        self
    }

    /// Supply plugin-registered auxiliary tasks (`PluginHost::auxiliary_task_registrations`) so
    /// a plugin task's declared defaults and `inherit_from` base resolve on production calls.
    #[must_use]
    pub fn with_plugin_tasks(
        mut self,
        tasks: impl IntoIterator<Item = PluginAuxiliaryTask>,
    ) -> Self {
        self.plugin_tasks = tasks
            .into_iter()
            .map(|task| (task.key.clone(), task))
            .collect();
        self
    }

    /// Override the transient retry/backoff policy (deterministic tests and embedders).
    #[must_use]
    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry_policy = Some(policy);
        self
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
        let settings = self.settings(&raw)?;
        let max_tokens = settings
            .max_tokens
            .or_else(|| (self.task == "goal_judge").then_some(GOAL_JUDGE_DEFAULT_MAX_TOKENS));
        let messages = [Message::User {
            content: user_prompt.to_owned(),
        }];
        let completed = self
            .execute(
                &config,
                &settings,
                CallMode::Text {
                    messages: &messages,
                },
                system_prompt.map(str::to_owned),
                Vec::new(),
                None,
                settings.extra_body.clone(),
                None,
                max_tokens,
            )
            .await?;
        match completed.raw {
            RawResult::Text { text, .. } => Ok(text),
            RawResult::Chat { .. } => unreachable!("text mode returns text"),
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
        let settings = self.settings(&raw)?;
        let mut extra_body = settings
            .extra_body
            .clone()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        if let Some(temperature) = request.temperature {
            extra_body.insert("temperature".to_owned(), json!(temperature));
        }
        let extra_body = (!extra_body.is_empty()).then_some(Value::Object(extra_body));
        let max_tokens = request.max_tokens.or(settings.max_tokens);
        let completed = self
            .execute(
                &config,
                &settings,
                CallMode::Chat {
                    messages: &request.messages,
                },
                request.system_prompt.clone(),
                request.tools.clone(),
                request.model.as_deref(),
                extra_body,
                request.timeout,
                max_tokens,
            )
            .await?;
        let RawResult::Chat {
            reply,
            streamed,
            usage,
        } = completed.raw
        else {
            unreachable!("chat mode returns a structured reply");
        };
        let model_name = completed.model_name;
        let usage = usage.unwrap_or_default();
        let mut reply = match reply {
            ModelReply::Text { chunks, .. } => {
                let chunks = chunks.concat();
                let text = join_streamed(streamed, chunks);
                AuxiliaryChatReply {
                    model: model_name,
                    provider: completed.provider.clone(),
                    text: Some(text),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".to_owned(),
                    usage,
                }
            }
            ModelReply::ToolCalls { calls, content, .. } => AuxiliaryChatReply {
                model: model_name,
                provider: completed.provider.clone(),
                text: content,
                tool_calls: calls,
                finish_reason: "tool_calls".to_owned(),
                usage,
            },
            ModelReply::Truncated { text, .. } => AuxiliaryChatReply {
                model: model_name,
                provider: completed.provider.clone(),
                text: Some(join_streamed(streamed, text)),
                tool_calls: Vec::new(),
                finish_reason: "length".to_owned(),
                usage,
            },
        };
        if reply.text.is_none() && reply.tool_calls.is_empty() {
            reply.text = Some(String::new());
        }
        Ok(reply)
    }

    fn settings(&self, raw: &str) -> Result<AuxiliaryTaskSettings, String> {
        task_settings_for_profile_with_plugins(
            &self.profile_root,
            raw,
            &self.task,
            &self.plugin_tasks,
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute(
        &self,
        config: &ModelConfig,
        settings: &AuxiliaryTaskSettings,
        mode: CallMode<'_>,
        system_prompt: Option<String>,
        definitions: Vec<Value>,
        model_override: Option<&str>,
        extra_body: Option<Value>,
        timeout_override: Option<Duration>,
        max_tokens: Option<u64>,
    ) -> Result<CallResult, String> {
        let main_model = config.model.clone().unwrap_or_default();
        let main_reasoning = config.reasoning_for_model(&main_model);
        let policy = self
            .retry_policy
            .unwrap_or_else(|| RetryPolicy::from_settings(settings));
        let base_timeout = timeout_override.unwrap_or_else(|| {
            Duration::from_secs_f64(
                settings
                    .timeout_seconds
                    .unwrap_or(DEFAULT_AUX_TIMEOUT_SECONDS)
                    .max(0.001),
            )
        });
        let default_name = model_override
            .map(str::to_owned)
            .or_else(|| settings.model.clone())
            .or_else(|| config.model.clone())
            .unwrap_or_else(|| "unknown".to_owned());

        #[allow(clippy::large_enum_variant)]
        enum Candidate {
            Primary { model: ChatModel, label: String },
            Fallback(AuxiliaryFallbackEntry),
        }
        let mut candidates = Vec::new();
        let mut first_error = None;
        match self.build_model(
            config,
            settings,
            system_prompt.clone(),
            definitions.clone(),
            model_override,
        ) {
            Ok((model, label)) => candidates.push(Candidate::Primary { model, label }),
            Err(error) => first_error = Some(error),
        }
        for entry in &settings.fallback_chain {
            candidates.push(Candidate::Fallback(entry.clone()));
        }

        for candidate in candidates {
            let (model, label, timeout) = match candidate {
                Candidate::Primary { model, label } => (model, label, base_timeout),
                Candidate::Fallback(entry) => {
                    let Some((model, label)) = self.build_fallback_model(
                        config,
                        &entry,
                        system_prompt.clone(),
                        definitions.clone(),
                    ) else {
                        continue;
                    };
                    let timeout = entry
                        .timeout_seconds
                        .map(|seconds| Duration::from_secs_f64(seconds.max(0.001)))
                        .unwrap_or(base_timeout);
                    (model, label, timeout)
                }
            };
            let model = configure_model(
                model,
                Some(&label),
                settings,
                main_reasoning.clone(),
                extra_body.as_ref(),
                max_tokens,
                &self.task,
            );
            match self
                .run_candidate(
                    model,
                    label,
                    timeout,
                    &mode,
                    &policy,
                    &default_name,
                    system_prompt.as_deref(),
                    &definitions,
                    max_tokens,
                )
                .await
            {
                Ok(completed) => return Ok(completed),
                Err(failure) => {
                    if first_error.is_none() {
                        first_error = Some(failure.message);
                    }
                    if !failure.class.fallback_eligible() {
                        break;
                    }
                }
            }
        }
        Err(first_error.unwrap_or_else(|| {
            format!(
                "auxiliary {} unavailable: no provider/key configured in the selected profile",
                self.task
            )
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_candidate(
        &self,
        mut model: ChatModel,
        label: String,
        timeout: Duration,
        mode: &CallMode<'_>,
        policy: &RetryPolicy,
        default_name: &str,
        system_prompt: Option<&str>,
        definitions: &[Value],
        max_tokens: Option<u64>,
    ) -> Result<CallResult, AttemptFailure> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut transient_attempts = 0_u8;
        let mut rate_limit_attempts = 0_u8;
        let mut stripped_structured_output = false;
        let mut attempt_index: u32 = 0;
        let hook_route = model.billing_route();
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(AttemptFailure {
                    message: self.timeout_message(timeout),
                    class: FailureClass::Transient,
                });
            }
            let model_label = model
                .name()
                .map(str::to_owned)
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| default_name.to_owned());
            let started_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0.0, |elapsed| elapsed.as_secs_f64());
            let messages = wire_messages(match mode {
                CallMode::Text { messages } | CallMode::Chat { messages } => messages,
            });
            let base = AuxCallBase::new(&self.task, &model_label, &label, "chat_completions")
                .with_request_id(format!("aux-{}-{}", self.task, uuid::Uuid::new_v4()))
                .with_retry_count(attempt_index)
                .with_base_url(
                    hook_route
                        .as_ref()
                        .map_or(String::new(), |route| route.base_url.clone()),
                )
                .with_started_at(started_at)
                .with_message_count(messages.len());
            let request = AuxCallRequest {
                messages: messages.clone(),
                system_prompt: system_prompt.unwrap_or("").to_owned(),
                tool_count: definitions.len(),
                max_tokens,
                body: Some(json!({
                    "model": model_label,
                    "messages": messages,
                    "tools": definitions,
                })),
            };
            let observer = self.aux_hooks.clone();
            if let Some(observer) = &observer {
                invoke_observer_fail_open(
                    observer,
                    PRE_AUXILIARY_CALL,
                    build_pre_auxiliary_payload(&base, &request),
                );
            }
            let finish_hooks =
                |outcome: AuxCallOutcome,
                 observer: &Option<std::sync::Arc<dyn AuxiliaryCallObserver>>| {
                    if let Some(observer) = observer {
                        let ended_at = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(started_at, |elapsed| elapsed.as_secs_f64());
                        invoke_observer_fail_open(
                            observer,
                            POST_AUXILIARY_CALL,
                            build_post_auxiliary_payload(&base, ended_at, &outcome),
                        );
                    }
                };
            let outcome =
                tokio::time::timeout_at(deadline, perform_attempt(&mut model, mode)).await;
            match outcome {
                Err(_) => {
                    finish_hooks(
                        AuxCallOutcome::error("TimeoutError", &self.timeout_message(timeout)),
                        &observer,
                    );
                    return Err(AttemptFailure {
                        message: self.timeout_message(timeout),
                        class: FailureClass::Transient,
                    });
                }
                Ok(Ok(raw)) => {
                    let outcome = raw_hook_outcome(&raw);
                    finish_hooks(outcome, &observer);
                    let model_name = model
                        .name()
                        .map(str::to_owned)
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| default_name.to_owned());
                    if let Some(usage) = raw.usage() {
                        self.record_usage(&model, &label, usage).await;
                    }
                    return Ok(CallResult {
                        raw,
                        model_name,
                        provider: label.clone(),
                    });
                }
                Ok(Err(error)) => {
                    finish_hooks(
                        AuxCallOutcome::error("AdapterError", &error.to_string()),
                        &observer,
                    );
                    attempt_index = attempt_index.saturating_add(1);
                    // Parameter repair: a provider 400/422 rejecting the structured-output
                    // format retries once without `response_format`; a capability rejection is
                    // remembered per route/model so later calls omit it up front.
                    if !stripped_structured_output
                        && auxiliary_structured_output::is_structured_output_rejection(&*error)
                        && let Some(removed) = model.take_extra_body_key("response_format")
                    {
                        stripped_structured_output = true;
                        let route = model.billing_route();
                        let route_provider = route.as_ref().map(|route| route.provider.clone());
                        let route_base = route
                            .as_ref()
                            .map(|route| route.base_url.clone())
                            .unwrap_or_default();
                        let route_provider = if route_provider
                            .as_deref()
                            .is_none_or(|provider| provider.trim().is_empty())
                        {
                            model.provider().map(str::to_owned)
                        } else {
                            route_provider
                        };
                        let format_type = removed.get("type").and_then(Value::as_str).unwrap_or("");
                        let error_text = auxiliary_recovery::model_failure(&*error)
                            .and_then(|failure| failure.body.as_deref())
                            .map(str::to_owned)
                            .unwrap_or_else(|| error.to_string());
                        let model_name = model
                            .name()
                            .map(str::to_owned)
                            .filter(|name| !name.trim().is_empty())
                            .unwrap_or_else(|| default_name.to_owned());
                        auxiliary_structured_output::remember_structured_output_rejection(
                            route_provider.as_deref(),
                            &route_base,
                            &model_name,
                            format_type,
                            &error_text,
                        );
                        continue;
                    }
                    let class = auxiliary_recovery::classify_error(&*error);
                    let max_retries = policy.retries_for(&self.task, class);
                    let used = match class {
                        FailureClass::RateLimit => &mut rate_limit_attempts,
                        _ => &mut transient_attempts,
                    };
                    if *used < max_retries {
                        *used += 1;
                        let delay = policy.delay(*used);
                        if delay > Duration::ZERO {
                            let wake = tokio::time::Instant::now() + delay;
                            if wake >= deadline {
                                return Err(AttemptFailure {
                                    message: error.to_string(),
                                    class,
                                });
                            }
                            tokio::time::sleep_until(wake).await;
                        }
                        continue;
                    }
                    return Err(AttemptFailure {
                        message: error.to_string(),
                        class,
                    });
                }
            }
        }
    }

    fn timeout_message(&self, timeout: Duration) -> String {
        format!(
            "auxiliary {} call timed out after {:.1}s",
            self.task,
            timeout.as_secs_f64()
        )
    }

    /// Best-effort accounting for one auxiliary task call: a `session_model_usage` delta under
    /// this client's task (the session counters and route stay untouched).
    async fn record_usage(&self, model: &ChatModel, provider_label: &str, usage: TokenUsage) {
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

    fn build_fallback_model(
        &self,
        config: &ModelConfig,
        entry: &AuxiliaryFallbackEntry,
        system_prompt: Option<String>,
        definitions: Vec<Value>,
    ) -> Option<(ChatModel, String)> {
        let main_model = config.model.clone().unwrap_or_default();
        auxiliary::resolve_for_native_with_headers(
            &self.profile_root,
            self.session_id.as_deref(),
            &entry.route,
            &main_model,
            &config.custom_providers,
            definitions,
            system_prompt,
            &config.native,
            &config.default_headers,
        )
    }

    fn build_model(
        &self,
        config: &ModelConfig,
        settings: &AuxiliaryTaskSettings,
        system_prompt: Option<String>,
        definitions: Vec<Value>,
        model_override: Option<&str>,
    ) -> Result<(ChatModel, String), String> {
        let main_model = config.model.clone().unwrap_or_default();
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
            if let Some((model, label)) = auxiliary::resolve_for_native_with_headers(
                &self.profile_root,
                self.session_id.as_deref(),
                &route,
                &main_model,
                &config.custom_providers,
                definitions.clone(),
                system_prompt.clone(),
                &config.native,
                &config.default_headers,
            ) {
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
        let Some((model, label)) = auxiliary::resolve_for_native_with_headers(
            &self.profile_root,
            self.session_id.as_deref(),
            &route,
            &main_model,
            &config.custom_providers,
            definitions,
            system_prompt,
            &config.native,
            &config.default_headers,
        ) else {
            return Err(format!(
                "auxiliary {} unavailable: no provider/key configured in the selected profile",
                self.task
            ));
        };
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

fn configure_model(
    mut model: ChatModel,
    provider: Option<&str>,
    settings: &AuxiliaryTaskSettings,
    main_reasoning: Option<ReasoningConfig>,
    extra_body: Option<&Value>,
    max_tokens: Option<u64>,
    task: &str,
) -> ChatModel {
    if let Some(extra_body) = extra_body
        && extra_body
            .as_object()
            .is_none_or(|object| !object.is_empty())
    {
        let route = model.billing_route();
        let model_name = model.name().unwrap_or_default().to_owned();
        let route_provider = route
            .as_ref()
            .map(|route| route.provider.as_str())
            .filter(|provider| !provider.trim().is_empty())
            .or(provider);
        let base_url = route.as_ref().map_or("", |route| route.base_url.as_str());
        let mut extra_body = auxiliary_structured_output::without_unsupported_response_format(
            extra_body.clone(),
            route_provider,
            base_url,
            Some(&model_name),
            Some(task),
        );
        crate::request_policy::apply_temperature_policy(
            &mut extra_body,
            provider,
            base_url,
            &model_name,
        );
        model = model.with_extra_body(Some(extra_body));
    }
    match settings.reasoning_effort.clone() {
        Some(reasoning) => model.set_reasoning(Some(reasoning)),
        None => model.set_reasoning(main_reasoning),
    }
    model.set_max_output_tokens(max_tokens);
    model
}

enum CallMode<'a> {
    Text { messages: &'a [Message] },
    Chat { messages: &'a [Message] },
}

enum RawResult {
    Text {
        text: String,
        usage: Option<TokenUsage>,
    },
    Chat {
        reply: ModelReply,
        streamed: String,
        usage: Option<TokenUsage>,
    },
}

impl RawResult {
    fn usage(&self) -> Option<TokenUsage> {
        match self {
            Self::Text { usage, .. } | Self::Chat { usage, .. } => *usage,
        }
    }
}

struct CallResult {
    raw: RawResult,
    model_name: String,
    provider: String,
}

struct AttemptFailure {
    message: String,
    class: FailureClass,
}

fn wire_messages(messages: &[Message]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| serde_json::to_value(message).unwrap_or_else(|_| json!({})))
        .collect()
}

fn raw_hook_outcome(raw: &RawResult) -> AuxCallOutcome {
    let usage = raw.usage();
    match raw {
        RawResult::Text { text, .. } => AuxCallOutcome {
            finish_reason: Some("stop".into()),
            response_model: None,
            usage,
            response: Some(json!({"content": text})),
            assistant_content_chars: text.chars().count(),
            ..AuxCallOutcome::default()
        },
        RawResult::Chat {
            reply, streamed, ..
        } => match reply {
            ModelReply::Text { chunks, .. } => {
                let text = join_streamed(streamed.clone(), chunks.concat());
                AuxCallOutcome {
                    finish_reason: Some("stop".into()),
                    usage,
                    response: Some(json!({"content": text})),
                    assistant_content_chars: text.chars().count(),
                    ..AuxCallOutcome::default()
                }
            }
            ModelReply::ToolCalls { calls, content, .. } => {
                let content = content.clone().unwrap_or_default();
                AuxCallOutcome {
                    finish_reason: Some("tool_calls".into()),
                    usage,
                    response: Some(json!({"content": content, "tool_calls": calls})),
                    assistant_content_chars: content.chars().count(),
                    assistant_tool_call_count: calls.len(),
                    ..AuxCallOutcome::default()
                }
            }
            ModelReply::Truncated { text, .. } => {
                let text = join_streamed(streamed.clone(), text.clone());
                AuxCallOutcome {
                    finish_reason: Some("length".into()),
                    usage,
                    response: Some(json!({"content": text})),
                    assistant_content_chars: text.chars().count(),
                    ..AuxCallOutcome::default()
                }
            }
        },
    }
}

async fn perform_attempt(
    model: &mut ChatModel,
    mode: &CallMode<'_>,
) -> Result<RawResult, AdapterError> {
    match mode {
        CallMode::Text { messages } => {
            let (text, usage) = hermes_runtime::complete_text(model, messages).await?;
            Ok(RawResult::Text { text, usage })
        }
        CallMode::Chat { messages } => {
            let (reply, streamed, usage) =
                hermes_runtime::complete_model_reply(model, messages).await?;
            Ok(RawResult::Chat {
                reply,
                streamed,
                usage,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use std::collections::VecDeque;

    use axum::extract::{Form, State};
    use axum::http::{HeaderMap, StatusCode};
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

    #[derive(Clone)]
    struct ScriptedSequence {
        capture: Capture,
        replies: Arc<Mutex<VecDeque<(u16, Value)>>>,
    }

    async fn respond_sequence(
        State(state): State<ScriptedSequence>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        let auth = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        state.capture.requests.lock().unwrap().push((auth, body));
        let (status, reply) = state
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                (
                    200,
                    json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {"role": "assistant", "content": "done"}
                        }],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                    }),
                )
            });
        (StatusCode::from_u16(status).unwrap(), Json(reply))
    }

    async fn serve_sequence(replies: Vec<(u16, Value)>) -> (String, Capture) {
        let capture = Capture {
            requests: Arc::new(Mutex::new(Vec::new())),
        };
        let app = Router::new()
            .route("/v1/chat/completions", post(respond_sequence))
            .with_state(ScriptedSequence {
                capture: capture.clone(),
                replies: Arc::new(Mutex::new(replies.into())),
            });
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
    async fn structured_output_rejection_retries_once_and_remembers_capability() {
        let (base_url, capture) = serve_sequence(vec![
            (
                400,
                json!({"error": {"message": "This response_format type is unavailable now"}}),
            ),
            (
                200,
                json!({
                    "choices": [{
                        "finish_reason": "stop",
                        "message": {"role": "assistant", "content": "compliance ok"}
                    }],
                    "usage": {"prompt_tokens": 5, "completion_tokens": 2}
                }),
            ),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "providers:\n  judge_proxy:\n    api: {base_url}\n    key_cmd: echo minted-judge-token\nauxiliary:\n  goal_judge:\n    provider: judge_proxy\n    model: judge-model\n    timeout: 10\n    extra_body: {{response_format: {{type: json_schema, json_schema: {{name: x, schema: {{type: object}}}}}}}}\n"
            ),
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(dir.path(), None, "goal_judge");
        assert_eq!(
            client.complete(None, "judge").await.unwrap(),
            "compliance ok"
        );
        {
            let requests = capture.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert!(requests[0].1.get("response_format").is_some());
            assert!(requests[1].1.get("response_format").is_none());
        }
        // The capability rejection is remembered per route/model: a later call omits the field
        // before the first request instead of paying another guaranteed 400.
        assert_eq!(client.complete(None, "judge").await.unwrap(), "done");
        {
            let requests = capture.requests.lock().unwrap();
            assert_eq!(requests.len(), 3);
            assert!(requests[2].1.get("response_format").is_none());
        }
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

    #[tokio::test]
    async fn auxiliary_requests_carry_model_headers_and_fixed_temperature_policy() {
        #[derive(Clone)]
        struct HeaderCapture {
            requests: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
        }
        async fn capture_headers(
            State(state): State<HeaderCapture>,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> Json<Value> {
            state.requests.lock().unwrap().push((headers, body));
            Json(json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "done"}
                }]
            }))
        }
        let capture = HeaderCapture {
            requests: Arc::new(Mutex::new(Vec::new())),
        };
        let app = Router::new()
            .route("/v1/chat/completions", post(capture_headers))
            .with_state(capture.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let base_url = format!("http://{address}/v1");
        let dir = tempfile::tempdir().unwrap();
        let write_config = |model: &str| {
            std::fs::write(
                dir.path().join("config.yaml"),
                format!(
                    "model:\n  provider: custom\n  base_url: {base_url}\n  default: {model}\n  default_headers:\n    X-Team: blue\n    X-Title: Custom\nauxiliary:\n  mcp:\n    provider: auto\n    model: {model}\n    timeout: 10\n"
                ),
            )
            .unwrap();
        };

        // Kimi models manage sampling server-side: temperature is omitted even when requested.
        write_config("kimi-k3");
        let client = AuxiliaryTaskClient::new(dir.path(), None, "mcp");
        client
            .complete_chat(AuxiliaryChatRequest {
                messages: vec![hermes_contracts::Message::User {
                    content: "hello".to_owned(),
                }],
                temperature: Some(0.4),
                ..Default::default()
            })
            .await
            .unwrap();

        // Arcee Trinity Large Thinking is pinned to 0.5 even if the caller asks for another value.
        write_config("trinity-large-thinking");
        let client = AuxiliaryTaskClient::new(dir.path(), None, "mcp");
        client
            .complete_chat(AuxiliaryChatRequest {
                messages: vec![hermes_contracts::Message::User {
                    content: "hello".to_owned(),
                }],
                temperature: Some(0.9),
                ..Default::default()
            })
            .await
            .unwrap();

        let requests = capture.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0].1.get("temperature").is_none(),
            "{:?}",
            requests[0].1
        );
        assert_eq!(requests[1].1["temperature"], 0.5);
        for (headers, _) in requests.iter() {
            assert_eq!(
                headers.get("x-team").and_then(|v| v.to_str().ok()),
                Some("blue")
            );
            assert_eq!(
                headers.get("x-title").and_then(|v| v.to_str().ok()),
                Some("Custom")
            );
        }
    }

    #[tokio::test]
    async fn task_max_tokens_is_sent_and_request_override_wins() {
        let (base_url, capture) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "auxiliary:\n  mcp:\n    provider: auto\n    model: aux-model\n    max_tokens: 256\n    timeout: 10\nmodel:\n  provider: custom\n  base_url: {base_url}\n  default: main-model\n"
            ),
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(dir.path(), None, "mcp");
        let reply = client
            .complete_chat(AuxiliaryChatRequest {
                messages: vec![hermes_contracts::Message::User {
                    content: "hello".to_owned(),
                }],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(reply.text.as_deref(), Some("done"));
        let reply = client
            .complete_chat(AuxiliaryChatRequest {
                messages: vec![hermes_contracts::Message::User {
                    content: "again".to_owned(),
                }],
                max_tokens: Some(50),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(reply.text.as_deref(), Some("done"));
        let requests = capture.requests.lock().unwrap();
        assert_eq!(requests[0].1["max_tokens"], 256);
        assert_eq!(requests[1].1["max_tokens"], 50);
    }

    #[tokio::test]
    async fn goal_judge_defaults_to_4096_max_tokens_and_task_setting_overrides() {
        let (base_url, capture) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "auxiliary:\n  goal_judge:\n    provider: custom\n    model: judge-model\n    base_url: {base_url}\n    timeout: 10\n"
            ),
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(dir.path(), None, "goal_judge");
        assert_eq!(client.complete(None, "judge").await.unwrap(), "done");
        assert_eq!(capture.requests.lock().unwrap()[0].1["max_tokens"], 4096);

        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "auxiliary:\n  goal_judge:\n    provider: custom\n    model: judge-model\n    base_url: {base_url}\n    max_tokens: 512\n    timeout: 10\n"
            ),
        )
        .unwrap();
        assert_eq!(client.complete(None, "judge").await.unwrap(), "done");
        assert_eq!(capture.requests.lock().unwrap()[1].1["max_tokens"], 512);
    }

    #[tokio::test]
    async fn fallback_chain_is_resolved_in_order_and_records_the_successful_model() {
        let (primary_url, primary) =
            serve_sequence(vec![(500, json!({"error": {"message": "primary down"}}))]).await;
        let (backup_url, backup) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        let session_id = hermes_contracts::SessionId::try_from("sess-fallback".to_owned()).unwrap();
        let session =
            hermes_sqlite::SqliteSession::open(dir.path().to_path_buf(), session_id.clone(), false)
                .await
                .unwrap();
        drop(session);
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "auxiliary:\n  transient_retries: 0\n  goal_judge:\n    provider: custom\n    model: primary-model\n    base_url: {primary_url}\n    timeout: 5\n    fallback_chain:\n      - provider: custom\n        model: backup-model\n        base_url: {backup_url}\n        timeout: 5\n"
            ),
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(
            dir.path().to_path_buf(),
            Some(session_id.as_str().to_owned()),
            "goal_judge",
        );
        assert_eq!(client.complete(None, "judge").await.unwrap(), "done");
        {
            let primary = primary.requests.lock().unwrap();
            assert_eq!(primary.len(), 1);
            assert_eq!(primary[0].1["model"], "primary-model");
            let backup = backup.requests.lock().unwrap();
            assert_eq!(backup.len(), 1);
            assert_eq!(backup[0].1["model"], "backup-model");
            assert_eq!(backup[0].1["max_tokens"], 4096);
        }
        let session =
            hermes_sqlite::SqliteSession::open(dir.path().to_path_buf(), session_id.clone(), true)
                .await
                .unwrap();
        let rows = session.model_usage().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].task, "goal_judge");
        assert_eq!(rows[0].model, "backup-model");
    }

    #[tokio::test]
    async fn fallback_chain_handles_unavailable_primary_and_stops_on_request_rejection() {
        let (backup_url, backup) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "auxiliary:\n  transient_retries: 0\n  goal_judge:\n    provider: no-such-provider\n    model: primary-model\n    timeout: 5\n    fallback_chain:\n      - provider: custom\n        model: backup-model\n        base_url: {backup_url}\n"
            ),
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(dir.path(), None, "goal_judge");
        assert_eq!(client.complete(None, "judge").await.unwrap(), "done");
        assert_eq!(
            backup.requests.lock().unwrap()[0].1["model"],
            "backup-model"
        );

        let (primary_url, primary) = serve_sequence(vec![(
            400,
            json!({"error": {"message": "unsupported parameter"}}),
        )])
        .await;
        let (unused_url, unused) = serve().await;
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "auxiliary:\n  transient_retries: 2\n  goal_judge:\n    provider: custom\n    model: primary-model\n    base_url: {primary_url}\n    timeout: 5\n    fallback_chain:\n      - provider: custom\n        model: backup-model\n        base_url: {unused_url}\n"
            ),
        )
        .unwrap();
        let error = client.complete(None, "judge").await.unwrap_err();
        assert!(error.contains("400"), "{error}");
        assert_eq!(primary.requests.lock().unwrap().len(), 1);
        assert!(unused.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn transient_5xx_retries_on_the_same_provider_yield_then_succeeds() {
        let (base_url, capture) = serve_sequence(vec![
            (503, json!({"error": {"message": "busy"}})),
            (503, json!({"error": {"message": "still busy"}})),
            (
                200,
                json!({
                    "choices": [{
                        "finish_reason": "stop",
                        "message": {"role": "assistant", "content": "recovered"}
                    }]
                }),
            ),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "auxiliary:\n  transient_retries: 2\n  mcp:\n    provider: custom\n    model: aux-model\n    base_url: {base_url}\n    timeout: 10\n"
            ),
        )
        .unwrap();
        let client =
            AuxiliaryTaskClient::new(dir.path(), None, "mcp").with_retry_policy(RetryPolicy {
                backoff_base: Duration::ZERO,
                ..RetryPolicy::default()
            });
        assert_eq!(client.complete(None, "hello").await.unwrap(), "recovered");
        assert_eq!(capture.requests.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn plugin_task_defaults_and_inheritance_apply_to_production_client_calls() {
        let (base_url, capture) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "plugins:\n  entries:\n    plug:\n      llm:\n        allow_task_override: true\nauxiliary:\n  compression:\n    provider: custom\n    model: base-model\n    base_url: {base_url}\n    max_tokens: 77\n    timeout: 30\n"
            ),
        )
        .unwrap();
        let mut registered = BTreeMap::new();
        let plugin_task = hermes_config::auxiliary_task::build_plugin_auxiliary_task(
            "plug",
            "plug",
            "plug_aux",
            "Plug Aux",
            "d",
            Some(
                json!({"timeout": 9, "extra_body": {"user": "plug"}})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
            Some("compression"),
            &registered,
        )
        .unwrap();
        registered.insert("plug_aux".to_owned(), plugin_task.clone());
        let client = AuxiliaryTaskClient::new(dir.path(), None, "plug_aux")
            .with_plugin_tasks(vec![plugin_task]);
        assert_eq!(client.complete(None, "hello").await.unwrap(), "done");
        {
            let requests = capture.requests.lock().unwrap();
            let body = &requests[0].1;
            assert_eq!(body["model"], "base-model");
            assert_eq!(body["max_tokens"], 77);
            assert_eq!(body["user"], "plug");
        }
        // Read-time inheritance follows the base task without rebuilding the client.
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "plugins:\n  entries:\n    plug:\n      llm:\n        allow_task_override: true\nauxiliary:\n  compression:\n    provider: custom\n    model: base-model-2\n    base_url: {base_url}\n    max_tokens: 77\n    timeout: 30\n"
            ),
        )
        .unwrap();
        assert_eq!(client.complete(None, "hello").await.unwrap(), "done");
        assert_eq!(
            capture.requests.lock().unwrap()[1].1["model"],
            "base-model-2"
        );
    }

    #[derive(Clone)]
    struct OAuthState {
        refreshes: Arc<Mutex<Vec<String>>>,
        auth_seen: Arc<Mutex<Vec<String>>>,
        attempts: Arc<Mutex<usize>>,
    }

    async fn oauth_token(
        State(state): State<OAuthState>,
        headers: HeaderMap,
        Form(_form): Form<Vec<(String, String)>>,
    ) -> Json<Value> {
        let presented = headers
            .get("x-nous-refresh-token")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned();
        state.refreshes.lock().unwrap().push(presented);
        let count = state.refreshes.lock().unwrap().len();
        Json(json!({
            "access_token": format!("refreshed-{count}"),
            "refresh_token": format!("refresh-{count}"),
            "expires_in": 3600,
            "token_type": "Bearer",
        }))
    }

    async fn oauth_chat(
        State(state): State<OAuthState>,
        headers: HeaderMap,
        Json(_body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        let auth = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned();
        state.auth_seen.lock().unwrap().push(auth.clone());
        let mut attempts = state.attempts.lock().unwrap();
        *attempts += 1;
        if auth.contains("stale-opaque-token") {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": {"message": "unauthorized"}})),
            );
        }
        (
            StatusCode::OK,
            Json(json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "oauth done"}
                }],
                "usage": {"prompt_tokens": 11, "completion_tokens": 3}
            })),
        )
    }

    async fn serve_oauth() -> (String, OAuthState) {
        let state = OAuthState {
            refreshes: Arc::new(Mutex::new(Vec::new())),
            auth_seen: Arc::new(Mutex::new(Vec::new())),
            attempts: Arc::new(Mutex::new(0)),
        };
        let app = Router::new()
            .route("/api/oauth/token", post(oauth_token))
            .route("/v1/chat/completions", post(oauth_chat))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}"), state)
    }

    #[tokio::test]
    async fn stored_oauth_token_refreshes_after_401_and_retries_the_same_route() {
        let (base, state) = serve_oauth().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("auth.json"),
            json!({
                "providers": {
                    "nous": {
                        "access_token": "stale-opaque-token",
                        "refresh_token": "old-refresh",
                        "portal_base_url": base,
                        "inference_base_url": format!("{base}/v1")
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "auxiliary:\n  goal_judge:\n    provider: nous\n    model: nous-model\n    timeout: 10\n",
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(dir.path(), None, "goal_judge");
        assert_eq!(client.complete(None, "judge").await.unwrap(), "oauth done");
        assert_eq!(state.refreshes.lock().unwrap().as_slice(), ["old-refresh"]);
        let seen = state.auth_seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], "Bearer stale-opaque-token");
        assert_eq!(seen[1], "Bearer refreshed-1");
        let auth: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["providers"]["nous"]["access_token"], "refreshed-1");
        assert_eq!(auth["providers"]["nous"]["refresh_token"], "refresh-1");
    }

    #[derive(Clone)]
    struct XaiTokenState {
        seen: Arc<Mutex<Vec<String>>>,
    }

    async fn xai_token(
        State(state): State<XaiTokenState>,
        Form(form): Form<Vec<(String, String)>>,
    ) -> Json<Value> {
        let refresh = form
            .iter()
            .find(|(key, _)| key == "refresh_token")
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        state.seen.lock().unwrap().push(refresh);
        Json(json!({
            "access_token": "xai-fresh",
            "refresh_token": "xai-new-refresh",
            "token_type": "Bearer",
            "expires_in": 3600
        }))
    }

    #[tokio::test]
    async fn xai_oauth_403_bad_credentials_refreshes_through_pool_binding() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route("/oauth/token", post(xai_token))
            .with_state(XaiTokenState { seen: seen.clone() });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("auth.json"),
            json!({
                "providers": {
                    "xai-oauth": {
                        "tokens": {
                            "access_token": "opaque-old",
                            "refresh_token": "xai-old-refresh",
                            "token_type": "Bearer",
                            "expires_in": 3600
                        },
                        "token_endpoint": format!("http://{address}/oauth/token"),
                        "discovery": {"token_endpoint": format!("http://{address}/oauth/token")},
                        "base_url": "https://api.x.ai/v1",
                        "last_refresh": "2026-01-01T00:00:00Z"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let mut binding = crate::pool::Binding::attach_or_stored(dir.path(), "xai-oauth")
            .unwrap()
            .expect("stored xai binding");
        let mut refreshed = false;
        let key = binding
            .recover(
                403,
                "model HTTP status 403 Forbidden: {'error': 'The OAuth2 access token could not be validated. [WKE=unauthenticated:bad-credentials]'}",
                &mut refreshed,
            )
            .await;
        assert_eq!(key.as_deref(), Some("xai-fresh"));
        assert!(refreshed);
        assert_eq!(seen.lock().unwrap().as_slice(), ["xai-old-refresh"]);
        let auth: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(
            auth["providers"]["xai-oauth"]["tokens"]["access_token"],
            "xai-fresh"
        );
        assert_eq!(
            auth["providers"]["xai-oauth"]["tokens"]["refresh_token"],
            "xai-new-refresh"
        );
    }
    struct HookRecorder {
        events: std::sync::Mutex<Vec<(String, Value)>>,
    }

    impl hermes_runtime::auxiliary_hooks::AuxiliaryCallObserver for HookRecorder {
        fn invoke(&self, event: &str, payload: Value) {
            self.events
                .lock()
                .unwrap()
                .push((event.to_owned(), payload));
        }
    }

    #[tokio::test]
    async fn auxiliary_hooks_fire_per_attempt_and_fallback_with_aux_task() {
        let (primary_url, _primary) =
            serve_sequence(vec![(500, json!({"error": {"message": "primary down"}}))]).await;
        let (backup_url, _backup) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "auxiliary:\n  transient_retries: 0\n  goal_judge:\n    provider: custom\n    model: primary-model\n    base_url: {primary_url}\n    timeout: 5\n    fallback_chain:\n      - provider: custom\n        model: backup-model\n        base_url: {backup_url}\n        timeout: 5\n"
            ),
        )
        .unwrap();
        let recorder = std::sync::Arc::new(HookRecorder {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let client = AuxiliaryTaskClient::new(dir.path(), None, "goal_judge")
            .with_aux_hooks(recorder.clone());
        assert_eq!(
            client
                .complete(Some("judge system"), "judge")
                .await
                .unwrap(),
            "done"
        );
        let events = recorder.events.lock().unwrap();
        let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "pre_auxiliary_call",
                "post_auxiliary_call",
                "pre_auxiliary_call",
                "post_auxiliary_call"
            ]
        );
        for (index, (_, payload)) in events.iter().enumerate() {
            assert_eq!(payload["aux_task"], "goal_judge");
            let expected = if index < 2 {
                "primary-model"
            } else {
                "backup-model"
            };
            assert_eq!(payload["model"], expected);
        }
        let pre0 = &events[0].1;
        let post0 = &events[1].1;
        assert_eq!(pre0["api_request_id"], post0["api_request_id"]);
        assert_eq!(pre0["api_call_count"], 1);
        assert!(post0["error_type"].is_string());
        assert_eq!(post0["finish_reason"], Value::Null);
        let pre1 = &events[2].1;
        let post1 = &events[3].1;
        assert_eq!(pre1["api_request_id"], post1["api_request_id"]);
        assert_ne!(pre0["api_request_id"], pre1["api_request_id"]);
        assert!(post1["error"].is_null());
        assert_eq!(post1["finish_reason"], "stop");
        assert_eq!(post1["assistant_content_chars"], 4);
        assert!(post1["usage"]["total_tokens"].as_u64().is_some());
    }
}
