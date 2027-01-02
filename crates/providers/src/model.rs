use std::collections::BTreeMap;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use eventsource_stream::{Event, EventStreamError, Eventsource};
use futures_util::{Stream, StreamExt, stream};
use hermes_config::model::NativeConfig;
use hermes_contracts::{Message, ModelReply, ServiceTier, TokenUsage, ToolCall};
use hermes_runtime::compaction::{FailureKind, ModelFailure};
use hermes_runtime::{AdapterError, Model, SummaryRoute, TextOutput};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::fixture::FixtureModel;
use crate::key_cmd::CommandTokenSource;
use crate::tls::TlsConfig;
use truncation::{Attempt, Recovery, Step};

mod anthropic;
mod azure;
mod bedrock;
mod gemini;
mod reasoning_replay;
mod reasoning_stream;
mod rejected_thinking;
mod repetition;
mod responses;
mod truncation;

pub use anthropic::Messages;
pub use bedrock::{Bedrock, reset_bedrock_cache_point_rejections};
pub use gemini::Gemini;
pub use rejected_thinking::{
    ProfileRejectedThinkingStore, REJECTED_THINKING_MODEL_CONFIG_KEY, RejectedThinkingStore,
    profile_rejected_thinking_store,
};
pub use responses::Responses;

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// `_TRUNCATED_SUMMARY_MARKER` wording: the classifier keys on `finish_reason=length`.
const TRUNCATED_SUMMARY: &str = "summary was truncated (finish_reason=length): generation hit the output token cap and the summary is incomplete";

impl ChatModel {
    /// Persist Anthropic rejected-thinking fingerprints into the profile session's
    /// `model_config` (`_anthropic_rejected_thinking`) so suppression survives restarts.
    #[must_use]
    pub fn with_profile_rejected_thinking(mut self, root: &std::path::Path) -> Self {
        if let Self::Messages(model) = &mut self {
            model.set_rejected_thinking_store(
                crate::model::rejected_thinking::profile_rejected_thinking_store(root),
            );
        }
        self
    }

    /// Attach an explicit rejected-thinking persistence seam (tests / custom stores).
    #[must_use]
    pub fn with_rejected_thinking_store(
        mut self,
        store: Arc<dyn crate::model::RejectedThinkingStore>,
    ) -> Self {
        if let Self::Messages(model) = &mut self {
            model.set_rejected_thinking_store(store);
        }
        self
    }

    /// Apply `auxiliary.compression.model`: summary calls go to it, with one retry on the main
    /// model when it fails.
    #[must_use]
    pub fn with_summary_model(self, model: Option<String>) -> Self {
        match self {
            Self::Fixture(fixture) => Self::Fixture(fixture),
            Self::Completions(inner) => Self::Completions(inner.with_summary_model(model)),
            Self::Messages(inner) => Self::Messages(inner.with_summary_model(model)),
            Self::Responses(inner) => Self::Responses(inner.with_summary_model(model)),
            Self::Bedrock(inner) => Self::Bedrock(inner.with_summary_model(model)),
            Self::Gemini(inner) => Self::Gemini(inner.with_summary_model(model)),
        }
    }
}

/// One resolved `auxiliary.<task>` candidate endpoint: the model that answers that task's
/// calls, the provider label its usage is billed under, and an optional per-candidate timeout
/// (`auxiliary.<task>.fallback_chain[i].timeout`).
pub struct AuxiliaryCandidate {
    pub model: ChatModel,
    pub provider: String,
    pub timeout: Option<std::time::Duration>,
}

/// Resolved `auxiliary.<task>` candidates in attempt order (primary, then `fallback_chain`).
pub(super) struct Auxiliary {
    pub(super) candidates: Vec<AuxiliaryCandidate>,
    pub(super) active: usize,
}

impl ChatModel {
    /// Send compaction summaries to their own endpoint (`auxiliary.compression` with a provider,
    /// `base_url` or `api_key`), with one retry on the main model when it fails.
    #[must_use]
    pub fn with_auxiliary(self, route: Option<(ChatModel, String)>) -> Self {
        let Some((model, provider)) = route else {
            return self;
        };
        self.with_auxiliary_candidates(vec![AuxiliaryCandidate {
            model,
            provider,
            timeout: None,
        }])
    }

    /// Send compaction summaries to the first configured candidate (`auxiliary.compression`,
    /// then its `fallback_chain`) whose request succeeds.
    #[must_use]
    pub fn with_auxiliary_candidates(mut self, candidates: Vec<AuxiliaryCandidate>) -> Self {
        if candidates.is_empty() {
            return self;
        }
        let slot = match &mut self {
            Self::Fixture(_) => return self,
            Self::Completions(inner) => &mut inner.auxiliary,
            Self::Messages(inner) => &mut inner.auxiliary,
            Self::Responses(inner) => &mut inner.auxiliary,
            Self::Bedrock(inner) => &mut inner.auxiliary,
            Self::Gemini(inner) => &mut inner.auxiliary,
        };
        *slot = Some(Box::new(Auxiliary {
            candidates,
            active: 0,
        }));
        self
    }

    fn auxiliary(&self) -> Option<&Auxiliary> {
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => model.auxiliary.as_deref(),
            Self::Messages(model) => model.auxiliary.as_deref(),
            Self::Responses(model) => model.auxiliary.as_deref(),
            Self::Bedrock(model) => model.auxiliary.as_deref(),
            Self::Gemini(model) => model.auxiliary.as_deref(),
        }
    }

    fn auxiliary_mut(&mut self) -> Option<&mut Auxiliary> {
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => model.auxiliary.as_deref_mut(),
            Self::Messages(model) => model.auxiliary.as_deref_mut(),
            Self::Responses(model) => model.auxiliary.as_deref_mut(),
            Self::Bedrock(model) => model.auxiliary.as_deref_mut(),
            Self::Gemini(model) => model.auxiliary.as_deref_mut(),
        }
    }
}

impl ChatModel {
    /// Draw this client's key from a credential pool: the leased key replaces the configured one,
    /// an expiring OAuth token is refreshed before a request, and a 401/402/429 rotates to the
    /// next credential and retries.
    pub fn with_pool(mut self, binding: Option<crate::pool::Binding>) -> Result<Self> {
        let Some(binding) = binding else {
            return Ok(self);
        };
        if matches!(self, Self::Fixture(_)) {
            return Ok(self);
        }
        self.set_api_key(binding.key())
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        if let Some(slot) = self.pool_slot() {
            *slot = Some(Box::new(binding));
        }
        Ok(self)
    }

    /// Attach the plugin `transform_api_error_classification` hook consulted before the built-in
    /// error classifier (a pool without a lease ignores it).
    #[must_use]
    pub fn with_error_classification_hook(
        mut self,
        hook: Option<Arc<dyn crate::pool::ErrorClassificationHook>>,
    ) -> Self {
        let Some(hook) = hook else {
            return self;
        };
        if let Some(slot) = self.pool_slot()
            && let Some(binding) = slot.as_deref_mut()
        {
            binding.set_error_classification_hook(Some(hook));
        }
        self
    }

    /// Draw this client's bearer from a `key_cmd` token source on every request.
    pub fn with_key_source(mut self, source: Arc<CommandTokenSource>) -> Self {
        match &mut self {
            Self::Fixture(_) => {}
            Self::Completions(model) => model.key_source = Some(source),
            Self::Messages(model) => model.key_source = Some(source),
            Self::Responses(model) => model.key_source = Some(source),
            Self::Bedrock(model) => model.key_source = Some(source),
            Self::Gemini(model) => model.key_source = Some(source),
        }
        self
    }

    /// Apply a custom provider's TLS settings to the HTTP client.
    pub fn with_tls(mut self, tls: &TlsConfig) -> Result<Self> {
        match &mut self {
            Self::Fixture(_) => {}
            Self::Completions(model) => model.apply_tls(tls)?,
            Self::Messages(model) => model.apply_tls(tls)?,
            Self::Responses(model) => model.apply_tls(tls)?,
            Self::Bedrock(model) => model.apply_tls(tls)?,
            Self::Gemini(model) => model.apply_tls(tls)?,
        }
        Ok(self)
    }

    /// Apply a per-request service-tier override on routes that carry one (`chat_completions`,
    /// `codex_responses`, and Anthropic Messages `speed: fast` for fast-capable models).
    pub fn set_service_tier(&mut self, service_tier: Option<String>) {
        let service_tier = service_tier
            .map(|tier| tier.trim().to_owned())
            .filter(|tier| !tier.is_empty());
        match self {
            Self::Fixture(_) => {}
            Self::Completions(model) => model.service_tier = service_tier,
            Self::Messages(model) => model.set_service_tier(service_tier),
            Self::Bedrock(_) | Self::Gemini(_) => {}
            Self::Responses(model) => model.service_tier = service_tier,
        }
    }

    /// The per-request service-tier override currently configured on this client, if any.
    pub fn service_tier(&self) -> Option<&str> {
        match self {
            Self::Fixture(_) | Self::Bedrock(_) | Self::Gemini(_) => None,
            Self::Completions(model) => model.service_tier.as_deref(),
            Self::Messages(model) => model.service_tier.as_deref(),
            Self::Responses(model) => model.service_tier.as_deref(),
        }
    }

    /// Merge a custom provider's `extra_body` into every request body.
    pub fn with_extra_body(mut self, extra_body: Option<serde_json::Value>) -> Self {
        let extra_body = extra_body
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        match &mut self {
            Self::Fixture(_) => {}
            Self::Completions(model) => model.extra_body = extra_body,
            Self::Messages(model) => model.extra_body = extra_body,
            Self::Responses(model) => model.extra_body = extra_body,
            Self::Bedrock(model) => model.extra_body = extra_body,
            Self::Gemini(model) => model.extra_body = extra_body,
        }
        self
    }

    /// Remove one key from the merged extra body, returning its value when it was present.
    /// Used by the auxiliary structured-output rejection retry to drop `response_format` once.
    pub fn take_extra_body_key(&mut self, key: &str) -> Option<serde_json::Value> {
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => model.extra_body.remove(key),
            Self::Messages(model) => model.extra_body.remove(key),
            Self::Responses(model) => model.extra_body.remove(key),
            Self::Bedrock(model) => model.extra_body.remove(key),
            Self::Gemini(model) => model.extra_body.remove(key),
        }
    }

    /// Store the configured provider name for request-time policy dispatch (all wire adapters).
    #[must_use]
    pub fn with_provider(mut self, provider: Option<String>) -> Self {
        let provider = provider
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
        match &mut self {
            Self::Fixture(_) => {}
            Self::Completions(model) => model.provider = provider,
            Self::Messages(model) => model.provider = provider,
            Self::Responses(model) => {
                model.provider = provider.map(|name| name.to_ascii_lowercase());
            }
            Self::Bedrock(model) => model.provider = provider,
            Self::Gemini(model) => model.provider = provider,
        }
        self
    }

    /// Store the session/cache scope used by sticky routing fields and request headers.
    #[must_use]
    pub fn with_session_scope(mut self, scope: Option<&str>) -> Self {
        match &mut self {
            Self::Fixture(_) => {}
            Self::Completions(model) => {
                model.session_scope = scope
                    .map(crate::custom::affinity_key_from_session)
                    .filter(|scope| !scope.is_empty());
            }
            Self::Messages(model) => {
                model.set_session_scope(scope.map(str::to_owned));
            }
            Self::Responses(model) => {
                if model.cache_scope.is_none() {
                    model.cache_scope = scope
                        .map(str::trim)
                        .filter(|scope| !scope.is_empty())
                        .map(str::to_owned);
                }
            }
            Self::Bedrock(_) | Self::Gemini(_) => {}
        }
        self
    }

    /// Merge user `model.default_headers` over provider defaults on every request.
    pub fn with_default_headers(self, headers: &[(String, String)]) -> Result<Self> {
        if headers.is_empty() {
            return Ok(self);
        }
        Ok(match self {
            Self::Fixture(fixture) => Self::Fixture(fixture),
            Self::Completions(model) => Self::Completions(model.with_default_headers(headers)?),
            Self::Messages(model) => Self::Messages(model.with_default_headers(headers)?),
            Self::Responses(model) => Self::Responses(model.with_default_headers(headers)?),
            Self::Bedrock(model) => Self::Bedrock(model.with_default_headers(headers)?),
            Self::Gemini(model) => Self::Gemini(model.with_default_headers(headers)?),
        })
    }

    /// Attach an in-memory collector for the final provider request bodies.
    #[must_use]
    pub fn with_request_trace(mut self, trace: crate::request_trace::RequestTrace) -> Self {
        match &mut self {
            Self::Fixture(_) => {}
            Self::Completions(model) => model.request_trace = Some(trace),
            Self::Messages(model) => model.request_trace = Some(trace),
            Self::Responses(model) => model.request_trace = Some(trace),
            Self::Bedrock(model) => model.request_trace = Some(trace),
            Self::Gemini(model) => model.request_trace = Some(trace),
        }
        self
    }

    /// Replace (or clear) the request trace after construction, for hosts that open the session
    /// after building the client (e.g. to restore a stored prompt-cache clock).
    pub fn set_request_trace(&mut self, trace: Option<crate::request_trace::RequestTrace>) {
        match self {
            Self::Fixture(_) => {}
            Self::Completions(model) => model.request_trace = trace,
            Self::Messages(model) => model.request_trace = trace,
            Self::Responses(model) => model.request_trace = trace,
            Self::Bedrock(model) => model.request_trace = trace,
            Self::Gemini(model) => model.request_trace = trace,
        }
    }

    /// Apply native provider settings (region, deployment, api_version, auth_mode, credentials,
    /// guardrail, ...) parsed from the profile config.
    #[must_use]
    pub fn with_native_options(mut self, native: &NativeConfig) -> Self {
        match &mut self {
            Self::Fixture(_) => {}
            Self::Completions(model) => model.native = native.clone(),
            Self::Messages(model) => model.native = native.clone(),
            Self::Responses(model) => model.native = native.clone(),
            Self::Bedrock(model) => model.native = native.clone(),
            Self::Gemini(model) => model.native = native.clone(),
        }
        self
    }

    /// Configure OpenAI Responses server-side compaction (`compression.codex_responses_native*`).
    /// Non-Responses routes ignore it; the local compressor stays armed as fallback.
    #[must_use]
    pub fn with_native_compaction(
        self,
        enabled: bool,
        compact_threshold: Option<u64>,
        local_trigger_tokens: Option<u64>,
        checkpoint_required: bool,
    ) -> Self {
        match self {
            Self::Responses(inner) => Self::Responses(inner.with_native_compaction(
                enabled,
                compact_threshold,
                local_trigger_tokens,
                checkpoint_required,
            )),
            other => other,
        }
    }

    /// Aggregate Responses summary calls as SSE events (Codex routes enable this automatically;
    /// generic routes stay buffered unless a host opts in).
    #[must_use]
    pub fn with_streamed_summary(self, streamed: bool) -> Self {
        match self {
            Self::Responses(inner) => Self::Responses(inner.with_streamed_summary(streamed)),
            other => other,
        }
    }

    /// Inject the LM Studio published-options probe (default is the HTTP `/api/v1/models` probe).
    #[must_use]
    pub fn with_lmstudio_probe(
        self,
        probe: Arc<dyn crate::probes::LmStudioReasoningProbe>,
    ) -> Self {
        match self {
            Self::Completions(model) => Self::Completions(model.with_lmstudio_probe(probe)),
            other => other,
        }
    }

    /// Inject the Ollama `/api/show` thinking-capability probe.
    #[must_use]
    pub fn with_ollama_probe(self, probe: Arc<dyn crate::probes::OllamaThinkingProbe>) -> Self {
        match self {
            Self::Completions(model) => Self::Completions(model.with_ollama_probe(probe)),
            other => other,
        }
    }

    /// Provide a catalog-declared Router effort map for Responses requests (tests/injected cache).
    #[must_use]
    pub fn with_router_efforts(
        mut self,
        efforts: std::collections::BTreeMap<String, Vec<String>>,
    ) -> Self {
        if let Self::Responses(model) = &mut self {
            model.router_efforts = Some(efforts);
        }
        self
    }

    /// The native cloud config attached to this client (tests / diagnostics).
    pub fn native_config(&self) -> Option<&NativeConfig> {
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => Some(&model.native),
            Self::Messages(model) => Some(&model.native),
            Self::Responses(model) => Some(&model.native),
            Self::Bedrock(model) => Some(&model.native),
            Self::Gemini(model) => Some(&model.native),
        }
    }

    /// The pool this client leases its key from, if any.
    pub fn pool(&self) -> Option<&crate::pool::Binding> {
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => model.pool.as_deref(),
            Self::Messages(model) => model.pool.as_deref(),
            Self::Responses(model) => model.pool.as_deref(),
            Self::Bedrock(model) => model.pool.as_deref(),
            Self::Gemini(model) => model.pool.as_deref(),
        }
    }

    fn pool_slot(&mut self) -> Option<&mut Option<Box<crate::pool::Binding>>> {
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => Some(&mut model.pool),
            Self::Messages(model) => Some(&mut model.pool),
            Self::Responses(model) => Some(&mut model.pool),
            Self::Bedrock(model) => Some(&mut model.pool),
            Self::Gemini(model) => Some(&mut model.pool),
        }
    }

    fn take_pool(&mut self) -> Option<Box<crate::pool::Binding>> {
        self.pool_slot().and_then(Option::take)
    }

    fn set_api_key(&mut self, key: &str) -> Result<(), AdapterError> {
        match self {
            Self::Fixture(_) => {}
            Self::Completions(model) => {
                model.key = Some(key.to_owned());
                model.key_source = None;
            }
            Self::Messages(model) => model
                .set_api_key(key)
                .map_err(|error| io::Error::other(error.to_string()))?,
            Self::Responses(model) => model.set_api_key(key),
            Self::Bedrock(model) => model.set_api_key(key),
            Self::Gemini(model) => model.set_api_key(key),
        }
        Ok(())
    }

    async fn reply_once(
        &mut self,
        messages: &[Message],
        output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        match self {
            Self::Fixture(model) => model.reply(messages, output).await,
            Self::Completions(model) => model.complete(messages, output).await,
            Self::Messages(model) => model.complete(messages, output).await,
            Self::Responses(model) => model.complete(messages, output).await,
            Self::Bedrock(model) => model.complete(messages, output).await,
            Self::Gemini(model) => model.complete(messages, output).await,
        }
    }

    /// One reply through the pool: refresh first, then rotate on a refused credential.
    async fn reply_pooled(
        &mut self,
        pool: &mut crate::pool::Binding,
        messages: &[Message],
        output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        if let Some(key) = pool.ensure_fresh().await {
            self.set_api_key(&key)?;
        }
        let mut refreshed = false;
        // Every rotation marks an entry, so the pool runs dry; the cap is a backstop.
        for _ in 0..64 {
            let result = self.reply_once(messages, output).await;
            let Err(error) = &result else {
                return result;
            };
            let Some(failure) = error.downcast_ref::<ModelFailure>() else {
                return result;
            };
            let Some(status) = failure.status else {
                return result;
            };
            let model_name = self.name().map(str::to_owned);
            match pool
                .recover_error(
                    status,
                    failure.body.as_deref(),
                    &failure.headers,
                    model_name.as_deref(),
                    &error.to_string(),
                    &mut refreshed,
                )
                .await
            {
                Some(key) => self.set_api_key(&key)?,
                None => return result,
            }
        }
        self.reply_once(messages, output).await
    }
}

pub enum ChatModel {
    Fixture(FixtureModel),
    Completions(Completions),
    Messages(Messages),
    Responses(Responses),
    Bedrock(Bedrock),
    Gemini(Gemini),
}

pub struct Completions {
    client: Client,
    endpoint: Url,
    base_url: String,
    model: String,
    provider: Option<String>,
    session_scope: Option<String>,
    key: Option<String>,
    stream: bool,
    tools: Vec<Value>,
    system_prompt: Option<String>,
    reasoning_route: reasoning_replay::ChatRoute,
    reasoning: Option<hermes_config::model::ReasoningConfig>,
    service_tier: Option<String>,
    summary_model: Option<String>,
    headers: Vec<(String, String)>,
    tls: TlsConfig,
    extra_body: serde_json::Map<String, Value>,
    key_source: Option<Arc<CommandTokenSource>>,
    probes: crate::probes::RequestProbes,
    request_trace: Option<crate::request_trace::RequestTrace>,
    pub(super) auxiliary: Option<Box<Auxiliary>>,
    pub(super) pool: Option<Box<crate::pool::Binding>>,
    pub(super) api_note: Option<String>,
    pub(super) native: NativeConfig,
    pub(super) output_tokens_cap: Option<u32>,
}

impl Completions {
    fn billing_route(&self) -> hermes_runtime::pricing::BillingRoute {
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
        endpoint
            .path_segments_mut()
            .map_err(|()| anyhow::anyhow!("invalid model base path"))?
            .pop_if_empty()
            .push("chat")
            .push("completions");
        let key = hermes_config::credentials::get("HERMES_CHAT_COMPLETIONS_API_KEY")
            .filter(|key| !key.is_empty());
        let reasoning_route = reasoning_replay::ChatRoute::resolve(&endpoint, &model);
        Ok(Self {
            client,
            endpoint,
            base_url: base_url.to_owned(),
            model,
            provider: None,
            session_scope: None,
            key,
            stream,
            tools,
            system_prompt,
            reasoning_route,
            reasoning: None,
            service_tier: None,
            summary_model: None,
            headers: Vec::new(),
            tls: TlsConfig::default(),
            extra_body: serde_json::Map::new(),
            key_source: None,
            probes: crate::probes::RequestProbes::default(),
            request_trace: None,
            api_note: None,
            auxiliary: None,
            pool: None,
            native: NativeConfig::default(),
            output_tokens_cap: None,
        })
    }

    /// Store the configured provider name for request-time policy dispatch.
    #[must_use]
    pub fn with_provider(mut self, provider: Option<String>) -> Self {
        self.provider = provider
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
        self
    }

    /// Store the session/cache scope used by sticky provider routing fields and headers.
    #[must_use]
    pub fn with_session_scope(mut self, scope: Option<String>) -> Self {
        self.session_scope = scope
            .map(|scope| crate::custom::affinity_key_from_session(&scope))
            .filter(|scope| !scope.is_empty());
        self
    }

    /// Inject the LM Studio reasoning-options probe (tests use a deterministic double).
    #[must_use]
    pub fn with_lmstudio_probe(
        mut self,
        probe: Arc<dyn crate::probes::LmStudioReasoningProbe>,
    ) -> Self {
        self.probes.lmstudio_probe = probe;
        self.probes.lmstudio_cache.clear();
        self
    }

    /// Inject the Ollama `/api/show` thinking-capability probe.
    #[must_use]
    pub fn with_ollama_probe(mut self, probe: Arc<dyn crate::probes::OllamaThinkingProbe>) -> Self {
        self.probes.ollama_probe = probe;
        self.probes.ollama_cache.clear();
        self
    }

    /// Attach an in-memory collector for final request bodies.
    #[must_use]
    pub fn with_request_trace(mut self, trace: crate::request_trace::RequestTrace) -> Self {
        self.request_trace = Some(trace);
        self
    }

    async fn lmstudio_options(&self, model: &str, api_key: &str) -> Vec<String> {
        let now = std::time::Instant::now();
        if let Some(cached) = self.probes.lmstudio_cache.get(model, &self.base_url, now) {
            return cached;
        }
        let options = self
            .probes
            .lmstudio_probe
            .reasoning_options(model, &self.base_url, api_key)
            .await;
        self.probes.lmstudio_cache.store(
            model,
            &self.base_url,
            options.clone(),
            std::time::Instant::now(),
        );
        options
    }

    async fn ollama_thinking(&self, model: &str, api_key: &str) -> Option<bool> {
        let now = std::time::Instant::now();
        if let Some(cached) = self.probes.ollama_cache.get(model, &self.base_url, now) {
            return cached;
        }
        let answer = self
            .probes
            .ollama_probe
            .supports_thinking(model, &self.base_url, api_key)
            .await;
        self.probes
            .ollama_cache
            .store(model, &self.base_url, answer, std::time::Instant::now());
        answer
    }

    /// Apply the profile's `agent.reasoning_effort` to the Chat Completions body.
    #[must_use]
    pub fn with_reasoning(
        mut self,
        reasoning: Option<hermes_config::model::ReasoningConfig>,
    ) -> Self {
        self.reasoning = reasoning;
        self
    }

    /// Send requests with an explicit API key instead of the ambient one.
    #[must_use]
    pub fn with_api_key(mut self, key: String) -> Self {
        self.key = Some(key);
        self.key_source = None;
        self
    }

    /// Send a custom provider's `extra_headers` on every request (or merge provider/user headers).
    pub fn with_extra_headers(mut self, headers: &[(String, String)]) -> Result<Self> {
        merge_headers(&mut self.headers, headers);
        self.rebuild_client()?;
        Ok(self)
    }

    /// Merge user `model.default_headers` over provider defaults on every request.
    pub fn with_default_headers(mut self, headers: &[(String, String)]) -> Result<Self> {
        merge_headers(&mut self.headers, headers);
        self.rebuild_client()?;
        Ok(self)
    }

    pub(super) fn apply_tls(&mut self, tls: &TlsConfig) -> Result<()> {
        self.tls = tls.clone();
        self.rebuild_client()
    }

    fn rebuild_client(&mut self) -> Result<()> {
        self.client = build_client(&self.endpoint, &self.headers, &self.tls)?;
        Ok(())
    }

    fn request_endpoint(&self) -> Result<Url, AdapterError> {
        if azure::is_azure_foundry(self.provider.as_deref(), &self.base_url) {
            return azure::endpoint(
                &self.base_url,
                "chat/completions",
                crate::api_mode::ApiMode::ChatCompletions,
                &self.native,
                None,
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

    fn authorize_request(
        &self,
        request: reqwest::RequestBuilder,
        key: Option<String>,
    ) -> Result<reqwest::RequestBuilder, AdapterError> {
        if azure::is_azure_foundry(self.provider.as_deref(), &self.base_url) {
            if azure::uses_bearer_auth(&self.native) {
                let explicit = key.as_deref().map(str::trim).filter(|key| !key.is_empty());
                let token = match explicit {
                    Some(token) => token.to_owned(),
                    None => crate::native::resolve_azure_bearer_token(&self.native, None)
                        .map_err(io::Error::other)?,
                };
                Ok(request.bearer_auth(token))
            } else {
                let key = key.filter(|key| !key.trim().is_empty()).ok_or_else(|| {
                    io::Error::other("Azure Foundry requires an API key or Entra bearer token")
                })?;
                Ok(request.header("api-key", key))
            }
        } else if let Some(key) = key {
            Ok(request.bearer_auth(key))
        } else {
            Ok(request)
        }
    }

    fn request_key(&self) -> Result<Option<String>, AdapterError> {
        if let Some(source) = &self.key_source {
            return source
                .token()
                .map(Some)
                .map_err(|error| io::Error::other(error.to_string()).into());
        }
        Ok(self.key.clone())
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

    /// One non-streaming, tool-less summary call (`_call_summary_llm`: no `max_tokens`).
    async fn summarize(
        &self,
        route: SummaryRoute,
        messages: &[Value],
    ) -> Result<(String, Option<TokenUsage>), AdapterError> {
        let summary_model = self.request_model(self.summary_model_name(route));
        let mut prepared_messages = messages.to_vec();
        crate::request_policy::prepare_messages(
            self.provider.as_deref(),
            &self.base_url,
            &mut prepared_messages,
        );
        let mut body = json!({"model": summary_model, "messages": prepared_messages});
        if let Some(cap) = self.output_tokens_cap {
            let param = crate::request_policy::max_tokens_param(
                self.provider.as_deref(),
                &self.base_url,
                &self.model,
            )
            .unwrap_or("max_tokens");
            body[param] = json!(cap);
        }
        // Summary reasoning controls (`auxiliary.compression.reasoning_effort` folded on the
        // task route): auxiliary calls never inherit a profile default reasoning config.
        let reasoning_request =
            crate::request_policy::ReasoningRequest::from_config(self.reasoning.as_ref());
        let policy_context = crate::request_policy::ProviderRequestContext {
            provider: self.provider.as_deref(),
            base_url: &self.base_url,
            model: &self.model,
            reasoning: reasoning_request.as_ref(),
            session_id: self.session_scope.as_deref(),
            is_auxiliary: true,
            ..Default::default()
        };
        let reasoning_plan = crate::request_policy::build_request_plan(&policy_context);
        reasoning_plan.apply_to_body(&mut body);
        apply_extra_body(&mut body, &self.extra_body);
        record_request_trace(
            &self.request_trace,
            "chat_completions",
            self.provider.clone(),
            &self.model,
            &self.base_url,
            &body,
        );
        let endpoint = self.request_endpoint()?;
        let mut request = self.client.post(endpoint).json(&body);
        request = self.authorize_request(request, self.request_key()?)?;
        let response = request.send().await.map_err(transport_failure)?;
        if !response.status().is_success() {
            return Err(response_failure(response).await);
        }
        let body = read_response(response).await?;
        let completion: Completion = serde_json::from_slice(&body).map_err(|_| {
            summary_failure(FailureKind::InvalidJson, "invalid model response", None)
        })?;
        let usage = normalize_usage_with_tier(
            completion.usage.as_ref(),
            UsageMode::Chat,
            completion.service_tier.as_deref(),
        );
        let choice = completion.choices.into_iter().next().ok_or_else(|| {
            summary_failure(FailureKind::Empty, "model response has no choices", usage)
        })?;
        if choice
            .finish_reason
            .as_deref()
            .is_some_and(|reason| reason.eq_ignore_ascii_case("length"))
        {
            return Err(summary_failure(
                FailureKind::Truncated,
                TRUNCATED_SUMMARY,
                usage,
            ));
        }
        let text = choice
            .message
            .content
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| {
                summary_failure(FailureKind::Empty, "summary response was empty", usage)
            })?;
        Ok((text, usage))
    }

    /// One logical turn: truncated text is continued, a truncated tool call is retried with
    /// a boosted `max_tokens`, and a content-filter finish becomes a reply.
    async fn complete(
        &self,
        history: &[Message],
        output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        let mut recovery = Recovery::new(self.stream, self.output_tokens_cap, None);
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
        let mut messages =
            Vec::with_capacity(history.len() + usize::from(self.system_prompt.is_some()));
        if let Some(prompt) = &self.system_prompt {
            messages.push(json!({"role": "system", "content": prompt}));
        }
        for message in history {
            let wire_message = match message {
                Message::User { content } => json!({"role": "user", "content": content}),
                Message::Assistant { content, reasoning } => {
                    let mut wire = json!({"role": "assistant", "content": content});
                    self.reasoning_route.shape(&mut wire, reasoning);
                    wire
                }
                Message::AssistantToolCalls {
                    calls,
                    content,
                    reasoning,
                } if tools_enabled => {
                    let calls: Vec<_> = calls.iter().map(|call| json!({
                        "id": call.id, "type": "function",
                        "function": {"name": call.name, "arguments": call.arguments.to_string()}
                    })).collect();
                    let mut wire =
                        json!({"role": "assistant", "content": content, "tool_calls": calls});
                    self.reasoning_route.shape(&mut wire, reasoning);
                    wire
                }
                Message::Tool {
                    tool_call_id,
                    content,
                    ..
                } if tools_enabled => {
                    json!({"role": "tool", "tool_call_id": tool_call_id, "content": content})
                }
                _ => {
                    return Err(
                        io::Error::other("enable a toolset to replay a tool session").into(),
                    );
                }
            };
            messages.push(wire_message);
        }
        let profile =
            crate::request_policy::resolve_profile_name(self.provider.as_deref(), &self.base_url);
        let api_key = self.key.clone().unwrap_or_default();
        let lmstudio_options = if profile.as_deref() == Some("lmstudio") {
            Some(self.lmstudio_options(&self.model, api_key.trim()).await)
        } else {
            None
        };
        let ollama_thinking =
            if profile.as_deref() == Some("ollama-cloud") && self.reasoning.is_some() {
                self.ollama_thinking(&self.model, api_key.trim()).await
            } else {
                None
            };
        let reasoning_request =
            crate::request_policy::ReasoningRequest::from_config(self.reasoning.as_ref());
        let policy_context = crate::request_policy::ProviderRequestContext {
            provider: self.provider.as_deref(),
            base_url: &self.base_url,
            model: &self.model,
            reasoning: reasoning_request.as_ref(),
            lmstudio_reasoning_options: lmstudio_options.as_deref(),
            ollama_supports_thinking: ollama_thinking,
            session_id: self.session_scope.as_deref(),
            ..Default::default()
        };
        let policy = crate::request_policy::build_request_plan(&policy_context);
        crate::request_policy::prepare_messages(
            self.provider.as_deref(),
            &self.base_url,
            &mut messages,
        );
        let request_model = self.request_model(&self.model);
        let mut body = json!({"model": request_model, "messages": messages, "stream": self.stream});
        if tools_enabled {
            body["tools"] = json!(self.tools);
        }
        let cap = max_tokens.or_else(|| {
            crate::route_settings::default_max_tokens(
                self.provider.as_deref(),
                &self.base_url,
                &self.model,
            )
        });
        if let Some(cap) = cap {
            let param = crate::request_policy::max_tokens_param(
                self.provider.as_deref(),
                &self.base_url,
                &self.model,
            )
            .unwrap_or("max_tokens");
            body[param] = json!(cap);
        }
        policy.apply_to_body(&mut body);
        apply_extra_body(&mut body, &self.extra_body);
        if let Some(tier) = self.service_tier.as_deref() {
            body["service_tier"] = json!(tier);
        }
        if let Some(trace) = &self.request_trace {
            trace.record(
                "chat_completions",
                self.provider.clone(),
                &self.model,
                &self.base_url,
                &body,
            );
        }
        let endpoint = self.request_endpoint()?;
        let mut request = self.client.post(endpoint).json(&body);
        if !policy.headers.is_empty() {
            let mut headers = reqwest::header::HeaderMap::new();
            for (name, value) in &policy.headers {
                let name = reqwest::header::HeaderName::from_bytes(name.trim().as_bytes())
                    .map_err(|_| io::Error::other("invalid request header name"))?;
                let mut value = reqwest::header::HeaderValue::from_str(value)
                    .map_err(|_| io::Error::other("invalid request header value"))?;
                value.set_sensitive(true);
                headers.insert(name, value);
            }
            request = request.headers(headers);
        }
        request = self.authorize_request(request, self.request_key()?)?;
        let response = request.send().await.map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            return Err(response_failure(response).await);
        }
        if self.stream {
            return read_stream(response, output, tools_enabled).await;
        }
        let body = read_response(response).await?;
        let completion: Completion = serde_json::from_slice(&body)
            .map_err(|_| io::Error::other("invalid model response"))?;
        let usage = completion.usage.clone();
        let served_tier = completion.service_tier.clone();
        let choice = completion
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| io::Error::other("model response has no choices"))?;
        let message = choice.message;
        if message.role != "assistant" || message.function_call.is_some() {
            return Err(io::Error::other("invalid assistant message").into());
        }
        let reasoning_details = message.reasoning_details.clone().unwrap_or_default();
        let reasoning_plain = message
            .reasoning_content
            .as_deref()
            .or(message.reasoning.as_deref())
            .map(str::to_owned);
        let reasoning =
            reasoning_stream::chat_carrier(reasoning_plain.as_deref(), &reasoning_details);
        let readable = hermes_contracts::reasoning::reasoning_text(&reasoning);
        if !readable.is_empty() {
            output.push_reasoning(readable).await?;
        }
        let calls = message.tool_calls.unwrap_or_default();
        let reason = choice.finish_reason.as_deref();
        if reason.is_some_and(is_length) && (calls.is_empty() || tools_enabled) {
            report_normalized_usage_with_tier(
                output,
                usage.as_ref(),
                UsageMode::Chat,
                served_tier.as_deref(),
            )
            .await?;
            return Ok(Attempt::Truncated {
                text: message.content.unwrap_or_default(),
                has_call: !calls.is_empty(),
            });
        }
        if reason.is_some_and(is_content_filter) && calls.is_empty() {
            report_normalized_usage_with_tier(
                output,
                usage.as_ref(),
                UsageMode::Chat,
                served_tier.as_deref(),
            )
            .await?;
            return Ok(Attempt::Refused(message.content.unwrap_or_default()));
        }
        if tools_enabled
            && reason.is_some_and(|reason| reason.eq_ignore_ascii_case("tool_calls"))
            && !calls.is_empty()
        {
            let calls = calls
                .into_iter()
                .map(WireCall::into_call)
                .collect::<Result<_, _>>()?;
            report_normalized_usage_with_tier(
                output,
                usage.as_ref(),
                UsageMode::Chat,
                served_tier.as_deref(),
            )
            .await?;
            return Ok(Attempt::Reply(ModelReply::ToolCalls {
                reasoning,
                calls,
                content: message.content,
            }));
        }
        if !calls.is_empty() || !reason.is_none_or(|reason| reason.eq_ignore_ascii_case("stop")) {
            return Err(
                io::Error::other("model did not return a completed supported reply").into(),
            );
        }
        let content = message.content.unwrap_or_default();
        report_normalized_usage_with_tier(
            output,
            usage.as_ref(),
            UsageMode::Chat,
            served_tier.as_deref(),
        )
        .await?;
        if truncation::strip_think_blocks(&content).trim().is_empty() {
            let thinking = !reasoning.is_empty()
                || [&message.reasoning_content, &message.reasoning]
                    .into_iter()
                    .any(|r| r.as_deref().is_some_and(|r| !r.trim().is_empty()));
            return Ok(Attempt::Blank {
                thinking,
                inline: !content.trim().is_empty(),
            });
        }
        Ok(Attempt::Reply(ModelReply::Text {
            reasoning,
            chunks: vec![content],
        }))
    }
}

/// `finish_reason` values upstream maps to `length`.
fn is_length(reason: &str) -> bool {
    reason.eq_ignore_ascii_case("length")
}

/// `finish_reason` values upstream routes to the content-policy refusal handler.
fn is_content_filter(reason: &str) -> bool {
    reason.eq_ignore_ascii_case("content_filter")
        || reason.eq_ignore_ascii_case("guardrail_intervened")
}

fn model_endpoint(base_url: &str) -> Result<(Client, Url)> {
    let endpoint = Url::parse(base_url).context("invalid model base URL")?;
    let validation_endpoint = if endpoint.query().is_some()
        && endpoint
            .query_pairs()
            .all(|(key, _)| key.eq_ignore_ascii_case("api-version"))
    {
        let mut stripped = endpoint.clone();
        stripped.set_query(None);
        stripped
    } else {
        endpoint.clone()
    };
    let client = build_client(&validation_endpoint, &[], &TlsConfig::default())?;
    Ok((client, endpoint))
}

pub(super) fn merge_headers(existing: &mut Vec<(String, String)>, headers: &[(String, String)]) {
    for (name, value) in headers {
        if let Some((_, current)) = existing
            .iter_mut()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
        {
            *current = value.clone();
        } else {
            existing.push((name.clone(), value.clone()));
        }
    }
}

/// Record the final request body on an attached trace (no-op without one).
pub(super) fn record_request_trace(
    trace: &Option<crate::request_trace::RequestTrace>,
    api_mode: &'static str,
    provider: Option<String>,
    model: &str,
    base_url: &str,
    body: &Value,
) {
    if let Some(trace) = trace {
        trace.record(api_mode, provider, model, base_url, body);
    }
}

fn apply_extra_body(body: &mut Value, extra_body: &serde_json::Map<String, Value>) {
    if extra_body.is_empty() {
        return;
    }
    if let Some(body) = body.as_object_mut() {
        for (key, value) in extra_body {
            body.insert(key.clone(), value.clone());
        }
    }
}

fn expand_home(path: &str) -> std::path::PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return std::path::PathBuf::from(home).join(rest);
    }
    std::path::PathBuf::from(path)
}

fn is_loopback(endpoint: &Url) -> bool {
    endpoint.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

/// The HTTP client for `endpoint` with a custom provider's `extra_headers` and TLS settings
/// on every request. Header values may carry credentials, so they are marked sensitive and
/// never shown in errors.
pub(super) fn build_client(
    endpoint: &Url,
    extra_headers: &[(String, String)],
    tls: &TlsConfig,
) -> Result<Client> {
    let loopback = is_loopback(endpoint);
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in extra_headers {
        let name = reqwest::header::HeaderName::from_bytes(name.trim().as_bytes())
            .map_err(|_| anyhow::anyhow!("invalid extra_headers name"))?;
        let mut value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|_| anyhow::anyhow!("invalid extra_headers value"))?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    let api_version_query = endpoint.query().is_some()
        && endpoint
            .query_pairs()
            .all(|(key, _)| key.eq_ignore_ascii_case("api-version"));
    ensure!(
        endpoint.host().is_some()
            && (endpoint.scheme() == "https" || (endpoint.scheme() == "http" && loopback))
            && endpoint.username().is_empty()
            && endpoint.password().is_none()
            && (endpoint.query().is_none() || api_version_query)
            && endpoint.fragment().is_none(),
        "use an HTTPS base URL or loopback HTTP, without embedded credentials, query, or fragment"
    );
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers);
    if tls.insecure {
        eprintln!(
            "Warning: TLS certificate verification DISABLED (ssl_verify: false) for {} — this is intended for local development only and is unsafe on any network you do not fully control.",
            endpoint.as_str()
        );
        builder = builder.danger_accept_invalid_certs(true);
    } else {
        let explicit_ca = tls
            .ca_bundle
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty());
        let env_ca = hermes_config::credentials::get("SSL_CERT_FILE")
            .filter(|path| !path.trim().is_empty())
            .or_else(|| {
                hermes_config::credentials::get("HERMES_CA_BUNDLE")
                    .filter(|path| !path.trim().is_empty())
            });
        if let Some(path) = explicit_ca {
            let expanded = expand_home(path);
            match std::fs::read(&expanded) {
                Ok(pem) => match reqwest::Certificate::from_pem_bundle(&pem) {
                    Ok(certs) if !certs.is_empty() => {
                        // An explicit provider bundle replaces the built-in trust store.
                        builder = builder.tls_built_in_root_certs(false);
                        for cert in certs {
                            builder = builder.add_root_certificate(cert);
                        }
                    }
                    Ok(_) => eprintln!(
                        "Warning: ssl_ca_cert {path} contained no certificates — using the OS trust store instead"
                    ),
                    Err(_) => eprintln!(
                        "Warning: ssl_ca_cert {path} could not be parsed as PEM — using the OS trust store instead"
                    ),
                },
                Err(_) => eprintln!(
                    "Warning: ssl_ca_cert path does not exist: {path} — using the OS trust store instead"
                ),
            }
        } else if let Some(path) = env_ca {
            let expanded = expand_home(path.trim());
            if let Ok(pem) = std::fs::read(&expanded)
                && let Ok(certs) = reqwest::Certificate::from_pem_bundle(&pem)
            {
                for cert in certs {
                    builder = builder.add_root_certificate(cert);
                }
            }
        }
    }
    Ok(if loopback {
        builder.no_proxy()
    } else {
        builder
    }
    .build()?)
}

/// A transport error typed the way upstream's classifier reads it: timeouts, TLS certificate
/// failures and every other connection failure.
pub(super) fn transport_failure(error: reqwest::Error) -> AdapterError {
    let error = error.without_url();
    let kind = if error.is_timeout() {
        FailureKind::Timeout
    } else if is_certificate_error(&error) {
        FailureKind::Certificate
    } else {
        FailureKind::Connection
    };
    ModelFailure::new(kind, error.to_string()).into()
}

fn is_certificate_error(error: &reqwest::Error) -> bool {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if cause.to_string().to_lowercase().contains("certificate") {
            return true;
        }
        source = cause.source();
    }
    false
}

/// Capture classifier-relevant response headers (`retry-after`, reset hints).
pub(super) fn error_headers(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    let mut captured = Vec::new();
    for (name, value) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        if (lower == "retry-after"
            || lower == "x-ratelimit-reset"
            || lower.starts_with("anthropic-ratelimit-unified-"))
            && let Ok(text) = value.to_str()
        {
            captured.push((lower, text.trim().to_owned()));
        }
    }
    captured
}

/// Read a bounded error body (64 KiB) and its status/headers from a non-success response.
pub(super) async fn read_error_response(
    mut response: reqwest::Response,
) -> (reqwest::StatusCode, Vec<(String, String)>, Vec<u8>) {
    let status = response.status();
    let headers = error_headers(response.headers());
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok().flatten() {
        if chunk.len() > MAX_ERROR_BODY_BYTES.saturating_sub(body.len()) {
            let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(body.len());
            body.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
            break;
        }
        body.extend_from_slice(&chunk);
    }
    (status, headers, body)
}

/// Build the typed HTTP failure from an already-read error body and headers.
pub(super) fn http_failure_with_body(
    status: reqwest::StatusCode,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> AdapterError {
    let body = String::from_utf8_lossy(&body).trim().to_owned();
    ModelFailure::http(status.as_u16(), format!("model HTTP status {status}"))
        .with_error_response((!body.is_empty()).then_some(body), headers)
        .into()
}

/// Read the error response body/headers and return the typed HTTP failure.
pub(super) async fn response_failure(response: reqwest::Response) -> AdapterError {
    let (status, headers, body) = read_error_response(response).await;
    http_failure_with_body(status, headers, body)
}

/// A summary response that arrived but cannot be used. Its usage is kept: upstream records
/// the call when the response arrives, before it validates the content.
pub(super) fn summary_failure(
    kind: FailureKind,
    message: &str,
    usage: Option<TokenUsage>,
) -> AdapterError {
    ModelFailure::new(kind, message).with_usage(usage).into()
}

async fn read_response(mut response: reqwest::Response) -> Result<Vec<u8>, AdapterError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_failure)? {
        if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
            return Err(io::Error::other("model response exceeds size limit").into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Deserialize)]
struct Completion {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<Value>,
    #[serde(default)]
    service_tier: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) enum UsageMode {
    Chat,
    Anthropic,
    Responses,
}

pub(super) async fn report_normalized_usage(
    output: &mut TextOutput<'_>,
    usage: Option<&Value>,
    mode: UsageMode,
) -> Result<(), AdapterError> {
    report_normalized_usage_with_tier(output, usage, mode, None).await
}

/// Report normalized usage with an optional response-level served `service_tier`
/// (OpenAI reports it on the response body, not inside `usage`).
pub(super) async fn report_normalized_usage_with_tier(
    output: &mut TextOutput<'_>,
    usage: Option<&Value>,
    mode: UsageMode,
    service_tier: Option<&str>,
) -> Result<(), AdapterError> {
    let Some(usage) = normalize_usage_with_tier(usage, mode, service_tier) else {
        return Ok(());
    };
    output.report_usage(usage).await.map_err(io::Error::other)?;
    Ok(())
}

/// The provider's usage object as normalized counters; `None` without an object.
pub(crate) fn normalize_usage(usage: Option<&Value>, mode: UsageMode) -> Option<TokenUsage> {
    normalize_usage_with_tier(usage, mode, None)
}

/// Normalized counters plus per-response pricing metadata (served tier, Anthropic fast mode and
/// a provider-reported actual cost such as OpenRouter `usage.cost`).
pub(super) fn normalize_usage_with_tier(
    usage: Option<&Value>,
    mode: UsageMode,
    service_tier: Option<&str>,
) -> Option<TokenUsage> {
    let usage = usage.filter(|usage| usage.is_object())?;
    let (raw_input, output_tokens, cache_read_tokens, cache_write_tokens) = match mode {
        UsageMode::Chat => (
            first_nonzero(usage, &[&["prompt_tokens"], &["input_tokens"]]),
            first_nonzero(usage, &[&["completion_tokens"], &["output_tokens"]]),
            first_nonzero(
                usage,
                &[
                    &["prompt_tokens_details", "cached_tokens"],
                    &["cache_read_input_tokens"],
                    &["prompt_cache_hit_tokens"],
                    &["cached_tokens"],
                ],
            ),
            first_nonzero(
                usage,
                &[
                    &["prompt_tokens_details", "cache_write_tokens"],
                    &["prompt_tokens_details", "cache_creation_input_tokens"],
                    &["cache_creation_input_tokens"],
                    &["cache_write_tokens"],
                ],
            ),
        ),
        UsageMode::Anthropic => (
            first_nonzero(usage, &[&["input_tokens"]]),
            first_nonzero(usage, &[&["output_tokens"]]),
            first_nonzero(usage, &[&["cache_read_input_tokens"]]),
            first_nonzero(usage, &[&["cache_creation_input_tokens"]]),
        ),
        UsageMode::Responses => (
            first_nonzero(usage, &[&["input_tokens"]]),
            first_nonzero(usage, &[&["output_tokens"]]),
            first_nonzero(usage, &[&["input_tokens_details", "cached_tokens"]]),
            first_nonzero(
                usage,
                &[
                    &["input_tokens_details", "cache_write_tokens"],
                    &["input_tokens_details", "cache_creation_tokens"],
                ],
            ),
        ),
    };
    // Chat Completions and Responses report prompt/input totals including cached
    // tokens. Python's normalize_usage exposes uncached input; Anthropic already
    // reports uncached input directly.
    let input_tokens = match mode {
        UsageMode::Anthropic => raw_input,
        UsageMode::Chat | UsageMode::Responses => {
            raw_input.saturating_sub(cache_read_tokens.saturating_add(cache_write_tokens))
        }
    };
    // Hidden reasoning is already inside `output_tokens`; Python reads all three wire shapes.
    let reasoning_tokens = first_nonzero(
        usage,
        &[
            &["output_tokens_details", "reasoning_tokens"],
            &["completion_tokens_details", "reasoning_tokens"],
            &["output_tokens_details", "thinking_tokens"],
        ],
    );
    // Anthropic (and Kimi's Messages wire) names the 1-hour cache write tier.
    let cache_write_1h_tokens =
        first_nonzero(usage, &[&["cache_creation", "ephemeral_1h_input_tokens"]])
            .min(cache_write_tokens);
    let served_tier = service_tier
        .map(str::trim)
        .filter(|tier| !tier.is_empty())
        .or_else(|| usage.get("service_tier").and_then(Value::as_str))
        .map(ServiceTier::from_wire)
        .unwrap_or_default();
    let fast_mode = usage
        .get("speed")
        .and_then(Value::as_str)
        .is_some_and(|speed| speed.trim().eq_ignore_ascii_case("fast"));
    let actual_cost_usd = ["cost", "total_cost"]
        .iter()
        .find_map(|key| usage_cost(usage.get(*key)));
    Some(TokenUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        reasoning_tokens,
        cache_write_1h_tokens,
        service_tier: served_tier,
        fast_mode,
        actual_cost_usd,
    })
}

/// A provider-reported non-negative finite USD cost (number or numeric string, never a bool).
fn usage_cost(value: Option<&Value>) -> Option<f64> {
    let value = match value? {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn first_nonzero(value: &Value, paths: &[&[&str]]) -> u64 {
    paths
        .iter()
        .filter_map(|path| path.iter().try_fold(value, |value, key| value.get(*key)))
        .map(usage_count)
        .find(|count| *count != 0)
        .unwrap_or(0)
}

// Match Python int()-style provider counters while retaining bounded Rust event
// fields: numeric strings parse as integers, positive floats truncate, invalid
// and negative values become zero, and values above u64::MAX saturate.
fn usage_count(value: &Value) -> u64 {
    match value {
        Value::Number(number) => {
            if let Some(count) = number.as_u64() {
                count
            } else if let Some(count) = number.as_i64() {
                count.max(0) as u64
            } else if let Some(count) = number.as_f64() {
                if !count.is_finite() || count <= 0.0 {
                    0
                } else if count >= u64::MAX as f64 {
                    u64::MAX
                } else {
                    count.trunc() as u64
                }
            } else {
                0
            }
        }
        Value::String(value) => {
            let value = value.trim();
            let (negative, digits) = if let Some(rest) = value.strip_prefix('-') {
                (true, rest)
            } else if let Some(rest) = value.strip_prefix('+') {
                (false, rest)
            } else {
                (false, value)
            };
            let bytes = digits.as_bytes();
            let valid_digits = !bytes.is_empty()
                && bytes.iter().enumerate().all(|(index, byte)| {
                    byte.is_ascii_digit()
                        || (*byte == b'_'
                            && index > 0
                            && index + 1 < bytes.len()
                            && bytes[index - 1].is_ascii_digit()
                            && bytes[index + 1].is_ascii_digit())
                });
            if !valid_digits || negative {
                0
            } else {
                digits
                    .replace('_', "")
                    .parse::<u128>()
                    .unwrap_or(u128::MAX)
                    .min(u64::MAX as u128) as u64
            }
        }
        _ => 0,
    }
}

#[derive(Deserialize)]
struct Choice {
    finish_reason: Option<String>,
    message: Reply,
}

#[derive(Deserialize)]
struct Reply {
    role: String,
    #[serde(default)]
    tool_calls: Option<Vec<WireCall>>,
    function_call: Option<serde_json::Value>,
    content: Option<String>,
    /// Reasoning text carriers (`reasoning_content` / `reasoning`) and structured replay details.
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    reasoning_details: Option<Vec<Value>>,
}

impl ChatModel {
    /// The system prompt this client sends, if any.
    pub fn system_prompt(&self) -> Option<&str> {
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => model.system_prompt.as_deref(),
            Self::Messages(model) => model.system_prompt.as_deref(),
            Self::Responses(model) => model.system_prompt.as_deref(),
            Self::Bedrock(model) => model.system_prompt.as_deref(),
            Self::Gemini(model) => model.system_prompt.as_deref(),
        }
    }
}

/// Swap the stored prompt inside `current`, keeping request-level text layered after it.
fn swap_stored_prompt(current: &mut Option<String>, previous: &str, rebuilt: &str) {
    let next = match current.as_deref() {
        Some(text) if !previous.is_empty() => match text.strip_prefix(previous) {
            Some(rest) => format!("{rebuilt}{rest}"),
            None => return,
        },
        Some(text) => format!("{rebuilt}\n\n{text}"),
        None => rebuilt.to_owned(),
    };
    *current = Some(next);
}

impl ChatModel {
    /// Switch the model name for the rest of the session. A scripted fixture has no
    /// model to switch and reports `false`.
    pub fn set_name(&mut self, name: &str, config: &hermes_config::model::ModelConfig) -> bool {
        let slot = match self {
            Self::Fixture(_) => return false,
            Self::Completions(model) => {
                model.reasoning_route = reasoning_replay::ChatRoute::resolve(&model.endpoint, name);
                model.reasoning = config.reasoning_for_model(name);
                &mut model.model
            }
            Self::Messages(model) => {
                model.reasoning = config.reasoning_for_model(name);
                &mut model.model
            }
            Self::Responses(model) => {
                model.reasoning = config.reasoning_for_model(name);
                &mut model.model
            }
            Self::Bedrock(model) => {
                model.reasoning = config.reasoning_for_model(name);
                &mut model.model
            }
            Self::Gemini(model) => {
                model.reasoning = config.reasoning_for_model(name);
                &mut model.model
            }
        };
        name.clone_into(slot);
        true
    }

    /// The reasoning setting currently applied to this client.
    pub fn reasoning(&self) -> Option<&hermes_config::model::ReasoningConfig> {
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => model.reasoning.as_ref(),
            Self::Messages(model) => model.reasoning.as_ref(),
            Self::Responses(model) => model.reasoning.as_ref(),
            Self::Bedrock(model) => model.reasoning.as_ref(),
            Self::Gemini(model) => model.reasoning.as_ref(),
        }
    }

    /// Apply a `/model --reasoning` selection to the live client.
    pub fn set_reasoning(&mut self, reasoning: Option<hermes_config::model::ReasoningConfig>) {
        match self {
            Self::Fixture(_) => {}
            Self::Completions(model) => model.reasoning = reasoning,
            Self::Messages(model) => model.reasoning = reasoning,
            Self::Responses(model) => model.reasoning = reasoning,
            Self::Bedrock(model) => model.reasoning = reasoning,
            Self::Gemini(model) => model.reasoning = reasoning,
        }
    }

    /// Update the active prompt-cache tier (the adaptive `auto` upgrade or a reset).
    pub fn set_cache_ttl(&mut self, ttl: hermes_config::model::CacheTtl) {
        if let Self::Messages(model) = self {
            model.set_cache_ttl(ttl);
        }
    }

    /// The active prompt-cache tier/disable setting of an Anthropic Messages client.
    pub fn cache_ttl(&self) -> Option<hermes_config::model::CacheTtl> {
        match self {
            Self::Messages(model) => Some(model.cache_ttl()),
            _ => None,
        }
    }

    /// Whether this client was configured with `prompt_caching.cache_ttl: auto`.
    pub fn cache_ttl_auto(&self) -> bool {
        matches!(self, Self::Messages(model) if model.cache_ttl_auto())
    }

    /// Whether an `auto` session is awaiting its first 5m expiry to upgrade to 1h.
    pub fn cache_tier_adaptive(&self) -> bool {
        matches!(self, Self::Messages(model) if model.cache_tier_adaptive())
    }

    /// Replace the static prefix and session-prompt boundaries used for early breakpoints.
    pub fn set_cache_boundaries(
        &mut self,
        static_prefix: Option<String>,
        session_prompt: Option<String>,
    ) {
        if let Self::Messages(model) = self {
            model.set_cache_boundaries(static_prefix, session_prompt);
        }
    }

    /// Replace the session-pinned prompt when the interactive REPL switches sessions.
    pub fn set_system_prompt(&mut self, prompt: Option<String>) {
        let slot = match self {
            Self::Fixture(_) => return,
            Self::Completions(model) => &mut model.system_prompt,
            Self::Messages(model) => &mut model.system_prompt,
            Self::Responses(model) => &mut model.system_prompt,
            Self::Bedrock(model) => &mut model.system_prompt,
            Self::Gemini(model) => &mut model.system_prompt,
        };
        *slot = prompt;
    }

    /// Replace the wire tool array after switching to a session with a restored `tools[]` pin.
    pub fn set_tool_definitions(&mut self, definitions: Vec<Value>) {
        match self {
            Self::Fixture(_) => {}
            Self::Completions(model) => model.tools = definitions,
            Self::Messages(model) => model.tools = definitions,
            Self::Responses(model) => model.tools = definitions,
            Self::Bedrock(model) => model.tools = definitions,
            Self::Gemini(model) => model.tools = definitions,
        }
    }

    /// Set (or clear) the note prefixed to the newest user message in each request. It is
    /// API-local: the stored transcript never carries it.
    pub fn set_api_note(&mut self, note: Option<String>) {
        match self {
            Self::Fixture(_) => {}
            Self::Completions(model) => model.api_note = note,
            Self::Messages(model) => model.api_note = note,
            Self::Responses(model) => model.api_note = note,
            Self::Bedrock(model) => model.api_note = note,
            Self::Gemini(model) => model.api_note = note,
        }
    }

    fn api_note(&self) -> Option<&str> {
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => model.api_note.as_deref(),
            Self::Messages(model) => model.api_note.as_deref(),
            Self::Responses(model) => model.api_note.as_deref(),
            Self::Bedrock(model) => model.api_note.as_deref(),
            Self::Gemini(model) => model.api_note.as_deref(),
        }
    }

    /// The configured model name; a scripted fixture has none.
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => Some(&model.model),
            Self::Messages(model) => Some(&model.model),
            Self::Responses(model) => Some(&model.model),
            Self::Bedrock(model) => Some(&model.model),
            Self::Gemini(model) => Some(&model.model),
        }
    }

    /// The configured provider name, when known.
    pub fn provider(&self) -> Option<&str> {
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => model.provider.as_deref(),
            Self::Messages(model) => model.provider.as_deref(),
            Self::Responses(model) => model.provider.as_deref(),
            Self::Bedrock(model) => model.provider.as_deref(),
            Self::Gemini(model) => model.provider.as_deref(),
        }
    }
}

#[async_trait]
impl Model for ChatModel {
    fn replace_system_prompt(&mut self, previous: &str, rebuilt: &str) {
        let slot = match self {
            Self::Fixture(_) => return,
            Self::Completions(model) => &mut model.system_prompt,
            Self::Messages(model) => &mut model.system_prompt,
            Self::Responses(model) => &mut model.system_prompt,
            Self::Bedrock(model) => &mut model.system_prompt,
            Self::Gemini(model) => &mut model.system_prompt,
        };
        swap_stored_prompt(slot, previous, rebuilt);
    }

    async fn reply(
        &mut self,
        messages: &[Message],
        output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        let noted;
        let messages = match self.api_note() {
            Some(note) => {
                let mut copy = messages.to_vec();
                if let Some(Message::User { content }) = copy
                    .iter_mut()
                    .rev()
                    .find(|message| matches!(message, Message::User { .. }))
                {
                    *content = format!("{note}\n\n{content}");
                }
                noted = copy;
                &noted[..]
            }
            None => messages,
        };
        let Some(mut pool) = self.take_pool() else {
            return self.reply_once(messages, output).await;
        };
        let result = self.reply_pooled(&mut pool, messages, output).await;
        if let Some(slot) = self.pool_slot() {
            *slot = Some(pool);
        }
        result
    }

    async fn summarize(&mut self, messages: &[Value]) -> Result<String, AdapterError> {
        Ok(self.summarize_counted(messages).await?.0)
    }

    async fn summarize_counted(
        &mut self,
        messages: &[Value],
    ) -> Result<(String, Option<TokenUsage>), AdapterError> {
        self.summarize_counted_on(SummaryRoute::Configured, messages)
            .await
    }

    fn has_distinct_summary_model(&self) -> bool {
        if self.auxiliary().is_some() {
            return true;
        }
        match self {
            Self::Fixture(_) => false,
            Self::Completions(model) => model.summary_model.is_some(),
            Self::Messages(model) => model.summary_model.is_some(),
            Self::Responses(model) => model.summary_model.is_some(),
            Self::Bedrock(model) => model.summary_model.is_some(),
            Self::Gemini(model) => model.summary_model.is_some(),
        }
    }

    async fn summarize_counted_on(
        &mut self,
        route: SummaryRoute,
        messages: &[Value],
    ) -> Result<(String, Option<TokenUsage>), AdapterError> {
        if route == SummaryRoute::Configured
            && let Some(auxiliary) = self.auxiliary_mut()
        {
            let mut last_error: Option<AdapterError> = None;
            for index in 0..auxiliary.candidates.len() {
                let result = {
                    let candidate = &mut auxiliary.candidates[index];
                    match candidate.timeout {
                        Some(timeout) => tokio::time::timeout(
                            timeout,
                            candidate
                                .model
                                .summarize_counted_on(SummaryRoute::Configured, messages),
                        )
                        .await
                        .unwrap_or_else(|_| {
                            Err(ModelFailure::new(
                                FailureKind::Timeout,
                                format!(
                                    "auxiliary compression call timed out after {:.1}s",
                                    timeout.as_secs_f64()
                                ),
                            )
                            .into())
                        }),
                        None => {
                            candidate
                                .model
                                .summarize_counted_on(SummaryRoute::Configured, messages)
                                .await
                        }
                    }
                };
                match result {
                    Ok(reply) => {
                        auxiliary.active = index;
                        return Ok(reply);
                    }
                    Err(error) => {
                        let class = crate::auxiliary_recovery::classify_error(&*error);
                        if !class.fallback_eligible() {
                            return Err(error);
                        }
                        last_error = Some(error);
                    }
                }
            }
            if let Some(error) = last_error {
                return Err(error);
            }
            return Err(ModelFailure::new(
                FailureKind::NoProvider,
                "no auxiliary compaction route resolved",
            )
            .into());
        }
        match self {
            Self::Fixture(model) => Ok((model.summarize(messages).await?, None)),
            Self::Completions(model) => model.summarize(route, messages).await,
            Self::Messages(model) => model.summarize(route, messages).await,
            Self::Responses(model) => model.summarize(route, messages).await,
            Self::Bedrock(model) => model.summarize(route, messages).await,
            Self::Gemini(model) => model.summarize(route, messages).await,
        }
    }

    fn summary_billing_route(
        &self,
        route: SummaryRoute,
    ) -> Option<hermes_runtime::pricing::BillingRoute> {
        if route == SummaryRoute::Configured
            && let Some(auxiliary) = self.auxiliary()
        {
            let candidate = auxiliary
                .candidates
                .get(auxiliary.active)
                .or_else(|| auxiliary.candidates.first())?;
            let mut billing = candidate.model.billing_route()?;
            billing.provider.clone_from(&candidate.provider);
            return Some(billing);
        }
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => Some(model.summary_billing_route(route)),
            Self::Messages(model) => Some(model.summary_billing_route(route)),
            Self::Responses(model) => Some(model.summary_billing_route(route)),
            Self::Bedrock(model) => Some(model.summary_billing_route(route)),
            Self::Gemini(model) => Some(model.summary_billing_route(route)),
        }
    }

    fn billing_route(&self) -> Option<hermes_runtime::pricing::BillingRoute> {
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => Some(model.billing_route()),
            Self::Messages(model) => Some(model.billing_route()),
            Self::Responses(model) => Some(model.billing_route()),
            Self::Bedrock(model) => Some(model.billing_route()),
            Self::Gemini(model) => Some(model.billing_route()),
        }
    }

    fn set_max_output_tokens(&mut self, cap: Option<u64>) {
        let cap = cap.and_then(|value| u32::try_from(value.max(1)).ok());
        match self {
            Self::Fixture(_) => {}
            Self::Completions(model) => model.output_tokens_cap = cap,
            Self::Messages(model) => model.output_tokens_cap = cap,
            Self::Responses(model) => model.output_tokens_cap = cap,
            Self::Bedrock(model) => model.output_tokens_cap = cap,
            Self::Gemini(model) => model.output_tokens_cap = cap,
        }
    }

    fn max_output_tokens(&self) -> Option<u64> {
        match self {
            Self::Fixture(_) => None,
            Self::Completions(model) => model.output_tokens_cap.map(u64::from),
            Self::Messages(model) => model.output_tokens_cap.map(u64::from),
            Self::Responses(model) => model.output_tokens_cap.map(u64::from),
            Self::Bedrock(model) => model.output_tokens_cap.map(u64::from),
            Self::Gemini(model) => model.output_tokens_cap.map(u64::from),
        }
    }
}

/// The body an adapter sends for a compaction request, for `hermes compaction plan --wire-api`.
pub fn summary_wire_body(mode: &str, model: &str, request: &[Value]) -> Result<Value> {
    let base = "http://127.0.0.1:9/v1";
    match mode {
        "anthropic_messages" => {
            Ok(
                Messages::with_system_prompt(base, model.to_owned(), false, Vec::new(), None)?
                    .summary_body(request)?,
            )
        }
        "codex_responses" => {
            Ok(
                Responses::with_system_prompt(base, model.to_owned(), false, Vec::new(), None)?
                    .summary_body(request)?,
            )
        }
        "bedrock_converse" => {
            Ok(
                Bedrock::with_system_prompt(base, model.to_owned(), false, Vec::new(), None)?
                    .summary_body(request)?,
            )
        }
        "gemini_native" => {
            Ok(
                Gemini::with_system_prompt(base, model.to_owned(), false, Vec::new(), None)?
                    .summary_body(request)?,
            )
        }
        _ => anyhow::bail!("unsupported wire api"),
    }
}

/// Split a chat-shaped compaction request into its system text and typed history so each
/// adapter can reuse its normal request builder (upstream converts the same `[system, ...]`
/// messages per api_mode).
fn summary_history(messages: &[Value]) -> io::Result<(Option<String>, Vec<Message>)> {
    let bad = || io::Error::other("invalid summary request");
    let mut system = None;
    let mut history = Vec::new();
    for message in messages {
        let content = message["content"].as_str().unwrap_or_default().to_owned();
        match message["role"].as_str() {
            Some("system") => system = Some(content),
            Some("user") => history.push(Message::User { content }),
            Some("tool") => history.push(Message::Tool {
                tool_call_id: message["tool_call_id"].as_str().ok_or_else(bad)?.to_owned(),
                content,
                effect_disposition: None,
            }),
            Some("assistant") => match message["tool_calls"].as_array() {
                Some(calls) if !calls.is_empty() => {
                    let calls = calls
                        .iter()
                        .map(|call| {
                            let function = &call["function"];
                            Ok(ToolCall {
                                id: call["id"].as_str().ok_or_else(bad)?.to_owned(),
                                name: function["name"].as_str().ok_or_else(bad)?.to_owned(),
                                arguments: function["arguments"]
                                    .as_str()
                                    .and_then(|raw| serde_json::from_str(raw).ok())
                                    .filter(Value::is_object)
                                    .unwrap_or_else(|| json!({})),
                            })
                        })
                        .collect::<io::Result<Vec<_>>>()?;
                    history.push(Message::AssistantToolCalls {
                        calls,
                        content: (!content.is_empty()).then_some(content),
                        reasoning: Vec::new(),
                    });
                }
                _ => history.push(Message::Assistant {
                    content,
                    reasoning: Vec::new(),
                }),
            },
            _ => return Err(bad()),
        }
    }
    Ok((system, history))
}

#[derive(Deserialize)]
struct StreamFrame {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    usage: Option<Value>,
    #[serde(default)]
    service_tier: Option<String>,
}

#[derive(Deserialize)]
struct StreamChoice {
    index: usize,
    delta: Delta,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Delta {
    role: Option<String>,
    content: Option<String>,
    tool_calls: Option<Vec<CallDelta>>,
    function_call: Option<serde_json::Value>,
    /// Reasoning text carriers and structured OpenRouter-style replay details.
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    reasoning_details: Option<Vec<Value>>,
}

fn response_events(response: reqwest::Response) -> impl Stream<Item = Result<Event, AdapterError>> {
    let chunks = stream::try_unfold((response, 0), |(mut response, total)| async move {
        let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        else {
            return Ok::<_, AdapterError>(None);
        };
        if chunk.len() > MAX_RESPONSE_BYTES - total {
            return Err(io::Error::other("model response exceeds size limit").into());
        }
        let size = chunk.len();
        Ok(Some((chunk, (response, total + size))))
    });
    chunks.eventsource().map(|event| {
        event.map_err(|error| match error {
            EventStreamError::Transport(source) => source,
            _ => io::Error::other("invalid model stream").into(),
        })
    })
}

async fn read_stream(
    response: reqwest::Response,
    output: &mut TextOutput<'_>,
    tools_enabled: bool,
) -> Result<Attempt, AdapterError> {
    let mut events = Box::pin(response_events(response));
    let mut text = String::new();
    let mut finish = None;
    let mut calls = BTreeMap::<usize, PartialCall>::new();
    let mut usage = None;
    let mut served_tier: Option<String> = None;
    let mut watch = repetition::RunawayStreamWatch::new();
    let mut reasoning_watch = repetition::RunawayStreamWatch::new();
    let mut detail_watch = repetition::RunawayStreamWatch::new();
    let mut saw_reasoning = false;
    let mut reasoning_chunks: Vec<String> = Vec::new();
    let mut detail_display_chunks: Vec<String> = Vec::new();
    let mut reasoning_details: Vec<Value> = Vec::new();
    while let Some(event) = events.next().await {
        let event = event?;
        if event.event == "error" {
            return Err(io::Error::other("model returned a stream error").into());
        }
        if event.data == "[DONE]" {
            break;
        }
        let frame: StreamFrame = serde_json::from_str(&event.data)
            .map_err(|_| io::Error::other("invalid model stream frame"))?;
        if let Some(tier) = frame.service_tier.filter(|tier| !tier.trim().is_empty()) {
            served_tier = Some(tier);
        }
        if let Some(frame_usage) = frame.usage {
            usage = Some(frame_usage);
        }
        for choice in frame.choices.into_iter().filter(|choice| choice.index == 0) {
            let delta = choice.delta;
            if finish.is_some()
                || delta
                    .role
                    .as_deref()
                    .is_some_and(|role| role != "assistant")
                || delta.function_call.is_some()
            {
                return Err(io::Error::other("model returned an unsupported stream delta").into());
            }
            for update in delta.tool_calls.unwrap_or_default() {
                if !tools_enabled
                    || update
                        .kind
                        .as_deref()
                        .is_some_and(|kind| kind != "function")
                {
                    return Err(io::Error::other("unsupported streamed tool call").into());
                }
                let call = calls.entry(update.index).or_default();
                if let Some(id) = update.id {
                    call.id.push_str(&id);
                }
                if let Some(function) = update.function {
                    if let Some(name) = function.name {
                        call.name.push_str(&name);
                    }
                    if let Some(arguments) = function.arguments {
                        call.arguments.push_str(&arguments);
                    }
                }
            }
            let mut detail_text = String::new();
            if let Some(details) = delta.reasoning_details.as_ref() {
                for detail in details {
                    detail_text.push_str(reasoning_stream::streamed_reasoning_detail_text(detail));
                    reasoning_stream::append_streamed_reasoning_detail(
                        &mut reasoning_details,
                        detail,
                    );
                }
            }
            if !detail_text.is_empty() {
                let previous = detail_display_chunks
                    .last()
                    .map(String::as_str)
                    .unwrap_or_default();
                detail_text =
                    reasoning_stream::separate_glued_reasoning_blocks(previous, &detail_text);
                detail_display_chunks.push(detail_text.clone());
            }
            let plain = delta.reasoning_content.or(delta.reasoning);
            let mut plain_text = String::new();
            if let Some(reasoning) = plain {
                saw_reasoning |= !reasoning.trim().is_empty();
                let previous = reasoning_chunks
                    .last()
                    .map(String::as_str)
                    .unwrap_or_default();
                let repaired =
                    reasoning_stream::separate_glued_reasoning_blocks(previous, &reasoning);
                reasoning_chunks.push(repaired.clone());
                plain_text = repaired;
                if reasoning_watch.feed(&reasoning) {
                    return Ok(Attempt::Runaway);
                }
            }
            if !detail_text.is_empty() {
                saw_reasoning |= !detail_text.trim().is_empty();
                if detail_watch.feed(&detail_text) {
                    return Ok(Attempt::Runaway);
                }
            }
            let display_reasoning = if detail_text.is_empty() {
                plain_text
            } else {
                detail_text
            };
            if !display_reasoning.is_empty() {
                output.push_reasoning(display_reasoning).await?;
            }
            if let Some(content) = delta.content {
                text.push_str(&content);
                let runaway = watch.feed(&content);
                output.push(content).await?;
                if runaway {
                    return Ok(Attempt::Runaway);
                }
            }
            finish = choice.finish_reason;
        }
    }
    let plain_captured = reasoning_chunks.concat();
    let detail_captured = detail_display_chunks.concat();
    let plain_full = if plain_captured.trim().is_empty() {
        detail_captured
    } else {
        plain_captured
    };
    let reasoning = reasoning_stream::chat_carrier(
        (!plain_full.trim().is_empty()).then_some(plain_full.as_str()),
        &reasoning_details,
    );
    let reply = match finish.as_deref() {
        Some(reason) if is_length(reason) && (calls.is_empty() || tools_enabled) => {
            report_normalized_usage_with_tier(
                output,
                usage.as_ref(),
                UsageMode::Chat,
                served_tier.as_deref(),
            )
            .await?;
            return Ok(Attempt::Truncated {
                text,
                has_call: !calls.is_empty(),
            });
        }
        Some(reason) if is_content_filter(reason) && calls.is_empty() => {
            report_normalized_usage_with_tier(
                output,
                usage.as_ref(),
                UsageMode::Chat,
                served_tier.as_deref(),
            )
            .await?;
            return Ok(Attempt::Refused(text));
        }
        Some(reason) if reason.eq_ignore_ascii_case("stop") && calls.is_empty() => {
            if truncation::strip_think_blocks(&text).trim().is_empty() {
                report_normalized_usage_with_tier(
                    output,
                    usage.as_ref(),
                    UsageMode::Chat,
                    served_tier.as_deref(),
                )
                .await?;
                return Ok(Attempt::Blank {
                    thinking: saw_reasoning || !reasoning.is_empty(),
                    inline: !text.trim().is_empty(),
                });
            }
            ModelReply::Text {
                reasoning,
                chunks: Vec::new(),
            }
        }
        Some(reason) if reason.eq_ignore_ascii_case("tool_calls") && !calls.is_empty() => {
            let calls = calls
                .into_values()
                .map(|call| parse_call(call.id, call.name, &call.arguments))
                .collect::<Result<_, _>>()?;
            ModelReply::ToolCalls {
                reasoning,
                calls,
                content: None,
            }
        }
        _ => {
            return Err(
                io::Error::other("model stream ended without a completed supported reply").into(),
            );
        }
    };
    report_normalized_usage_with_tier(
        output,
        usage.as_ref(),
        UsageMode::Chat,
        served_tier.as_deref(),
    )
    .await?;
    Ok(Attempt::Reply(reply))
}

#[derive(Deserialize)]
struct WireCall {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    function: WireFunction,
}

#[derive(Deserialize)]
struct WireFunction {
    name: String,
    arguments: String,
}

impl WireCall {
    fn into_call(self) -> Result<ToolCall, io::Error> {
        if self.kind != "function" {
            return Err(io::Error::other("unsupported tool call type"));
        }
        parse_call(self.id, self.function.name, &self.function.arguments)
    }
}

#[derive(Deserialize)]
struct CallDelta {
    index: usize,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<FunctionDelta>,
}

#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

pub(super) fn parse_call(id: String, name: String, raw: &str) -> Result<ToolCall, io::Error> {
    let arguments: serde_json::Value = serde_json::from_str(raw)
        .map_err(|_| io::Error::other("model returned invalid tool arguments"))?;
    if id.is_empty() || name.is_empty() || !arguments.is_object() {
        return Err(io::Error::other("model returned an incomplete tool call"));
    }
    Ok(ToolCall {
        id,
        name,
        arguments,
    })
}
