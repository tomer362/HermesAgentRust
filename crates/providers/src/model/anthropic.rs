use std::collections::HashSet;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use hermes_config::model::{CacheTtl, CacheTtlCeilings, ReasoningConfig};
use hermes_contracts::{Message, ModelReply, ToolCall};
use hermes_runtime::compaction::FailureKind;
use hermes_runtime::{AdapterError, SummaryRoute, TextOutput};
use reqwest::header::HeaderValue;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};

use super::reasoning_replay::{self, ThinkingReplay};
use super::truncation::{Attempt, Recovery, Step};
use super::{
    UsageMode, apply_extra_body, azure, model_endpoint, read_response, report_normalized_usage,
};
use crate::key_cmd::CommandTokenSource;
use crate::tls::TlsConfig;

mod cache;
mod streaming;
mod thinking;

pub struct Messages {
    cache: cache::Policy,
    client: Client,
    endpoint: Url,
    base_url: String,
    pub(super) model: String,
    pub(super) provider: Option<String>,
    key: Option<HeaderValue>,
    pub(super) tools: Vec<Value>,
    stream: bool,
    pub(super) system_prompt: Option<String>,
    thinking: ThinkingReplay,
    pub(super) reasoning: Option<ReasoningConfig>,
    pub(super) service_tier: Option<String>,
    pub(super) summary_model: Option<String>,
    headers: Vec<(String, String)>,
    tls: TlsConfig,
    pub(super) extra_body: serde_json::Map<String, Value>,
    pub(super) key_source: Option<Arc<CommandTokenSource>>,
    pub(super) auxiliary: Option<Box<super::Auxiliary>>,
    pub(super) pool: Option<Box<crate::pool::Binding>>,
    pub(super) api_note: Option<String>,
    pub(super) request_trace: Option<crate::request_trace::RequestTrace>,
    pub(super) native: hermes_config::model::NativeConfig,
    /// Durable-equivalent in-memory suppression for thinking blocks the
    /// upstream rejected on signature validation.
    rejected_thinking: Mutex<HashSet<String>>,
    /// Session whose persisted rejection fingerprints were merged into
    /// `rejected_thinking` (lazy load once per session).
    rejected_loaded_for: Mutex<Option<String>>,
    session_id: Option<String>,
    rejected_store: Option<Arc<dyn super::rejected_thinking::RejectedThinkingStore>>,
    /// OAuth subscription rejected the 1M-context beta: omit it for this client.
    drop_context_1m_beta: AtomicBool,
    /// Anthropic returned 429 with a zero fast-mode limit: stop sending `speed` for this model.
    fast_mode_unavailable: AtomicBool,
    pub(super) output_tokens_cap: Option<u32>,
}

impl Messages {
    pub(super) fn billing_route(&self) -> hermes_runtime::pricing::BillingRoute {
        hermes_runtime::pricing::BillingRoute {
            provider: self.provider.clone().unwrap_or_default(),
            model: self.model.clone(),
            base_url: self.endpoint.as_str().to_owned(),
        }
    }

    pub fn with_system_prompt(
        base_url: &str,
        model: String,
        stream: bool,
        tools: Vec<Value>,
        system_prompt: Option<String>,
    ) -> Result<Self> {
        let (client, mut endpoint) = model_endpoint(base_url)?;
        ensure!(!model.trim().is_empty(), "model name is empty");
        let includes_version = endpoint.path().trim_end_matches('/').ends_with("/v1");
        let mut path = endpoint
            .path_segments_mut()
            .map_err(|()| anyhow::anyhow!("invalid model base path"))?;
        path.pop_if_empty();
        if !includes_version {
            path.push("v1");
        }
        path.push("messages");
        drop(path);
        // The standard Anthropic key is an ambient credential. Only send it to the
        // official API origin; custom Anthropic-compatible endpoints must opt in via
        // the Hermes-specific key so an arbitrary base URL cannot receive it.
        let key = hermes_config::credentials::get("HERMES_ANTHROPIC_MESSAGES_API_KEY")
            .filter(|key| !key.is_empty())
            .or_else(|| {
                // `resolve_anthropic_token`: the setup/OAuth token variables win over the API key.
                is_official_api_endpoint(&endpoint)
                    .then(|| {
                        [
                            "ANTHROPIC_TOKEN",
                            "CLAUDE_CODE_OAUTH_TOKEN",
                            "ANTHROPIC_API_KEY",
                        ]
                        .into_iter()
                        .filter_map(hermes_config::credentials::get)
                        .find(|key| !key.trim().is_empty())
                    })
                    .flatten()
                    // Last: Claude Code's own login (`resolve_anthropic_token`, subject to
                    // `auth.adopt_external_logins`).
                    .or_else(|| {
                        crate::oauth::anthropic::read_claude_code_credentials()
                            .filter(crate::oauth::anthropic::ClaudeCodeCredentials::is_valid)
                            .map(|creds| creds.access_token)
                    })
            })
            .map(|key| {
                let mut header =
                    HeaderValue::from_str(&key).context("invalid Anthropic API key")?;
                header.set_sensitive(true);
                Ok::<_, anyhow::Error>(header)
            })
            .transpose()?;
        let tools = tools
            .into_iter()
            .map(|tool| {
                let function = &tool["function"];
                json!({
                    "name": function["name"],
                    "description": function["description"],
                    "input_schema": function["parameters"],
                })
            })
            .collect();
        let cache = cache::Policy {
            base_url: base_url.to_owned(),
            ..cache::Policy::default()
        };
        let thinking = ThinkingReplay::resolve(&endpoint, &model);
        Ok(Self {
            cache,
            thinking,
            reasoning: None,
            service_tier: None,
            client,
            endpoint,
            base_url: base_url.to_owned(),
            model,
            provider: None,
            key,
            tools,
            stream,
            system_prompt,
            summary_model: None,
            headers: Vec::new(),
            tls: TlsConfig::default(),
            extra_body: serde_json::Map::new(),
            key_source: None,
            api_note: None,
            auxiliary: None,
            pool: None,
            request_trace: None,
            native: hermes_config::model::NativeConfig::default(),
            rejected_thinking: Mutex::new(HashSet::new()),
            rejected_loaded_for: Mutex::new(None),
            session_id: None,
            rejected_store: None,
            drop_context_1m_beta: AtomicBool::new(false),
            fast_mode_unavailable: AtomicBool::new(false),
            output_tokens_cap: None,
        })
    }

    /// Request Anthropic fast mode (`speed: "fast"`) for fast-capable models (`service_tier`
    /// priority/fast). Other tiers are not part of the Messages wire.
    pub fn set_service_tier(&mut self, service_tier: Option<String>) {
        self.service_tier = service_tier;
    }

    /// Bind the active session id used to load/persist rejected-thinking fingerprints.
    pub fn set_session_scope(&mut self, scope: Option<String>) {
        let next = scope
            .map(|scope| scope.trim().to_owned())
            .filter(|scope| !scope.is_empty());
        if self.session_id != next {
            self.rejected_thinking
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
        self.session_id = next;
        *self
            .rejected_loaded_for
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Attach a durable rejected-thinking fingerprint store.
    pub fn set_rejected_thinking_store(
        &mut self,
        store: Arc<dyn super::rejected_thinking::RejectedThinkingStore>,
    ) {
        self.rejected_store = Some(store);
        *self
            .rejected_loaded_for
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn ensure_rejected_loaded(&self) {
        let Some(store) = self.rejected_store.as_deref() else {
            return;
        };
        let Some(session) = self.session_id.as_deref() else {
            return;
        };
        let mut loaded = self
            .rejected_loaded_for
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if loaded.as_deref() == Some(session) {
            return;
        }
        let persisted = store.load(session);
        if !persisted.is_empty() {
            self.rejected_thinking
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(persisted);
        }
        *loaded = Some(session.to_owned());
    }

    fn persist_rejected(&self, rejected: &HashSet<String>) {
        let (Some(store), Some(session)) =
            (self.rejected_store.as_deref(), self.session_id.as_deref())
        else {
            return;
        };
        let mut fingerprints: Vec<String> = rejected.iter().cloned().collect();
        fingerprints.sort_unstable();
        store.save(session, &fingerprints);
    }

    /// The `anthropic-beta` values for one request body. `context-1m` is omitted after an OAuth
    /// rejection; fast mode adds its beta on native Anthropic routes only.
    fn request_betas(&self, body: &Value) -> Vec<&'static str> {
        let mut betas = common_betas_for_base_url_opts(
            &self.base_url,
            self.drop_context_1m_beta.load(Ordering::Relaxed),
        );
        if body.get("speed").and_then(Value::as_str) == Some("fast")
            && !is_third_party_anthropic_endpoint(&self.base_url)
        {
            betas.push(FAST_MODE_BETA);
        }
        betas
    }

    fn is_oauth_request(&self) -> bool {
        self.key
            .as_ref()
            .and_then(|key| key.to_str().ok())
            .is_some_and(is_oauth_token)
    }

    /// Store the configured provider name for request-time policy/headers.
    #[must_use]
    pub fn with_provider(mut self, provider: Option<String>) -> Self {
        self.provider = provider
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
        self
    }

    /// Attach an in-memory collector for final request bodies.
    #[must_use]
    pub fn with_request_trace(mut self, trace: crate::request_trace::RequestTrace) -> Self {
        self.request_trace = Some(trace);
        self
    }

    /// Apply the profile's `agent.reasoning_effort` (`_thinking_kwargs`).
    #[must_use]
    pub fn with_reasoning(mut self, reasoning: Option<ReasoningConfig>) -> Self {
        self.reasoning = reasoning;
        self
    }

    fn thinking_request(&self) -> thinking::Thinking {
        thinking::Thinking::resolve(self.reasoning.as_ref(), &self.model)
    }

    /// Send requests with an explicit API key instead of the ambient one.
    pub fn with_api_key(mut self, key: &str) -> Result<Self> {
        self.set_api_key(key)?;
        Ok(self)
    }

    pub(super) fn set_api_key(&mut self, key: &str) -> Result<()> {
        let mut header = HeaderValue::from_str(key).context("invalid Anthropic API key")?;
        header.set_sensitive(true);
        self.key = Some(header);
        self.key_source = None;
        Ok(())
    }

    fn request_key(&self) -> Result<Option<HeaderValue>, AdapterError> {
        if let Some(source) = &self.key_source {
            let token = source
                .token()
                .map_err(|error| io::Error::other(error.to_string()))?;
            let mut header = HeaderValue::from_str(&token)
                .map_err(|_| io::Error::other("invalid Anthropic API key"))?;
            header.set_sensitive(true);
            return Ok(Some(header));
        }
        Ok(self.key.clone())
    }

    /// Attach the credential: `x-api-key` for Console keys; OAuth/setup tokens (`sk-ant-oat*`)
    /// ride as a Bearer with the Claude Code identity (`build_anthropic_client`'s `oauth` style).
    fn authorize(
        &self,
        request: reqwest::RequestBuilder,
        betas: &[&str],
    ) -> Result<reqwest::RequestBuilder, AdapterError> {
        let key = self.request_key()?;
        if azure::is_azure_foundry(self.provider.as_deref(), &self.base_url) {
            let explicit = key
                .as_ref()
                .and_then(|key| key.to_str().ok())
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(str::to_owned);
            let token = match explicit {
                Some(token) => token,
                None if azure::uses_bearer_auth(&self.native) => {
                    crate::native::resolve_azure_bearer_token(&self.native, None)
                        .map_err(io::Error::other)?
                }
                None => {
                    return Err(io::Error::other(
                        "Azure Foundry requires an API key or Entra bearer token",
                    )
                    .into());
                }
            };
            let mut header = HeaderValue::from_str(&token)
                .map_err(|_| io::Error::other("invalid Azure bearer token"))?;
            header.set_sensitive(true);
            let mut request = request;
            if !betas.is_empty() {
                request = request.header("anthropic-beta", betas.join(","));
            }
            return Ok(request.header("authorization", bearer(&header)));
        }
        let oauth = key
            .as_ref()
            .and_then(|key| key.to_str().ok())
            .is_some_and(is_oauth_token);
        let mut betas = betas.to_vec();
        if oauth {
            betas.extend(OAUTH_ONLY_BETAS);
        }
        let mut request = request;
        if !betas.is_empty() {
            request = request.header("anthropic-beta", betas.join(","));
        }
        Ok(match &key {
            Some(key) if oauth => request
                .header("authorization", bearer(key))
                .header(
                    "user-agent",
                    format!("claude-code/{CLAUDE_CODE_VERSION} (external, cli)"),
                )
                .header("x-app", "cli"),
            Some(key) => request.header("x-api-key", key),
            None => request,
        })
    }

    /// Send a custom provider's `extra_headers` on every request (merged over provider defaults).
    pub fn with_extra_headers(mut self, headers: &[(String, String)]) -> Result<Self> {
        super::merge_headers(&mut self.headers, headers);
        self.rebuild_client()?;
        Ok(self)
    }

    /// Merge user `model.default_headers` over provider defaults.
    pub fn with_default_headers(mut self, headers: &[(String, String)]) -> Result<Self> {
        super::merge_headers(&mut self.headers, headers);
        self.rebuild_client()?;
        Ok(self)
    }

    pub(super) fn apply_tls(&mut self, tls: &TlsConfig) -> Result<()> {
        self.tls = tls.clone();
        self.rebuild_client()
    }

    fn rebuild_client(&mut self) -> Result<()> {
        self.client = super::build_client(&self.endpoint, &self.headers, &self.tls)?;
        Ok(())
    }

    fn request_endpoint(&self) -> Result<Url, AdapterError> {
        if azure::is_azure_foundry(self.provider.as_deref(), &self.base_url) {
            return azure::endpoint(
                &self.base_url,
                "messages",
                crate::api_mode::ApiMode::AnthropicMessages,
                &self.native,
                Some(azure::DEFAULT_AZURE_ANTHROPIC_VERSION),
            )
            .map_err(|error| io::Error::other(error.to_string()).into());
        }
        Ok(self.endpoint.clone())
    }

    fn request_model(&self, model: &str) -> String {
        azure::wire_model(
            self.provider.as_deref(),
            &self.base_url,
            model,
            &self.native,
            &self.model,
        )
    }

    /// Route summary calls to `auxiliary.compression.model`; a model equal to the main one is
    /// not distinct.
    #[must_use]
    pub fn with_summary_model(mut self, model: Option<String>) -> Self {
        self.summary_model = model.filter(|name| !name.trim().is_empty() && *name != self.model);
        self
    }

    fn summary_model_name(&self, route: SummaryRoute) -> &str {
        match (route, &self.summary_model) {
            (SummaryRoute::Configured, Some(model)) => model,
            _ => &self.model,
        }
    }

    pub(super) fn summary_billing_route(
        &self,
        route: SummaryRoute,
    ) -> hermes_runtime::pricing::BillingRoute {
        let mut billing = self.billing_route();
        self.summary_model_name(route)
            .clone_into(&mut billing.model);
        billing
    }

    /// Apply `prompt_caching.cache_ttl` from the profile; the default is `auto`.
    #[must_use]
    pub fn with_prompt_caching(
        mut self,
        setting: CacheTtl,
        route_ceilings: &CacheTtlCeilings,
    ) -> Self {
        self.cache.setting = setting;
        self.cache.auto = setting == CacheTtl::Auto;
        self.cache.route_ceilings = route_ceilings.clone();
        self
    }

    /// Apply provider identity, custom-provider capabilities and the session source used to resolve
    /// an `auto` cache tier (human chats adaptive on 5m; machine-paced sessions fixed on 5m).
    #[must_use]
    pub fn with_cache_route(
        mut self,
        provider: Option<&str>,
        custom_providers: Option<&hermes_config::providers::CustomProviders>,
        source: Option<&str>,
    ) -> Self {
        self.cache.provider = provider.map(str::to_owned);
        if let Some(providers) = custom_providers {
            self.cache.custom_providers = providers.clone();
        }
        self.cache.apply_source(source);
        self
    }

    /// Attach the stable system-prefix and session-prompt boundaries used for early breakpoints.
    #[must_use]
    pub fn with_cache_boundaries(
        mut self,
        static_system_prefix: Option<String>,
        session_system_prompt: Option<String>,
    ) -> Self {
        self.cache.static_system_prefix = static_system_prefix;
        self.cache.session_system_prompt = session_system_prompt;
        self
    }

    /// Update the active cache tier (the adaptive `auto` upgrade or a resumed session's tier).
    pub fn set_cache_ttl(&mut self, ttl: CacheTtl) {
        self.cache.set_ttl(ttl);
    }

    /// Whether an `auto` session is awaiting its first 5m expiry to upgrade to 1h.
    pub fn cache_tier_adaptive(&self) -> bool {
        self.cache.adaptive
    }

    /// The active cache tier/disable setting.
    pub fn cache_ttl(&self) -> CacheTtl {
        self.cache.setting
    }

    /// Whether the setting came from `auto` (survives the adaptive tier change).
    pub fn cache_ttl_auto(&self) -> bool {
        self.cache.auto
    }

    /// Replace the static system prefix (after a prompt rebuild).
    pub fn set_static_system_prefix(&mut self, prefix: Option<String>) {
        self.cache.static_system_prefix = prefix;
    }

    /// Replace both cache boundaries after a session prompt rebuild/switch.
    pub fn set_cache_boundaries(
        &mut self,
        static_prefix: Option<String>,
        session_prompt: Option<String>,
    ) {
        self.cache.static_system_prefix = static_prefix;
        self.cache.session_system_prompt = session_prompt;
    }

    /// The request body for a turn, with the prompt-cache breakpoints placed.
    pub fn request_body(&self, history: &[Message]) -> io::Result<Value> {
        self.ensure_rejected_loaded();
        let tools_enabled = !self.tools.is_empty();
        let (mut messages, mut carriers) =
            messages_with_carriers(history, tools_enabled, &self.thinking)?;
        let rejected = locked_rejected(&self.rejected_thinking);
        if !rejected.is_empty() {
            let remapped =
                reasoning_replay::strip_rejected_thinking(&mut messages, Some(&rejected));
            for carrier in &mut carriers {
                if let Some(map) = remapped.get(carrier.message)
                    && let Some(surviving) = map.get(carrier.block).copied().flatten()
                {
                    carrier.block = surviving;
                }
            }
        }
        let request = self.thinking_request();
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "max_tokens": request.max_tokens(output_limit(&self.model)),
        });
        request.decorate(&mut body);
        if let Some(prompt) = &self.system_prompt {
            body["system"] = json!(prompt);
        }
        if tools_enabled {
            body["tools"] = json!(self.tools);
            body["tool_choice"] = json!({"type": "auto"});
        }
        if let Some(plan) = self.cache.plan(
            &self.endpoint,
            &self.model,
            crate::api_mode::ApiMode::AnthropicMessages,
        ) {
            plan.decorate(&mut body, history, &carriers);
        }
        if let Some(tier) = self.service_tier.as_deref()
            && matches!(
                tier.trim().to_ascii_lowercase().as_str(),
                "priority" | "fast"
            )
            && crate::capabilities::is_anthropic_fast_mode_model(&self.model)
            && !self.fast_mode_unavailable.load(Ordering::Relaxed)
        {
            body["speed"] = json!("fast");
        }
        if self.stream {
            body["stream"] = json!(true);
        }
        apply_extra_body(&mut body, &self.extra_body);
        Ok(body)
    }

    /// The summary request body (`build_anthropic_kwargs` for `[system, ...]`).
    pub fn summary_body(&self, wire: &[Value]) -> io::Result<Value> {
        let (system, history) = super::summary_history(&tool_history_as_text(wire))?;
        let mut body = json!({
            "model": self.model,
            "messages": messages(&history, true, &self.thinking)?,
            "max_tokens": output_limit(&self.model),
        });
        if let Some(system) = system.filter(|system| !system.is_empty()) {
            body["system"] = json!(system);
        }
        apply_extra_body(&mut body, &self.extra_body);
        Ok(body)
    }

    /// One non-streaming, tool-less summary call: upstream's `build_anthropic_kwargs` for
    /// `[system, ...]` with `max_tokens=None` (the model's output limit) and no tools.
    pub async fn summarize(
        &self,
        route: SummaryRoute,
        wire: &[Value],
    ) -> Result<(String, Option<hermes_contracts::TokenUsage>), AdapterError> {
        let mut body = self.summary_body(wire)?;
        let model = self.summary_model_name(route);
        body["model"] = json!(self.request_model(model));
        body["max_tokens"] = json!(
            self.output_tokens_cap
                .unwrap_or_else(|| output_limit(model))
        );
        super::record_request_trace(
            &self.request_trace,
            "anthropic_messages",
            self.provider.clone(),
            &self.model,
            &self.base_url,
            &body,
        );
        let endpoint = self.request_endpoint()?;
        let request = self
            .client
            .post(endpoint)
            .header("anthropic-version", "2023-06-01")
            .json(&body);
        let request = self.authorize(request, &[])?;
        let response = request.send().await.map_err(super::transport_failure)?;
        if !response.status().is_success() {
            return Err(super::response_failure(response).await);
        }
        let bytes = read_response(response).await?;
        let reply: SummaryReply = serde_json::from_slice(&bytes).map_err(|_| {
            super::summary_failure(FailureKind::InvalidJson, "invalid model response", None)
        })?;
        let usage = super::normalize_usage(reply.usage.as_ref(), super::UsageMode::Anthropic);
        if reply.stop_reason.as_deref() == Some("max_tokens") {
            return Err(super::summary_failure(
                FailureKind::Truncated,
                super::TRUNCATED_SUMMARY,
                usage,
            ));
        }
        let text: String = reply
            .content
            .into_iter()
            .filter_map(|block| match block {
                Block::Text { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if text.trim().is_empty() {
            return Err(super::summary_failure(
                FailureKind::Empty,
                "summary response was empty",
                usage,
            ));
        }
        Ok((text, usage))
    }

    /// One logical turn: `max_tokens` stops are continued (text) or retried (tool calls),
    /// and `refusal` stops become a policy reply.
    pub async fn complete(
        &self,
        history: &[Message],
        output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        let limit = output_limit(&self.model);
        let requested = self.output_tokens_cap.unwrap_or(limit);
        let mut recovery = Recovery::new(self.stream, Some(requested), Some(limit));
        loop {
            let attempt = self
                .attempt(&recovery.history(history), output, recovery.max_tokens())
                .await?;
            match recovery.handle(attempt, history, output).await? {
                Step::Retry => {}
                Step::Done(reply) => return Ok(reply),
            }
        }
    }

    async fn attempt(
        &self,
        history: &[Message],
        output: &mut TextOutput<'_>,
        max_tokens: Option<u32>,
    ) -> Result<Attempt, AdapterError> {
        let tools_enabled = !self.tools.is_empty();
        let mut body = self.request_body(history)?;
        if azure::is_azure_foundry(self.provider.as_deref(), &self.base_url) {
            body["model"] = json!(self.request_model(&self.model));
        }
        let thinking = self.thinking_request();
        if let Some(cap) = max_tokens {
            body["max_tokens"] = json!(thinking.max_tokens(cap));
        }
        super::record_request_trace(
            &self.request_trace,
            "anthropic_messages",
            self.provider.clone(),
            &self.model,
            &self.base_url,
            &body,
        );
        let endpoint = self.request_endpoint()?;
        let mut retried_signature = false;
        let mut retried_context_1m = false;
        let mut retried_fast = false;
        loop {
            let mut request = self
                .client
                .post(endpoint.clone())
                .header("anthropic-version", "2023-06-01")
                .json(&body);
            let betas = self.request_betas(&body);
            request = self.authorize(request, &betas)?;
            let response = request.send().await.map_err(reqwest::Error::without_url)?;
            if !response.status().is_success() {
                let fast_limit_zero = fast_mode_limit_zero(response.headers());
                let (status, headers, raw) = super::read_error_response(response).await;
                if status.as_u16() == 400 {
                    let detail = String::from_utf8_lossy(&raw);
                    if !retried_signature
                        && reasoning_replay::is_thinking_signature_rejection(&detail)
                    {
                        let fingerprints = body["messages"]
                            .as_array()
                            .map(|messages| {
                                reasoning_replay::collect_thinking_fingerprints(messages)
                            })
                            .unwrap_or_default();
                        if fingerprints.is_empty() {
                            if let Some(messages) = body["messages"].as_array_mut() {
                                reasoning_replay::strip_rejected_thinking(messages, None);
                            }
                        } else {
                            {
                                let mut rejected = self
                                    .rejected_thinking
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                rejected.extend(fingerprints);
                                let snapshot = rejected.clone();
                                drop(rejected);
                                self.persist_rejected(&snapshot);
                            }
                            let rejected = locked_rejected(&self.rejected_thinking);
                            if let Some(messages) = body["messages"].as_array_mut() {
                                reasoning_replay::strip_rejected_thinking(
                                    messages,
                                    Some(&rejected),
                                );
                            }
                        }
                        retried_signature = true;
                        continue;
                    }
                    if !retried_context_1m
                        && self.is_oauth_request()
                        && is_context_1m_beta_rejection(&detail)
                    {
                        self.drop_context_1m_beta.store(true, Ordering::Relaxed);
                        retried_context_1m = true;
                        continue;
                    }
                }
                if status.as_u16() == 429
                    && !retried_fast
                    && fast_limit_zero
                    && body.get("speed").and_then(Value::as_str) == Some("fast")
                    && !self.fast_mode_unavailable.load(Ordering::Relaxed)
                {
                    self.fast_mode_unavailable.store(true, Ordering::Relaxed);
                    if let Some(object) = body.as_object_mut() {
                        object.remove("speed");
                    }
                    retried_fast = true;
                    continue;
                }
                return Err(super::http_failure_with_body(status, headers, raw));
            }
            if self.stream {
                return streaming::complete(response, output, tools_enabled).await;
            }
            let bytes = read_response(response).await?;
            let reply: Reply = serde_json::from_slice(&bytes)
                .map_err(|_| io::Error::other("invalid model response"))?;
            let usage = reply.usage.clone();
            let readable = reply.readable_reasoning();
            if !readable.trim().is_empty() {
                output.push_reasoning(readable).await?;
            }
            let result = reply.into_attempt(tools_enabled)?;
            report_normalized_usage(output, usage.as_ref(), UsageMode::Anthropic).await?;
            return Ok(result);
        }
    }
}

/// Claude thinking over Bedrock Converse: the same `thinking`/`output_config`
/// as the Messages adapter, carried in `additionalModelRequestFields`; manual
/// budgets also need temperature 1, interleaved-thinking beta and room above
/// the budget.
pub(super) fn bedrock_thinking_fields(
    config: Option<&ReasoningConfig>,
    model: &str,
    max_tokens: Option<u32>,
) -> (Value, Option<u32>, Option<f64>) {
    let thinking = thinking::Thinking::resolve(config, model);
    let mut body = json!({"max_tokens": max_tokens.unwrap_or(4096)});
    thinking.decorate(&mut body);
    let mut fields = serde_json::Map::new();
    if let Some(value) = body.get("thinking") {
        fields.insert("thinking".to_owned(), value.clone());
    }
    if let Some(value) = body.get("output_config") {
        fields.insert("output_config".to_owned(), value.clone());
    }
    let mut boosted = max_tokens;
    let mut temperature = None;
    if thinking.manual && thinking.is_on() {
        temperature = Some(1.0);
        if let Some(cap) = max_tokens {
            boosted = Some(thinking.max_tokens(cap));
        }
        if !model.to_ascii_lowercase().contains("claude-3") {
            fields.insert(
                "anthropic_beta".to_owned(),
                json!([INTERLEAVED_THINKING_BETA]),
            );
        }
    }
    (Value::Object(fields), boosted, temperature)
}

/// The `_COMMON_BETAS` sent on ordinary Anthropic requests. `context-1m` is
/// only added for Azure endpoints (and dropped for MiniMax, which rejects the
/// tool-streaming and 1M betas); OAuth/subscription auth adds its own betas.
const TOOL_STREAMING_BETA: &str = "fine-grained-tool-streaming-2025-05-14";
const CONTEXT_1M_BETA: &str = "context-1m-2025-08-07";
const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";
const FAST_MODE_BETA: &str = "fast-mode-2026-02-01";
const OAUTH_ONLY_BETAS: [&str; 2] = ["claude-code-20250219", "oauth-2025-04-20"];
/// `_CLAUDE_CODE_VERSION_FALLBACK`: the Claude Code version the OAuth identity claims.
const CLAUDE_CODE_VERSION: &str = "2.1.332";

#[cfg(test)]
fn common_betas_for_base_url(base_url: &str) -> Vec<&'static str> {
    common_betas_for_base_url_opts(base_url, false)
}

fn common_betas_for_base_url_opts(base_url: &str, drop_context_1m_beta: bool) -> Vec<&'static str> {
    let lower = base_url.trim().to_ascii_lowercase();
    let mut betas = vec![INTERLEAVED_THINKING_BETA, TOOL_STREAMING_BETA];
    if lower.contains("azure.com") && !drop_context_1m_beta {
        betas.push(CONTEXT_1M_BETA);
    }
    let minimax = lower.starts_with("https://api.minimax.io/anthropic")
        || lower.starts_with("https://api.minimaxi.com/anthropic");
    if minimax {
        betas.retain(|beta| *beta != TOOL_STREAMING_BETA && *beta != CONTEXT_1M_BETA);
    }
    betas
}

/// `_is_third_party_anthropic_endpoint`: any non-anthropic.com endpoint. No base URL means
/// direct Anthropic API.
fn is_third_party_anthropic_endpoint(base_url: &str) -> bool {
    let normalized = base_url.trim().to_ascii_lowercase();
    !normalized.is_empty() && !normalized.contains("anthropic.com")
}

/// `FailoverReason.oauth_long_context_beta_forbidden` wording: HTTP 400 naming the long
/// context beta as not yet available on the subscription.
fn is_context_1m_beta_rejection(body: &str) -> bool {
    let text = body.to_ascii_lowercase();
    text.contains("long context beta") && text.contains("not yet available")
}

/// `fast_mode.fast_mode_unprovisioned`: a 429 on a `speed: "fast"` request whose documented
/// fast-mode limit header is `0`.
fn fast_mode_limit_zero(headers: &reqwest::header::HeaderMap) -> bool {
    [
        "anthropic-fast-input-tokens-limit",
        "anthropic-fast-output-tokens-limit",
    ]
    .iter()
    .any(|name| {
        headers
            .get(*name)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.trim() == "0")
    })
}

fn locked_rejected(rejected: &Mutex<HashSet<String>>) -> HashSet<String> {
    rejected
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// `_is_oauth_token`: setup/OAuth tokens, not Console key families (`sk-ant-api|usr|svc|admin`).
fn is_oauth_token(key: &str) -> bool {
    if key.is_empty()
        || ["sk-ant-api", "sk-ant-usr", "sk-ant-svc", "sk-ant-admin"]
            .iter()
            .any(|prefix| key.starts_with(prefix))
    {
        return false;
    }
    ["sk-ant-", "eyJ", "cc-"]
        .iter()
        .any(|prefix| key.starts_with(prefix))
}

fn bearer(key: &HeaderValue) -> HeaderValue {
    let mut value = HeaderValue::from_str(&format!("Bearer {}", key.to_str().unwrap_or_default()))
        .unwrap_or_else(|_| HeaderValue::from_static("Bearer"));
    value.set_sensitive(true);
    value
}

/// A request that declares no tools sends its tool history as assistant text, since Messages
/// rejects `tool_use`/`tool_result` blocks without tool definitions (`tool_history_for_request`).
fn tool_history_as_text(wire: &[Value]) -> Vec<Value> {
    wire.iter()
        .map(|message| {
            let text = message["content"].as_str().unwrap_or_default();
            match message["role"].as_str() {
                Some("tool") => {
                    let id = message["tool_call_id"].as_str().unwrap_or_default();
                    json!({"role": "assistant", "content": format!("[Tool result {id}]: {text}")})
                }
                Some("assistant") if message["tool_calls"].as_array().is_some_and(|c| !c.is_empty()) => {
                    let calls: Vec<String> = message["tool_calls"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|call| call.is_object())
                        .map(|call| {
                            let function = &call["function"];
                            let name = function["name"].as_str().filter(|n| !n.is_empty());
                            let arguments = function["arguments"].as_str().unwrap_or_default();
                            format!("  {}({arguments})", name.unwrap_or("tool"))
                        })
                        .collect();
                    let prefix = if text.is_empty() { String::new() } else { format!("{text}\n") };
                    json!({"role": "assistant", "content": format!("{prefix}[Tool calls:\n{}\n]", calls.join("\n"))})
                }
                _ => message.clone(),
            }
        })
        .collect()
}

fn is_official_api_endpoint(endpoint: &Url) -> bool {
    endpoint.scheme() == "https"
        && endpoint.host_str() == Some("api.anthropic.com")
        && endpoint.port_or_known_default() == Some(443)
}

fn messages(
    history: &[Message],
    tools_enabled: bool,
    thinking: &ThinkingReplay,
) -> io::Result<Vec<Value>> {
    messages_with_carriers(history, tools_enabled, thinking).map(|(messages, _)| messages)
}

/// The converted messages and, per history message, the block that carries its cache
/// breakpoint: the text block when the turn has text, else the last block (upstream's
/// `_apply_assistant_cache_control_to_last_cacheable_block`).
fn messages_with_carriers(
    history: &[Message],
    tools_enabled: bool,
    thinking: &ThinkingReplay,
) -> io::Result<(Vec<Value>, Vec<cache::Carrier>)> {
    let mut messages: Vec<Value> = Vec::new();
    let mut carriers = Vec::with_capacity(history.len());
    for message in history {
        let mut carrier_block = 0;
        let (role, content) = match message {
            Message::User { content } => ("user", json!(nonblank(content, "(empty message)"))),
            Message::Assistant { content, reasoning } => {
                if let Some(blocks) = thinking.ordered_blocks(reasoning, &[]) {
                    carrier_block = blocks
                        .iter()
                        .rposition(|block| {
                            block["type"] != "thinking" && block["type"] != "redacted_thinking"
                        })
                        .unwrap_or(blocks.len() - 1);
                    ("assistant", Value::Array(blocks))
                } else {
                    let mut blocks = thinking.blocks(reasoning, false);
                    blocks.push(text_block(nonblank(content, "(empty message)")));
                    carrier_block = blocks.len() - 1;
                    ("assistant", Value::Array(blocks))
                }
            }
            Message::AssistantToolCalls {
                calls, reasoning, ..
            } if tools_enabled && thinking.ordered_blocks(reasoning, calls).is_some() => {
                // Signed thinking interleaved with tool use replays from the stored block
                // order; the breakpoint rides the last cacheable block.
                let blocks = thinking
                    .ordered_blocks(reasoning, calls)
                    .unwrap_or_default();
                carrier_block = blocks
                    .iter()
                    .rposition(|block| {
                        block["type"] != "thinking" && block["type"] != "redacted_thinking"
                    })
                    .unwrap_or(blocks.len() - 1);
                ("assistant", Value::Array(blocks))
            }
            Message::AssistantToolCalls {
                calls,
                content,
                reasoning,
            } if tools_enabled => {
                let mut blocks = thinking.blocks(reasoning, true);
                let leading = blocks.len();
                blocks.reserve(calls.len() + usize::from(content.is_some()));
                if let Some(content) = content {
                    blocks.push(text_block(content.as_str()));
                }
                blocks.extend(calls.iter().map(|call| json!({
                    "type": "tool_use", "id": call.id, "name": call.name, "input": call.arguments,
                })));
                carrier_block = if content.as_deref().is_none_or(|text| text.trim().is_empty()) {
                    blocks.len() - 1
                } else {
                    leading
                };
                ("assistant", Value::Array(blocks))
            }
            Message::Tool {
                tool_call_id,
                content,
                ..
            } if tools_enabled => (
                "user",
                json!([{
                    "type": "tool_result",
                    "tool_use_id": tool_call_id,
                    "content": if content.is_empty() { "(no output)" } else { content },
                }]),
            ),
            _ => {
                return Err(io::Error::other(
                    "enable a toolset to replay a tool session",
                ));
            }
        };
        if let Some(previous) = messages.last_mut()
            && previous["role"] == role
        {
            let first = std::mem::take(&mut previous["content"]);
            let mut blocks = content_blocks(first);
            let offset = blocks.len();
            blocks.extend(content_blocks(content));
            previous["content"] = Value::Array(blocks);
            carriers.push(cache::Carrier {
                message: messages.len() - 1,
                block: offset + carrier_block,
            });
        } else {
            carriers.push(cache::Carrier {
                message: messages.len(),
                block: carrier_block,
            });
            messages.push(json!({"role": role, "content": content}));
        }
    }
    let kept = thinking.manage(&mut messages);
    for carrier in &mut carriers {
        let surviving = &kept[carrier.message];
        carrier.block = surviving
            .iter()
            .position(|old| *old == carrier.block)
            .unwrap_or(0);
    }
    Ok((messages, carriers))
}

fn nonblank<'a>(value: &'a str, placeholder: &'a str) -> &'a str {
    if value.trim().is_empty() {
        placeholder
    } else {
        value
    }
}

fn content_blocks(content: Value) -> Vec<Value> {
    match content {
        Value::Array(blocks) => blocks,
        text => vec![text_block(text)],
    }
}

fn text_block(text: impl Into<Value>) -> Value {
    json!({"type": "text", "text": text.into()})
}

#[derive(Deserialize)]
struct Reply {
    role: String,
    stop_reason: String,
    content: Vec<Block>,
    #[serde(default)]
    stop_details: Option<Value>,
    #[serde(default)]
    usage: Option<Value>,
}

#[derive(Deserialize)]
struct SummaryReply {
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    usage: Option<Value>,
    content: Vec<Block>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    Thinking {
        #[serde(default)]
        thinking: String,
        #[serde(default)]
        signature: Option<String>,
    },
    RedactedThinking {
        #[serde(default)]
        data: String,
    },
    #[serde(other)]
    Unsupported,
}

/// The sanitised replay form of a thinking block (`_sanitize_replay_block`); a redacted block
/// without data has none.
fn thinking_block(block: &Block) -> Option<Value> {
    match block {
        Block::Thinking {
            thinking,
            signature,
        } => reasoning_replay::sanitize_replay_block(
            &json!({"type": "thinking", "thinking": thinking, "signature": signature}),
        ),
        Block::RedactedThinking { data } => reasoning_replay::sanitize_replay_block(
            &json!({"type": "redacted_thinking", "data": data}),
        ),
        _ => None,
    }
}

impl Reply {
    fn readable_reasoning(&self) -> String {
        let parts: Vec<&str> = self
            .content
            .iter()
            .filter_map(|block| match block {
                Block::Thinking { thinking, .. } if !thinking.trim().is_empty() => {
                    Some(thinking.as_str())
                }
                _ => None,
            })
            .collect();
        parts.join("\n\n")
    }

    fn into_attempt(self, tools_enabled: bool) -> io::Result<Attempt> {
        if self.role != "assistant" {
            return Err(io::Error::other("invalid assistant message"));
        }
        let mut chunks = Vec::new();
        let mut calls = Vec::new();
        // The turn's blocks in wire order, for the thinking carrier.
        let mut ordered: Vec<Value> = Vec::new();
        for block in self.content {
            match block {
                Block::Thinking { .. } | Block::RedactedThinking { .. } => {
                    ordered.extend(thinking_block(&block));
                }
                Block::Text { text } if calls.is_empty() => {
                    ordered.push(json!({"type": "text", "text": text}));
                    chunks.push(text);
                }
                Block::Text { text } if text.trim().is_empty() => {}
                Block::ToolUse { id, name, input }
                    if !id.trim().is_empty() && !name.trim().is_empty() && input.is_object() =>
                {
                    ordered
                        .push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
                    calls.push(ToolCall {
                        id,
                        name,
                        arguments: input,
                    });
                }
                _ => {
                    return Err(io::Error::other(
                        "model returned an unsupported content block",
                    ));
                }
            }
        }
        let text = chunks.join("\n");
        let reasoning = reasoning_replay::live_reasoning(&ordered);
        match self.stop_reason.as_str() {
            reason if is_truncation(reason) => Ok(Attempt::Truncated {
                text,
                has_call: !calls.is_empty(),
            }),
            "refusal" => Ok(Attempt::Refused(refusal_summary(
                &text,
                self.stop_details.as_ref(),
            ))),
            "tool_use" if tools_enabled && !calls.is_empty() => {
                let content = (!chunks.is_empty()).then_some(text);
                Ok(Attempt::Reply(ModelReply::ToolCalls {
                    reasoning,
                    calls,
                    content,
                }))
            }
            "end_turn" | "stop_sequence"
                if calls.is_empty() && text.trim().is_empty() && !reasoning.is_empty() =>
            {
                Ok(Attempt::Blank {
                    thinking: true,
                    inline: false,
                })
            }
            "end_turn" | "stop_sequence" if calls.is_empty() && !chunks.is_empty() => {
                Ok(Attempt::Reply(ModelReply::Text {
                    reasoning,
                    chunks: vec![text],
                }))
            }
            _ => Err(io::Error::other(
                "model did not return a completed supported reply",
            )),
        }
    }
}

/// The `stop_reason` values upstream's Anthropic transport maps to `length`.
fn is_truncation(reason: &str) -> bool {
    matches!(reason, "max_tokens" | "model_context_window_exceeded")
}

/// A refusal's explanation: its text, else `stop_details` (explanation, then category).
fn refusal_summary(text: &str, details: Option<&Value>) -> String {
    let text = text.trim();
    if !text.is_empty() {
        return text.to_owned();
    }
    let Some(details) = details else {
        return String::new();
    };
    match details["explanation"].as_str().map(str::trim) {
        Some(explanation) if !explanation.is_empty() => explanation.to_owned(),
        _ => details["category"]
            .as_str()
            .filter(|category| !category.is_empty())
            .map(|category| format!("provider refusal category: {category}"))
            .unwrap_or_default(),
    }
}

fn output_limit(model: &str) -> u32 {
    const MODEL_LIMITS: &[(&str, u32)] = &[
        ("claude-fable", 128_000),
        ("claude-sonnet-5", 128_000),
        ("claude-opus-4-8", 128_000),
        ("claude-opus-4-7", 128_000),
        ("claude-opus-4-6", 128_000),
        ("claude-sonnet-4-6", 64_000),
        ("claude-opus-4-5", 64_000),
        ("claude-sonnet-4-5", 64_000),
        ("claude-haiku-4-5", 64_000),
        ("claude-opus-4", 32_000),
        ("claude-sonnet-4", 64_000),
        ("claude-3-7-sonnet", 128_000),
        ("claude-3-5-sonnet", 8_192),
        ("claude-3-5-haiku", 8_192),
        ("claude-3-opus", 4_096),
        ("claude-3-sonnet", 4_096),
        ("claude-3-haiku", 4_096),
        ("minimax", 131_072),
        ("qwen3", 65_536),
    ];
    let model = model.to_ascii_lowercase().replace('.', "-");
    MODEL_LIMITS
        .iter()
        .filter(|(name, _)| model.contains(name))
        .max_by_key(|(name, _)| name.len())
        .map_or(128_000, |(_, limit)| *limit)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::{
        CacheTtl, CacheTtlCeilings, Messages, common_betas_for_base_url, is_oauth_token,
        is_official_api_endpoint,
    };
    use hermes_contracts::{Message, ToolCall};

    #[test]
    fn fast_mode_beta_and_context_1m_drop_follow_request_state() {
        let mut native = Messages::with_system_prompt(
            "https://api.anthropic.com",
            "claude-opus-5".into(),
            false,
            Vec::new(),
            None,
        )
        .unwrap();
        native.set_service_tier(Some("fast".into()));
        let body = native.request_body(&[user("hi")]).unwrap();
        assert_eq!(body["speed"], json!("fast"));
        assert!(
            native
                .request_betas(&body)
                .contains(&"fast-mode-2026-02-01")
        );
        assert!(
            !native
                .request_betas(&body)
                .contains(&"context-1m-2025-08-07")
        );
        native.fast_mode_unavailable.store(true, Ordering::Relaxed);
        let body = native.request_body(&[user("hi")]).unwrap();
        assert!(body.get("speed").is_none());
        assert!(
            !native
                .request_betas(&body)
                .contains(&"fast-mode-2026-02-01")
        );

        let mut azure = Messages::with_system_prompt(
            "https://my-res.openai.azure.com/anthropic",
            "claude-opus-5".into(),
            false,
            Vec::new(),
            None,
        )
        .unwrap();
        azure.set_service_tier(Some("fast".into()));
        let body = azure.request_body(&[user("hi")]).unwrap();
        assert!(
            azure
                .request_betas(&body)
                .contains(&"context-1m-2025-08-07")
        );
        assert!(!azure.request_betas(&body).contains(&"fast-mode-2026-02-01"));
        azure.drop_context_1m_beta.store(true, Ordering::Relaxed);
        assert!(
            !azure
                .request_betas(&body)
                .contains(&"context-1m-2025-08-07")
        );

        let mut gateway = Messages::with_system_prompt(
            "https://gateway.example/anthropic",
            "claude-opus-5".into(),
            false,
            Vec::new(),
            None,
        )
        .unwrap();
        gateway.set_service_tier(Some("fast".into()));
        let body = gateway.request_body(&[user("hi")]).unwrap();
        assert!(
            !gateway
                .request_betas(&body)
                .contains(&"fast-mode-2026-02-01")
        );

        assert!(super::is_context_1m_beta_rejection(
            "The long context beta is not yet available for this subscription."
        ));
        assert!(!super::is_context_1m_beta_rejection("model not found"));
    }

    #[test]
    fn common_betas_follow_endpoint_family() {
        let native = common_betas_for_base_url("https://api.anthropic.com");
        assert!(native.contains(&"interleaved-thinking-2025-05-14"));
        assert!(native.contains(&"fine-grained-tool-streaming-2025-05-14"));
        assert!(!native.contains(&"context-1m-2025-08-07"));
        for url in [
            "https://api.minimax.io/anthropic",
            "https://api.minimaxi.com/anthropic",
        ] {
            let minimax = common_betas_for_base_url(url);
            assert_eq!(minimax, vec!["interleaved-thinking-2025-05-14"], "{url}");
        }
        let azure = common_betas_for_base_url("https://my-res.openai.azure.com/anthropic");
        assert!(azure.contains(&"context-1m-2025-08-07"));
        assert!(azure.contains(&"fine-grained-tool-streaming-2025-05-14"));
    }

    #[test]
    fn oauth_tokens_are_told_apart_from_console_keys() {
        for key in [
            "sk-ant-oat01-x",
            "eyJhbGciOi",
            "cc-token",
            "sk-ant-unknown-1",
        ] {
            assert!(is_oauth_token(key), "{key}");
        }
        for key in [
            "",
            "sk-ant-api03-x",
            "sk-ant-usr-x",
            "sk-ant-svc-x",
            "sk-ant-admin-x",
            "sk-or-x",
        ] {
            assert!(!is_oauth_token(key), "{key}");
        }
    }
    use reqwest::Url;
    use serde_json::{Value, json};

    fn tool() -> Value {
        json!({"type": "function", "function": {
            "name": "echo", "description": "Echo.",
            "parameters": {"type": "object", "properties": {}},
        }})
    }

    fn model(base: &str, name: &str, tools: Vec<Value>, ttl: CacheTtl) -> Messages {
        Messages::with_system_prompt(base, name.to_owned(), false, tools, Some("SOUL".to_owned()))
            .unwrap()
            .with_prompt_caching(ttl, &CacheTtlCeilings::default())
    }

    fn user(text: &str) -> Message {
        Message::User {
            content: text.to_owned(),
        }
    }

    fn assistant(text: &str) -> Message {
        Message::Assistant {
            content: text.to_owned(),
            reasoning: Vec::new(),
        }
    }

    fn call(id: &str, content: Option<&str>) -> Message {
        Message::AssistantToolCalls {
            calls: vec![ToolCall {
                id: id.to_owned(),
                name: "echo".to_owned(),
                arguments: json!({}),
            }],
            content: content.map(str::to_owned),
            reasoning: Vec::new(),
        }
    }

    fn result(id: &str, text: &str) -> Message {
        Message::Tool {
            tool_call_id: id.to_owned(),
            content: text.to_owned(),
            effect_disposition: None,
        }
    }

    fn count_markers(value: &Value) -> usize {
        match value {
            Value::Object(map) => {
                usize::from(map.contains_key("cache_control"))
                    + map.values().map(count_markers).sum::<usize>()
            }
            Value::Array(items) => items.iter().map(count_markers).sum(),
            _ => 0,
        }
    }

    #[test]
    fn gateway_claude_marks_system_and_last_three_messages() {
        let model = model(
            "https://gateway.example/anthropic",
            "claude-sonnet-4-6",
            Vec::new(),
            CacheTtl::Auto,
        );
        let history = [
            user("a"),
            assistant("b"),
            user("c"),
            assistant("d"),
            user("e"),
        ];
        let body = model.request_body(&history).unwrap();
        let marker = json!({"type": "ephemeral"});
        assert_eq!(
            body["system"],
            json!([{"type": "text", "text": "SOUL", "cache_control": marker}])
        );
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": "a"},
                {"role": "assistant", "content": [{"type": "text", "text": "b"}]},
                {"role": "user", "content": [{"type": "text", "text": "c", "cache_control": marker}]},
                {"role": "assistant", "content": [{"type": "text", "text": "d", "cache_control": marker}]},
                {"role": "user", "content": [{"type": "text", "text": "e", "cache_control": marker}]},
            ])
        );
        assert_eq!(count_markers(&body), 4);
    }

    #[test]
    fn gateway_claude_with_tools_keeps_the_tools_array_unmarked() {
        let model = model(
            "https://gateway.example/anthropic",
            "claude-sonnet-4-6",
            vec![tool()],
            CacheTtl::OneHour,
        );
        let history = [user("hi"), call("t1", Some("looking")), result("t1", "out")];
        let body = model.request_body(&history).unwrap();
        let marker = json!({"type": "ephemeral", "ttl": "1h"});
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(body["system"][0]["cache_control"], marker);
        // Marker on the text block of a tool-calling turn with text, and inside the tool_result.
        assert_eq!(body["messages"][1]["content"][0]["cache_control"], marker);
        assert!(
            body["messages"][1]["content"][1]
                .get("cache_control")
                .is_none()
        );
        assert_eq!(body["messages"][2]["content"][0]["cache_control"], marker);
        assert_eq!(count_markers(&body), 4);
    }

    #[test]
    fn tool_call_without_text_marks_the_last_tool_use() {
        let model = model(
            "https://gateway.example/anthropic",
            "claude-opus-4-7",
            vec![tool()],
            CacheTtl::Auto,
        );
        let history = [user("hi"), call("t1", None)];
        let body = model.request_body(&history).unwrap();
        assert_eq!(
            body["messages"][1]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn native_host_with_tools_uses_the_tool_cache_layout() {
        let model = model(
            "https://api.anthropic.com",
            "claude-sonnet-4-6",
            vec![tool()],
            CacheTtl::Auto,
        );
        // Endpoints are 2 (tool run), 3 (assistant), 4 (final user); only the last two mark.
        let history = [
            user("hi"),
            call("t1", None),
            result("t1", "out"),
            assistant("done"),
            user("next"),
        ];
        let body = model.request_body(&history).unwrap();
        let marker = json!({"type": "ephemeral"});
        assert_eq!(body["system"], json!("SOUL"));
        assert_eq!(body["tools"][0]["cache_control"], marker);
        assert!(
            body["messages"][1]["content"][0]
                .get("cache_control")
                .is_none()
        );
        // The tool_result and the following assistant turn are separate Messages entries.
        assert!(
            body["messages"][2]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert_eq!(body["messages"][3]["content"][0]["cache_control"], marker);
        assert_eq!(
            body["messages"][4]["content"],
            json!([{"type": "text", "text": "next", "cache_control": marker}])
        );
        assert_eq!(count_markers(&body), 3);
    }

    #[test]
    fn native_host_completed_tool_run_is_a_single_endpoint() {
        let model = model(
            "https://api.anthropic.com",
            "claude-sonnet-4-6",
            vec![tool()],
            CacheTtl::Auto,
        );
        let history = [user("hi"), call("t1", None), result("t1", "out")];
        let body = model.request_body(&history).unwrap();
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(count_markers(&body), 2);
    }

    #[test]
    fn native_host_without_tools_uses_the_system_and_three_layout() {
        let model = model(
            "https://api.anthropic.com",
            "claude-sonnet-4-6",
            Vec::new(),
            CacheTtl::Auto,
        );
        let body = model.request_body(&[user("a"), assistant("b")]).unwrap();
        assert_eq!(count_markers(&body), 3);
        assert!(body["system"][0].get("cache_control").is_some());
    }

    #[test]
    fn disabled_and_unsupported_routes_send_no_markers() {
        let history = [user("a"), assistant("b"), user("c")];
        for (base, name, ttl) in [
            (
                "https://api.anthropic.com",
                "claude-sonnet-4-6",
                CacheTtl::Disabled,
            ),
            (
                "https://gateway.example/anthropic",
                "some-model",
                CacheTtl::Auto,
            ),
            (
                "https://api.minimax.io/anthropic",
                "MiniMax-M3",
                CacheTtl::Auto,
            ),
        ] {
            let body = model(base, name, Vec::new(), ttl)
                .request_body(&history)
                .unwrap();
            assert_eq!(count_markers(&body), 0, "{base} {name}");
            assert_eq!(body["system"], json!("SOUL"));
            assert_eq!(body["messages"][0]["content"], json!("a"));
        }
    }

    #[test]
    fn minimax_m2_and_qwen_ttl_clamp() {
        let history = [user("a")];
        let body = model(
            "https://api.minimax.io/anthropic",
            "MiniMax-M2.5",
            Vec::new(),
            CacheTtl::OneHour,
        )
        .request_body(&history)
        .unwrap();
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        let body = model(
            "https://api.minimax.io/anthropic",
            "qwen3-coder",
            Vec::new(),
            CacheTtl::OneHour,
        )
        .request_body(&history)
        .unwrap();
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn route_ttl_ceiling_caps_explicit_one_hour_cache_markers() {
        let history = [user("a")];
        let mut ceilings = CacheTtlCeilings::default();
        ceilings.insert("anthropic".into(), Some(CacheTtl::FiveMinutes));
        let body = Messages::with_system_prompt(
            "https://api.anthropic.com",
            "claude-sonnet-4-6".into(),
            false,
            Vec::new(),
            Some("SOUL".into()),
        )
        .unwrap()
        .with_prompt_caching(CacheTtl::OneHour, &ceilings)
        .request_body(&history)
        .unwrap();
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );

        ceilings.insert("anthropic".into(), Some(CacheTtl::OneHour));
        let body = Messages::with_system_prompt(
            "https://api.anthropic.com",
            "claude-sonnet-4-6".into(),
            false,
            Vec::new(),
            Some("SOUL".into()),
        )
        .unwrap()
        .with_prompt_caching(CacheTtl::OneHour, &ceilings)
        .request_body(&history)
        .unwrap();
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    #[test]
    fn tool_results_merge_with_the_following_user_turn_and_keep_their_marker() {
        let model = model(
            "https://gateway.example/anthropic",
            "claude-sonnet-4-6",
            vec![tool()],
            CacheTtl::Auto,
        );
        let history = [
            user("hi"),
            call("t1", None),
            result("t1", "out"),
            user("more"),
        ];
        let body = model.request_body(&history).unwrap();
        let marker = json!({"type": "ephemeral"});
        let merged = &body["messages"][2]["content"];
        assert_eq!(merged[0]["type"], "tool_result");
        assert_eq!(merged[0]["cache_control"], marker);
        assert_eq!(
            merged[1],
            json!({"type": "text", "text": "more", "cache_control": marker})
        );
    }

    #[test]
    fn static_system_prefix_splits_into_prefix_and_suffix_breakpoints() {
        let model = Messages::with_system_prompt(
            "https://gateway.example/anthropic",
            "claude-sonnet-4-6".into(),
            false,
            Vec::new(),
            Some("stable prefix\nvolatile suffix".into()),
        )
        .unwrap()
        .with_prompt_caching(CacheTtl::FiveMinutes, &CacheTtlCeilings::default())
        .with_cache_boundaries(
            Some("stable prefix".into()),
            Some("stable prefix\nvolatile suffix".into()),
        );
        let history = [user("a"), assistant("b")];
        let body = model.request_body(&history).unwrap();
        let marker = json!({"type": "ephemeral"});
        assert_eq!(
            body["system"],
            json!([
                {"type": "text", "text": "stable prefix", "cache_control": marker},
                {"type": "text", "text": "\nvolatile suffix", "cache_control": marker},
            ])
        );
        // Two system breakpoints leave room for two history messages (total four).
        assert_eq!(count_markers(&body), 4);
    }

    #[test]
    fn session_prompt_boundary_marks_three_part_system_on_first_call() {
        let static_prefix = "You are Hermes.\n";
        let session = "You are Hermes.\n## Skills\n- alpha: does a thing\n";
        let full =
            format!("{session}\n\nYou are a focused subagent.\nCONTEXT:\ntask-specific text");
        let model = Messages::with_system_prompt(
            "https://gateway.example/anthropic",
            "claude-sonnet-4-6".into(),
            false,
            Vec::new(),
            Some(full),
        )
        .unwrap()
        .with_prompt_caching(CacheTtl::FiveMinutes, &CacheTtlCeilings::default())
        .with_cache_boundaries(Some(static_prefix.into()), Some(session.into()));
        let marker = json!({"type": "ephemeral"});
        let body = model.request_body(&[user("goal")]).unwrap();
        let parts = body["system"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["text"], json!(static_prefix));
        assert_eq!(
            parts[1]["text"],
            json!("## Skills\n- alpha: does a thing\n")
        );
        assert_eq!(
            parts[2]["text"],
            json!("\n\nYou are a focused subagent.\nCONTEXT:\ntask-specific text")
        );
        // First call has a spare breakpoint for the session boundary.
        assert_eq!(parts[0]["cache_control"], marker);
        assert_eq!(parts[1]["cache_control"], marker);
        assert_eq!(parts[2]["cache_control"], marker);
        assert_eq!(body["messages"][0]["content"][0]["cache_control"], marker);
        assert_eq!(count_markers(&body), 4);
        // With history already present the session boundary spends no breakpoint.
        let history = [user("goal"), assistant("working"), user("more")];
        let body = model.request_body(&history).unwrap();
        let parts = body["system"].as_array().unwrap();
        assert!(parts[0].get("cache_control").is_some());
        assert!(parts[1].get("cache_control").is_none());
        assert!(parts[2].get("cache_control").is_some());
        assert_eq!(body["messages"][2]["content"][0]["cache_control"], marker);
        assert_eq!(count_markers(&body), 4);
    }

    #[test]
    fn blank_session_rest_falls_back_to_two_parts() {
        let static_prefix = "You are Hermes.\n";
        let session = "You are Hermes.\n  ";
        let full = format!("{session}\n\ntail");
        let model = Messages::with_system_prompt(
            "https://gateway.example/anthropic",
            "claude-sonnet-4-6".into(),
            false,
            Vec::new(),
            Some(full),
        )
        .unwrap()
        .with_prompt_caching(CacheTtl::FiveMinutes, &CacheTtlCeilings::default())
        .with_cache_boundaries(Some(static_prefix.into()), Some(session.into()));
        let body = model.request_body(&[user("goal")]).unwrap();
        let parts = body["system"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert!(
            parts
                .iter()
                .all(|part| !part["text"].as_str().unwrap().trim().is_empty())
        );
    }

    #[test]
    fn stable_scaffold_splits_marked_and_unmarked_across_the_loop() {
        use crate::prompt_cache::{register_stable_prefix, registry_test_lock};

        let _guard = registry_test_lock();
        let scaffold = "stable skill scaffold\n\nINSTRUCTION\n";
        register_stable_prefix(scaffold);
        let original = format!("{scaffold}ticket=one time=10:00");
        let model = model(
            "https://gateway.example/anthropic",
            "claude-sonnet-4-6",
            Vec::new(),
            CacheTtl::FiveMinutes,
        );
        let history = [user(&original)];
        let body = model.request_body(&history).unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            json!([
                {"type": "text", "text": scaffold, "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "ticket=one time=10:00"},
            ])
        );
        // Outside the marker window the scaffold still splits identically, unmarked.
        let mut long = vec![user(&original)];
        for turn in 0..4 {
            long.push(assistant(&format!("reply {turn}")));
            long.push(user("next"));
        }
        let body = model.request_body(&long).unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            json!([
                {"type": "text", "text": scaffold},
                {"type": "text", "text": "ticket=one time=10:00"},
            ])
        );
    }

    #[test]
    fn provider_name_and_custom_capability_drive_anthropic_cache_markers() {
        let custom = hermes_config::model::ModelConfig::parse(
            "custom_providers:\n  - name: proxy\n    base_url: https://gateway.example/anthropic\n    models:\n      fable: {prompt_caching: true}\n      claude-fable: {prompt_caching: false}\n",
        )
        .unwrap()
        .custom_providers;
        let render = |model_name: &str| {
            Messages::with_system_prompt(
                "https://gateway.example/anthropic",
                model_name.into(),
                false,
                Vec::new(),
                Some("SOUL".into()),
            )
            .unwrap()
            .with_prompt_caching(CacheTtl::FiveMinutes, &CacheTtlCeilings::default())
            .with_cache_route(Some("custom:proxy"), Some(&custom), Some("cli"))
            .request_body(&[user("hi")])
            .unwrap()
        };
        assert!(count_markers(&render("fable")) > 0);
        assert_eq!(count_markers(&render("claude-fable")), 0);

        // A provider named anthropic counts as native even on a proxy host.
        let body = Messages::with_system_prompt(
            "https://proxy.example/anthropic",
            "custom-model".into(),
            false,
            Vec::new(),
            Some("SOUL".into()),
        )
        .unwrap()
        .with_prompt_caching(CacheTtl::OneHour, &CacheTtlCeilings::default())
        .with_cache_route(Some("anthropic"), None, Some("cli"))
        .request_body(&[user("hi")])
        .unwrap();
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    #[test]
    fn auto_starts_adaptive_human_chats_on_five_minutes_and_upgrades_on_request() {
        let build = |source: &str| {
            Messages::with_system_prompt(
                "https://api.anthropic.com",
                "claude-sonnet-4-6".into(),
                false,
                Vec::new(),
                Some("SOUL".into()),
            )
            .unwrap()
            .with_prompt_caching(CacheTtl::Auto, &CacheTtlCeilings::default())
            .with_cache_route(Some("anthropic"), None, Some(source))
        };
        let mut human = build("cli");
        assert!(human.cache_tier_adaptive());
        let body = human.request_body(&[user("hi")]).unwrap();
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        human.set_cache_ttl(CacheTtl::OneHour);
        let body = human.request_body(&[user("hi")]).unwrap();
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        let machine = build("cron");
        assert!(!machine.cache_tier_adaptive());
        let body = machine.request_body(&[user("hi")]).unwrap();
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn ambient_anthropic_key_is_scoped_to_the_official_https_origin() {
        for url in [
            "https://api.anthropic.com",
            "https://api.anthropic.com:443/v1",
        ] {
            assert!(is_official_api_endpoint(&Url::parse(url).unwrap()), "{url}");
        }
        for url in [
            "http://api.anthropic.com",
            "https://api.anthropic.com:8443",
            "https://sub.api.anthropic.com",
            "https://api.anthropic.com.attacker.test",
            "https://gateway.test/api.anthropic.com",
        ] {
            assert!(
                !is_official_api_endpoint(&Url::parse(url).unwrap()),
                "{url}"
            );
        }
    }
    #[test]
    fn service_tier_priority_sends_anthropic_fast_speed_only_for_fast_models() {
        let build = |model_name: &str, tier: Option<&str>| {
            let mut model = Messages::with_system_prompt(
                "https://api.anthropic.com",
                model_name.into(),
                false,
                Vec::new(),
                None,
            )
            .unwrap();
            model.set_service_tier(tier.map(str::to_owned));
            model.request_body(&[user("hi")]).unwrap()
        };
        assert_eq!(
            build("claude-opus-5", Some("priority"))["speed"],
            json!("fast")
        );
        assert_eq!(
            build("claude-opus-5.5", Some("fast"))["speed"],
            json!("fast")
        );
        assert!(build("claude-opus-5", None).get("speed").is_none());
        assert!(
            build("claude-haiku-4-5", Some("priority"))
                .get("speed")
                .is_none()
        );
        assert!(
            build("claude-opus-5", Some("ultrafast"))
                .get("speed")
                .is_none()
        );
    }
}
