use std::{
    collections::{BTreeMap, HashSet},
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Result, ensure};
use futures_util::StreamExt;
use hermes_config::model::ReasoningConfig;
use hermes_contracts::{Message, ModelReply, ToolCall};
use hermes_runtime::compaction::native::{
    self, NativeSettings, RETAINED_SUMMARY_TOKEN_BUDGET, RETAINED_USER_MESSAGE_TOKEN_BUDGET,
};
use hermes_runtime::compaction::{FailureKind, ModelFailure};
use hermes_runtime::{AdapterError, SummaryRoute, TextOutput};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};

mod reasoning;
mod route;

use super::truncation::{
    EmptyLadder, INCOMPLETE_NUDGE, content_policy_reply, runaway_stop_copy, terminal_notice,
};
use super::{
    UsageMode, apply_extra_body, azure, model_endpoint, read_response,
    report_normalized_usage_with_tier, response_events,
};
use crate::key_cmd::CommandTokenSource;
use crate::tls::TlsConfig;

pub struct Responses {
    client: Client,
    endpoint: Url,
    pub(super) model: String,
    key: Option<String>,
    pub(super) tools: Vec<Value>,
    stream: bool,
    pub(super) system_prompt: Option<String>,
    base_url: String,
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
    pub(super) provider: Option<String>,
    pub(super) cache_scope: Option<String>,
    pub(super) profile_reasoning_payload: Option<Value>,
    pub(super) all_turns_rejected: Mutex<HashSet<String>>,
    pub(super) replay_rejected: Mutex<HashSet<String>>,
    pub(super) router_efforts: Option<std::collections::BTreeMap<String, Vec<String>>>,
    pub(super) request_trace: Option<crate::request_trace::RequestTrace>,
    pub(super) native: hermes_config::model::NativeConfig,
    pub(super) native_compaction_enabled: bool,
    pub(super) native_compaction_threshold: Option<u64>,
    pub(super) native_compaction_local_trigger: Option<u64>,
    pub(super) native_compaction_checkpoint_required: bool,
    pub(super) native_compaction_rejected: AtomicBool,
    pub(super) output_tokens_cap: Option<u32>,
    pub(super) summary_stream: bool,
}

impl Responses {
    pub(super) fn billing_route(&self) -> hermes_runtime::pricing::BillingRoute {
        hermes_runtime::pricing::BillingRoute {
            provider: self.provider.clone().unwrap_or_default(),
            model: self.model.clone(),
            base_url: self.endpoint.as_str().to_owned(),
        }
    }

    /// Apply the profile's `agent.reasoning_effort`.
    pub fn with_reasoning(mut self, reasoning: Option<ReasoningConfig>) -> Self {
        self.reasoning = reasoning;
        self
    }

    /// Consume summary Responses as SSE events (`response.output_text.delta` /
    /// `response.output_item.done` + `response.completed`) instead of one JSON body. Codex
    /// auxiliary routes opt in automatically; generic loopback/relay endpoints stay buffered
    /// unless a host explicitly opts in.
    #[must_use]
    pub fn with_streamed_summary(mut self, streamed: bool) -> Self {
        self.summary_stream = streamed;
        self
    }

    /// Configure server-side Responses compaction (`compression.codex_responses_native*`).
    pub fn with_native_compaction(
        mut self,
        enabled: bool,
        compact_threshold: Option<u64>,
        local_trigger_tokens: Option<u64>,
        checkpoint_required: bool,
    ) -> Self {
        self.native_compaction_enabled = enabled;
        self.native_compaction_threshold = compact_threshold;
        self.native_compaction_local_trigger = local_trigger_tokens;
        self.native_compaction_checkpoint_required = checkpoint_required;
        self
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
            .push("responses");
        let key = hermes_config::credentials::get("HERMES_RESPONSES_API_KEY")
            .filter(|key| !key.is_empty())
            .or_else(|| {
                if official_openai_api_host(base_url) {
                    hermes_config::credentials::get("OPENAI_API_KEY").filter(|key| !key.is_empty())
                } else {
                    None
                }
            });
        let tools = tools.into_iter().filter_map(|tool| {
            let function = &tool["function"];
            let name = function["name"].as_str()?;
            Some(json!({
                "type": "function",
                "name": name,
                "description": function["description"].as_str().unwrap_or(""),
                "strict": function["strict"].as_bool().unwrap_or(false),
                "parameters": function.get("parameters").cloned().unwrap_or_else(|| json!({"type":"object","properties":{}})),
            }))
        }).collect();
        Ok(Self {
            client,
            endpoint,
            model,
            key,
            tools,
            stream,
            system_prompt,
            base_url: base_url.to_owned(),
            reasoning: None,
            service_tier: None,
            summary_model: None,
            headers: Vec::new(),
            tls: TlsConfig::default(),
            extra_body: serde_json::Map::new(),
            key_source: None,
            api_note: None,
            auxiliary: None,
            pool: None,
            provider: None,
            cache_scope: None,
            profile_reasoning_payload: None,
            all_turns_rejected: Mutex::new(HashSet::new()),
            replay_rejected: Mutex::new(HashSet::new()),
            router_efforts: None,
            request_trace: None,
            native: hermes_config::model::NativeConfig::default(),
            native_compaction_enabled: false,
            native_compaction_threshold: None,
            native_compaction_local_trigger: None,
            native_compaction_checkpoint_required: false,
            native_compaction_rejected: AtomicBool::new(false),
            output_tokens_cap: None,
            summary_stream: false,
        })
    }

    /// Rank the Responses endpoint route with the provider identity (`classify_responses_route`).
    #[must_use]
    pub fn with_provider(mut self, provider: Option<String>) -> Self {
        self.provider = provider.map(|name| name.trim().to_ascii_lowercase());
        self
    }

    /// Logical cache scope for `prompt_cache_key` / `x-client-request-id` (session or lineage id).
    #[must_use]
    pub fn with_cache_scope(mut self, scope: Option<String>) -> Self {
        self.cache_scope = scope.filter(|scope| !scope.trim().is_empty());
        self
    }

    /// The claiming profile's verbatim `reasoning` payload for `responses_profile_reasoning` routes.
    #[must_use]
    pub fn with_profile_reasoning(mut self, payload: Option<Value>) -> Self {
        self.profile_reasoning_payload = payload;
        self
    }

    /// Inject a catalog-declared Router effort map for this Responses client.
    #[must_use]
    pub fn with_router_efforts(
        mut self,
        efforts: std::collections::BTreeMap<String, Vec<String>>,
    ) -> Self {
        self.router_efforts = Some(efforts);
        self
    }

    /// Attach an in-memory collector for final request bodies.
    #[must_use]
    pub fn with_request_trace(mut self, trace: crate::request_trace::RequestTrace) -> Self {
        self.request_trace = Some(trace);
        self
    }

    pub(super) fn route(&self) -> (bool, bool, route::ResponsesQuirks, String) {
        let base_url = &self.base_url;
        let provider = self.provider.as_deref().unwrap_or("");
        let is_xai = matches!(provider, "xai" | "xai-oauth") || route::is_xai_responses(base_url);
        let is_codex = provider == "openai-codex" || route::is_codex_backend(base_url);
        let quirks = route::endpoint_quirks(base_url);
        let issuer = route::classify_issuer(base_url, is_xai, is_codex, quirks);
        (is_xai, is_codex, quirks, issuer)
    }

    pub(super) fn wire_model(&self) -> String {
        route::wire_model(&self.model)
    }

    /// Send requests with an explicit API key instead of the ambient one.
    #[must_use]
    pub fn with_api_key(mut self, key: String) -> Self {
        self.key = Some(key);
        self.key_source = None;
        self
    }

    pub(super) fn set_api_key(&mut self, key: &str) {
        self.key = Some(key.to_owned());
        self.key_source = None;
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
                "responses",
                crate::api_mode::ApiMode::CodexResponses,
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

    /// The summary request body (`_CodexCompletionsAdapter._build_responses_kwargs`).
    /// Includes the task reasoning controls, content-addressed `prompt_cache_key` (scoped by
    /// the session cache scope) and default prompt-cache retention when applicable.
    pub fn summary_body(&self, wire: &[Value]) -> io::Result<Value> {
        let (system, history) = super::summary_history(wire)?;
        let mut input = responses_input(&history, true, false, true, true, None, None)?;
        if input.is_empty() {
            input.push(json!({"type":"message","role":"user","content":""}));
        }
        let (is_xai, _, quirks, _) = self.route();
        let instructions = system.unwrap_or_else(|| "You are a helpful assistant.".to_owned());
        let mut body = json!({
            "model": self.model,
            "instructions": instructions,
            "input": input,
            "store": false,
        });
        apply_extra_body(&mut body, &self.extra_body);
        let extra_reasoning = self.extra_body.get("reasoning");
        let (reasoning_field, include) = reasoning::summary_fields_for_provider(
            &self.model,
            &self.base_url,
            self.reasoning.as_ref(),
            extra_reasoning,
            is_xai,
            self.provider.as_deref(),
            self.router_efforts.as_ref(),
        );
        match reasoning_field {
            Some(field) => body["reasoning"] = field,
            None if extra_reasoning.is_some() || self.reasoning.is_some() => {
                if let Some(object) = body.as_object_mut() {
                    object.remove("reasoning");
                }
            }
            None => {}
        }
        if !include.is_empty() {
            body["include"] = json!(include);
        }
        if let Some(scope) = self.cache_scope.as_deref()
            && !is_xai
            && quirks.prompt_cache_key
            && !body
                .as_object()
                .is_some_and(|object| object.contains_key("prompt_cache_key"))
        {
            let scope = cache_scope_from_session_id(scope);
            if let Some(cache_key) =
                content_cache_key(body["instructions"].as_str().unwrap_or(""), &[], &scope)
            {
                body["prompt_cache_key"] = json!(cache_key);
            }
        }
        if !body
            .as_object()
            .is_some_and(|object| object.contains_key("prompt_cache_retention"))
            && let Some(retention) = default_prompt_cache_retention(&self.model, &self.base_url)
        {
            body["prompt_cache_retention"] = json!(retention);
        }
        Ok(body)
    }

    /// One tool-less summary call: upstream's `_CodexCompletionsAdapter` body (`instructions`
    /// from the system message, shared chat-to-Responses input, `store: false`; reasoning
    /// controls and `prompt_cache_key` when configured, no tools or output cap added by
    /// default). Codex/opt-in routes stream SSE and aggregate the final text + usage.
    pub async fn summarize(
        &self,
        route: SummaryRoute,
        wire: &[Value],
    ) -> Result<(String, Option<hermes_contracts::TokenUsage>), AdapterError> {
        let mut body = self.summary_body(wire)?;
        let summary_model = self.request_model(self.summary_model_name(route));
        body["model"] = json!(summary_model);
        if let Some(cap) = self.output_tokens_cap {
            body["max_output_tokens"] = json!(cap);
        }
        let (_, is_codex, _, _) = self.route();
        let streamed = self.summary_stream || is_codex;
        if streamed {
            body["stream"] = json!(true);
        }
        super::record_request_trace(
            &self.request_trace,
            "codex_responses",
            self.provider.clone(),
            &self.model,
            &self.base_url,
            &body,
        );
        let endpoint = self.request_endpoint()?;
        let mut request = self.client.post(endpoint).json(&body);
        request = self.authorize_request(request, self.request_key()?)?;
        let response = request.send().await.map_err(super::transport_failure)?;
        if !response.status().is_success() {
            return Err(super::response_failure(response).await);
        }
        if streamed {
            return read_summary_stream(response).await;
        }
        let bytes = read_response(response).await?;
        let response: ApiResponse = serde_json::from_slice(&bytes).map_err(|_| {
            super::summary_failure(
                FailureKind::InvalidJson,
                "invalid Responses API response",
                None,
            )
        })?;
        let usage = super::normalize_usage_with_tier(
            response.usage.as_ref(),
            super::UsageMode::Responses,
            response.service_tier.as_deref(),
        );
        if !response
            .status
            .as_deref()
            .is_some_and(|status| status.eq_ignore_ascii_case("completed"))
        {
            return Err(summary_terminal_failure(
                response.status.as_deref(),
                response.incomplete_details.as_ref(),
                response.error.as_ref(),
                usage,
            ));
        }
        let parts: Vec<String> = response
            .output
            .into_iter()
            .filter(|item| {
                item.kind == "message" && item.role.as_deref().is_none_or(|r| r == "assistant")
            })
            .flat_map(|item| item.content.unwrap_or_default())
            .filter_map(|part| match part.kind.as_str() {
                "output_text" => part.text,
                _ => None,
            })
            .collect();
        let text = parts.join("");
        let text = if text.trim().is_empty() {
            response.output_text.unwrap_or_default()
        } else {
            text
        };
        if text.trim().is_empty() {
            return Err(super::summary_failure(
                FailureKind::Empty,
                "summary response was empty",
                usage,
            ));
        }
        Ok((text, usage))
    }

    /// Mirrors upstream's recovery for turns that carry only reasoning: the
    /// reasoning is not stored, and the request is retried with a nudge
    /// appended to its tail user or tool message (a post-tool empty reply
    /// gets one extra tool nudge first, then up to two completion nudges).
    pub async fn complete(
        &self,
        history: &[Message],
        output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        let after_tool = matches!(history.last(), Some(Message::Tool { .. }));
        let mut ladder = EmptyLadder::default();
        let mut hint = None;
        let mut partials: Vec<String> = Vec::new();
        let mut continuations = 0;
        let mut history = history.to_vec();
        let mut replay_enabled = true;
        let mut stripped_all = false;
        let mut retries = 0usize;
        loop {
            let extra = continuation_items(&partials);
            let attempt_result = self
                .attempt(&history, output, hint, &extra, replay_enabled)
                .await;
            let result = match attempt_result {
                Ok(result) => result,
                Err(error) => {
                    if retries >= 5 {
                        return Err(error);
                    }
                    if self.native_compaction_retryable(&error) {
                        retries += 1;
                        self.native_compaction_rejected
                            .store(true, Ordering::Relaxed);
                        continue;
                    }
                    if self.all_turns_retryable(&error) {
                        retries += 1;
                        let wire = self.wire_model();
                        self.all_turns_rejected
                            .lock()
                            .expect("all-turns set")
                            .insert(wire);
                        continue;
                    }
                    if self.encrypted_retryable(&error, &history) {
                        let (_, _, _, issuer) = self.route();
                        let model = route::wire_model_identity(&self.model);
                        if replay_enabled
                            && route::strip_unverified_reasoning_items(
                                &mut history,
                                Some(&issuer),
                                model.as_deref(),
                            ) > 0
                        {
                            retries += 1;
                            continue;
                        }
                        if !stripped_all && route::strip_all_reasoning(&mut history) > 0 {
                            stripped_all = true;
                            retries += 1;
                            continue;
                        }
                        if replay_enabled {
                            replay_enabled = false;
                            self.replay_rejected.lock().expect("replay set").insert(
                                route::wire_model_identity(&self.model).unwrap_or_default(),
                            );
                            retries += 1;
                            continue;
                        }
                    }
                    return Err(error);
                }
            };
            match result {
                Attempt::Reply(reply, thinking_only) => match thinking_only
                    .then(|| ladder.next(after_tool, true, false))
                    .flatten()
                {
                    Some(next) => hint = Some(next),
                    None => {
                        let reply = self.stitch(reply, &partials);
                        return match runaway_stop_copy(&reply) {
                            Some(copy) => Ok(terminal_notice(self.stream, copy, output).await?),
                            None => Ok(reply),
                        };
                    }
                },
                Attempt::Truncated(text) => {
                    continuations += 1;
                    if continuations > MAX_CONTINUATIONS {
                        return Err(io::Error::other(format!(
                            "Responses API response was truncated (incomplete: max_output_tokens) and remained incomplete after {MAX_CONTINUATIONS} continuation attempts"
                        ))
                        .into());
                    }
                    partials.push(text);
                }
                Attempt::Refused(summary) => {
                    let copy = content_policy_reply(&summary);
                    if self.stream {
                        output.push(copy).await?;
                        return Ok(ModelReply::Text {
                            reasoning: Vec::new(),
                            chunks: Vec::new(),
                        });
                    }
                    return Ok(ModelReply::Text {
                        reasoning: Vec::new(),
                        chunks: vec![copy],
                    });
                }
            }
        }
    }

    fn sends_all_turns(&self, is_codex: bool, wire_model: &str) -> bool {
        if is_codex || !route::is_openai_api_origin(&self.base_url) {
            return false;
        }
        if route::openai_reasoning_family(wire_model).is_none() {
            return false;
        }
        if self
            .all_turns_rejected
            .lock()
            .expect("all-turns set")
            .contains(wire_model)
        {
            return false;
        }
        reasoning::enabled_with_provider(
            &self.model,
            &self.base_url,
            self.reasoning.as_ref(),
            false,
            self.provider.as_deref(),
            self.router_efforts.as_ref(),
        )
    }

    fn native_context_management(
        &self,
        is_xai: bool,
        is_codex: bool,
        quirks: route::ResponsesQuirks,
    ) -> Option<Vec<Value>> {
        if self.native_compaction_rejected.load(Ordering::Relaxed) {
            return None;
        }
        native::native_compaction_context_management(&NativeSettings {
            enabled: self.native_compaction_enabled,
            compression_enabled: true,
            checkpoint_required: self.native_compaction_checkpoint_required,
            configured_threshold: self.native_compaction_threshold,
            local_trigger_tokens: self.native_compaction_local_trigger,
            model: self.model.clone(),
            provider: self.provider.clone(),
            base_url: Some(self.base_url.clone()),
            is_codex_backend: is_codex,
            is_xai_responses: is_xai,
            endpoint_native_compaction: quirks.native_compaction,
            trusted_openai_native_proxy: false,
        })
    }

    fn native_compaction_retryable(&self, error: &AdapterError) -> bool {
        let Some(failure) = error.downcast_ref::<ModelFailure>() else {
            return false;
        };
        !self.native_compaction_rejected.load(Ordering::Relaxed)
            && failure.kind == FailureKind::Http
            && native::is_native_compaction_rejection(&failure.message, failure.status)
    }

    fn all_turns_retryable(&self, error: &AdapterError) -> bool {
        let Some(failure) = error.downcast_ref::<ModelFailure>() else {
            return false;
        };
        if failure.status != Some(400) {
            return false;
        }
        let text = failure.message.to_ascii_lowercase();
        (text.contains("reasoning.context") || text.contains("all_turns"))
            && self.sends_all_turns(self.route().1, &self.wire_model())
            && !self
                .all_turns_rejected
                .lock()
                .expect("all-turns set")
                .contains(&self.wire_model())
    }

    fn encrypted_retryable(&self, error: &AdapterError, history: &[Message]) -> bool {
        let Some(failure) = error.downcast_ref::<ModelFailure>() else {
            return false;
        };
        let has_reasoning = history.iter().any(|message| {
            route::reasoning_items(message).iter().any(|item| {
                item.get("encrypted_content")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
            })
        });
        let text = failure.message.to_ascii_lowercase();
        let invalid = failure.status == Some(400)
            && (text.contains("invalid_encrypted_content")
                || (text.contains("encrypted content for item")
                    && text.contains("could not be verified"))
                || text.contains("could not decrypt the provided encrypted_content")
                || text.contains("encrypted content could not be decrypted or parsed")
                || (text.contains("encrypted_content")
                    && text.contains("was not issued to this caller"))
                || text.contains("conflicting authenticated continuation identities"));
        let token_expired = failure.status == Some(401) && text.contains("token_expired");
        (invalid || token_expired) && has_reasoning
    }

    /// Prefix the buffered reply with the partials kept across continuations (streamed
    /// partials already went to the output).
    fn stitch(&self, reply: ModelReply, partials: &[String]) -> ModelReply {
        if self.stream || partials.is_empty() {
            return reply;
        }
        let head = partials.concat();
        match reply {
            ModelReply::Text { chunks, reasoning } => ModelReply::Text {
                chunks: vec![head + &chunks.concat()],
                reasoning,
            },
            ModelReply::ToolCalls {
                calls,
                content,
                reasoning,
            } => ModelReply::ToolCalls {
                calls,
                content: Some(head + &content.unwrap_or_default()),
                reasoning,
            },
            other @ ModelReply::Truncated { .. } => other,
        }
    }

    async fn attempt(
        &self,
        history: &[Message],
        output: &mut TextOutput<'_>,
        hint: Option<&str>,
        extra: &[Value],
        replay_enabled: bool,
    ) -> Result<Attempt, AdapterError> {
        let tools_enabled = !self.tools.is_empty();
        let (is_xai, is_codex, quirks, issuer) = self.route();
        let wire_model = self.wire_model();
        let issuer_model = route::wire_model_identity(&self.model);
        let all_turns = self.sends_all_turns(is_codex, &wire_model);
        let native_payload = self.native_context_management(is_xai, is_codex, quirks);
        let native_eligible = native_payload.is_some();
        let mut input = responses_input_with_native(
            history,
            tools_enabled,
            is_codex,
            quirks.replay_item_ids,
            replay_enabled,
            Some(&issuer),
            issuer_model.as_deref(),
            native_eligible,
        )?;
        if let Some(hint) = hint {
            append_hint(&mut input, hint);
        }
        input.extend_from_slice(extra);
        let (reasoning_field, mut include) = reasoning::fields_for_provider(
            &self.model,
            &self.base_url,
            self.reasoning.as_ref(),
            is_xai,
            self.provider.as_deref(),
            self.router_efforts.as_ref(),
            quirks.profile_reasoning,
            self.profile_reasoning_payload.as_ref(),
            all_turns,
        );
        if !replay_enabled {
            include.clear();
        }
        let wire_model = if azure::is_azure_foundry(self.provider.as_deref(), &self.base_url) {
            self.request_model(&wire_model)
        } else {
            wire_model
        };
        let mut body = json!({"model": wire_model, "input": input, "store": false});
        if let Some(field) = reasoning_field {
            body["reasoning"] = field;
        }
        body["include"] = json!(include);
        if let Some(prompt) = &self.system_prompt {
            body["instructions"] = json!(prompt);
        }
        if self.stream {
            body["stream"] = json!(true);
        }
        if tools_enabled {
            body["tools"] = json!(self.tools);
        }
        if let Some(payload) = native_payload {
            body["context_management"] = json!(payload);
        }
        if let Some(cap) = self.output_tokens_cap {
            body["max_output_tokens"] = json!(cap);
        }
        if let Some(scope) = self.cache_scope.as_deref() {
            let scope = cache_scope_from_session_id(scope);
            let cache_key = content_cache_key(
                self.system_prompt.as_deref().unwrap_or(""),
                &self.tools,
                &scope,
            )
            .unwrap_or_else(|| scope.clone());
            if !cache_key.is_empty() && (is_xai || quirks.prompt_cache_key) {
                body["prompt_cache_key"] = json!(cache_key);
            }
        }
        if let Some(retention) = default_prompt_cache_retention(&self.model, &self.base_url) {
            body["prompt_cache_retention"] = json!(retention);
        }
        apply_extra_body(&mut body, &self.extra_body);
        if let Some(tier) = self.service_tier.as_deref() {
            body["service_tier"] = json!(tier);
        }
        super::record_request_trace(
            &self.request_trace,
            "codex_responses",
            self.provider.clone(),
            &self.model,
            &self.base_url,
            &body,
        );
        let endpoint = self.request_endpoint()?;
        let mut request = self.client.post(endpoint).json(&body);
        request = self.authorize_request(request, self.request_key()?)?;
        let response = request.send().await.map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            let status = response.status();
            let bytes = response.bytes().await.unwrap_or_default();
            let detail = String::from_utf8_lossy(&bytes);
            let detail: String = detail.chars().take(2000).collect();
            return Err(ModelFailure::http(
                status.as_u16(),
                format!("model HTTP status {status}: {detail}"),
            )
            .into());
        }
        if self.stream {
            return self
                .read_stream(
                    response,
                    output,
                    tools_enabled,
                    &issuer,
                    issuer_model.as_deref(),
                )
                .await;
        }
        let bytes = read_response(response).await?;
        let response: ApiResponse = serde_json::from_slice(&bytes)
            .map_err(|_| io::Error::other("invalid Responses API response"))?;
        if !response
            .status
            .as_deref()
            .is_some_and(|status| status.eq_ignore_ascii_case("completed"))
        {
            let text = message_text(&response.output);
            let has_call = response
                .output
                .iter()
                .any(|item| item.kind == "function_call");
            return incomplete_outcome(
                response.status.as_deref(),
                response.incomplete_details.as_ref(),
                response.error.as_ref(),
                text,
                has_call,
            )
            .map_err(Into::into);
        }
        let usage = response.usage.clone();
        let served_tier = response.service_tier.clone();
        let mut text_parts = Vec::new();
        let mut calls = Vec::new();
        let mut reasoning = Vec::new();
        let mut saw_reasoning = false;
        for (index, item) in response.output.into_iter().enumerate() {
            match item.kind.as_str() {
                "reasoning" | "compaction" => {
                    if item.kind == "reasoning" {
                        saw_reasoning = true;
                    }
                    reasoning.extend(capture_encrypted_item(
                        &item,
                        index,
                        calls.len(),
                        &issuer,
                        issuer_model.as_deref(),
                    ));
                }
                "message" if item.role.as_deref().is_none_or(|r| r == "assistant") => {
                    let parts: Vec<String> = item
                        .content
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|p| match p.kind.as_str() {
                            "output_text" | "refusal" => p.text.or(p.refusal),
                            _ => None,
                        })
                        .collect();
                    let text = parts.join("");
                    let commentary = is_commentary_phase(item.phase.as_deref());
                    if commentary {
                        if !text.trim().is_empty() {
                            saw_reasoning = true;
                        }
                    } else if !text.trim().is_empty() {
                        text_parts.push(text.trim().to_owned());
                    }
                    reasoning.push(capture_message_item(&item, &parts, index, calls.len()));
                }
                "function_call" => {
                    if item
                        .status
                        .as_deref()
                        .is_some_and(|status| !status.eq_ignore_ascii_case("completed"))
                    {
                        return Err(io::Error::other(
                            "Responses API returned an incomplete function call",
                        )
                        .into());
                    }
                    let id = item
                        .call_id
                        .filter(|s| !s.trim().is_empty())
                        .or(item.id)
                        .unwrap_or_default();
                    let name = item.name.unwrap_or_default();
                    let arguments = item.arguments.ok_or_else(|| {
                        io::Error::other("Responses API function call has no arguments")
                    })?;
                    calls.push(parse_tool_call(id, name, &arguments)?);
                }
                _ => {}
            }
        }
        if !calls.is_empty() && tools_enabled {
            let reply = ModelReply::ToolCalls {
                calls,
                content: nonempty_text(text_parts),
                reasoning,
            };
            let readable = hermes_contracts::reasoning::reasoning_text(match &reply {
                ModelReply::ToolCalls { reasoning, .. } => reasoning,
                _ => &[],
            });
            if !readable.is_empty() {
                output.push_reasoning(readable).await?;
            }
            report_normalized_usage_with_tier(
                output,
                usage.as_ref(),
                UsageMode::Responses,
                served_tier.as_deref(),
            )
            .await?;
            return Ok(Attempt::Reply(reply, false));
        }
        if !calls.is_empty() {
            return Err(io::Error::other(
                "Responses API did not return a completed supported reply",
            )
            .into());
        }
        // Upstream keeps a completed reasoning-only turn as empty content on
        // endpoints that trust `status: completed`.
        let content = nonempty_text(text_parts)
            .or_else(|| response.output_text.filter(|s| !s.trim().is_empty()));
        if content.is_none() && !saw_reasoning {
            return Err(io::Error::other("Responses API returned no text").into());
        }
        let thinking_only = content.is_none();
        let reply = ModelReply::Text {
            chunks: content.into_iter().collect(),
            reasoning,
        };
        let readable = hermes_contracts::reasoning::reasoning_text(match &reply {
            ModelReply::Text { reasoning, .. } => reasoning,
            _ => &[],
        });
        if !readable.is_empty() {
            output.push_reasoning(readable).await?;
        }
        report_normalized_usage_with_tier(
            output,
            usage.as_ref(),
            UsageMode::Responses,
            served_tier.as_deref(),
        )
        .await?;
        Ok(Attempt::Reply(reply, thinking_only))
    }

    async fn read_stream(
        &self,
        response: reqwest::Response,
        output: &mut TextOutput<'_>,
        tools_enabled: bool,
        issuer: &str,
        issuer_model: Option<&str>,
    ) -> Result<Attempt, AdapterError> {
        let mut events = Box::pin(response_events(response));
        let mut terminal = false;
        let mut text = String::new();
        let mut completed_items = BTreeMap::<usize, OutputItem>::new();
        let mut pending_calls = BTreeMap::<usize, PendingCall>::new();
        let mut next_index = 0;
        let mut usage = None;
        let mut served_tier: Option<String> = None;
        let mut active_summary_index: Option<u64> = None;
        let mut saw_reasoning_delta = false;
        let mut commentary_ids: HashSet<String> = HashSet::new();
        let mut commentary_indices: HashSet<usize> = HashSet::new();
        while let Some(event) = events.next().await {
            let event = event?;
            if event.event.eq_ignore_ascii_case("error") {
                return Err(io::Error::other("Responses API stream emitted an error event").into());
            }
            let frame: Value = serde_json::from_str(&event.data)
                .map_err(|_| io::Error::other("invalid Responses API stream event"))?;
            let kind = frame
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or(&event.event);
            match kind {
                "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                    if let Some(delta) = frame
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|delta| !delta.is_empty())
                    {
                        let mut delta = delta.to_owned();
                        if let Some(index) = frame.get("summary_index").and_then(Value::as_u64) {
                            if active_summary_index.is_some_and(|active| active != index) {
                                delta = format!("\n\n{delta}");
                            }
                            active_summary_index = Some(index);
                        }
                        saw_reasoning_delta = true;
                        output.push_reasoning(delta).await?;
                    }
                }
                "response.output_text.delta" | "response.refusal.delta" => {
                    if let Some(delta) = frame
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let commentary = frame
                            .get("item_id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| commentary_ids.contains(id))
                            || frame
                                .get("output_index")
                                .and_then(Value::as_u64)
                                .is_some_and(|index| {
                                    commentary_indices.contains(&(index as usize))
                                });
                        if commentary {
                            saw_reasoning_delta = true;
                            output.push_reasoning(delta.to_owned()).await?;
                        } else {
                            text.push_str(delta);
                            output.push(delta.to_owned()).await?;
                        }
                    }
                }
                "response.output_item.added" => {
                    let index = frame
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or_else(|| {
                            let value = next_index;
                            next_index += 1;
                            value
                        });
                    if let Some(item_value) = frame.get("item") {
                        let id = item_value.get("id").and_then(Value::as_str);
                        if item_value.get("type").and_then(Value::as_str) == Some("message")
                            && is_commentary_phase(item_value.get("phase").and_then(Value::as_str))
                        {
                            if let Some(id) = id {
                                commentary_ids.insert(id.to_owned());
                            }
                            commentary_indices.insert(index);
                        }
                        if let Ok(item) = serde_json::from_value::<OutputItem>(item_value.clone())
                            && item.kind == "function_call"
                        {
                            pending_calls.insert(index, PendingCall::from_item(item));
                        }
                    }
                }
                "response.function_call_arguments.delta" => {
                    let index = frame
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .or_else(|| {
                            let item_id = frame.get("item_id").and_then(Value::as_str)?;
                            pending_calls.iter().find_map(|(idx, call)| {
                                (call.id.as_deref() == Some(item_id)).then_some(*idx)
                            })
                        });
                    if let (Some(index), Some(delta)) =
                        (index, frame.get("delta").and_then(Value::as_str))
                        && let Some(call) = pending_calls.get_mut(&index)
                    {
                        call.arguments.push_str(delta);
                    }
                }
                "response.function_call_arguments.done" => {
                    let index = frame
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .or_else(|| {
                            let item_id = frame.get("item_id").and_then(Value::as_str)?;
                            pending_calls.iter().find_map(|(idx, call)| {
                                (call.id.as_deref() == Some(item_id)).then_some(*idx)
                            })
                        });
                    if let Some(call) = index.and_then(|idx| pending_calls.get_mut(&idx))
                        && let Some(args) = frame.get("arguments").and_then(Value::as_str)
                    {
                        call.arguments = args.to_owned();
                    }
                }
                "response.output_item.done" => {
                    let index = frame
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or_else(|| {
                            let value = next_index;
                            next_index += 1;
                            value
                        });
                    if let Some(item_value) = frame.get("item") {
                        let mut item: OutputItem = serde_json::from_value(item_value.clone())
                            .map_err(|_| {
                                io::Error::other("invalid Responses API completed output item")
                            })?;
                        if item.kind == "function_call"
                            && let Some(pending) = pending_calls.remove(&index)
                            && item.arguments.is_none()
                        {
                            item.arguments = Some(pending.arguments);
                        }
                        if item.kind == "message" && is_commentary_phase(item.phase.as_deref()) {
                            if let Some(id) = item.id.as_deref() {
                                commentary_ids.insert(id.to_owned());
                            }
                            commentary_indices.insert(index);
                        }
                        completed_items.insert(index, item);
                    }
                }
                "response.completed" => {
                    let status = frame.pointer("/response/status").and_then(Value::as_str);
                    if !status.is_some_and(|s| s.eq_ignore_ascii_case("completed")) {
                        let outcome = stream_incomplete(
                            status,
                            &frame,
                            &text,
                            &completed_items,
                            !pending_calls.is_empty(),
                        )?;
                        if let Attempt::Truncated(partial) = &outcome
                            && text.is_empty()
                        {
                            output.push(partial.clone()).await?;
                        }
                        return Ok(outcome);
                    }
                    terminal = true;
                    usage = frame.pointer("/response/usage").cloned();
                    served_tier = frame
                        .pointer("/response/service_tier")
                        .and_then(Value::as_str)
                        .or_else(|| frame.get("service_tier").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|tier| !tier.is_empty())
                        .map(str::to_owned);
                    if let Some(items) = frame
                        .pointer("/response/output")
                        .and_then(Value::as_array)
                        .filter(|items| !items.is_empty())
                    {
                        completed_items.clear();
                        for (index, item) in items.iter().enumerate() {
                            let item: OutputItem =
                                serde_json::from_value(item.clone()).map_err(|_| {
                                    io::Error::other("invalid Responses API terminal output")
                                })?;
                            completed_items.insert(index, item);
                        }
                    }
                    break;
                }
                "response.failed" | "response.incomplete" => {
                    let status = frame
                        .pointer("/response/status")
                        .and_then(Value::as_str)
                        .or(Some(if kind == "response.failed" {
                            "failed"
                        } else {
                            "incomplete"
                        }));
                    let outcome = stream_incomplete(
                        status,
                        &frame,
                        &text,
                        &completed_items,
                        !pending_calls.is_empty(),
                    )?;
                    if let Attempt::Truncated(partial) = &outcome
                        && text.is_empty()
                    {
                        output.push(partial.clone()).await?;
                    }
                    return Ok(outcome);
                }
                "error" => {
                    return Err(
                        io::Error::other("Responses API stream emitted an error event").into(),
                    );
                }
                _ => {}
            }
        }
        if !terminal {
            return Err(
                io::Error::other("Responses API stream ended before response.completed").into(),
            );
        }
        let mut calls = Vec::new();
        let mut reasoning = Vec::new();
        let mut terminal_text = String::new();
        let mut saw_reasoning = false;
        for (index, item) in completed_items {
            match item.kind.as_str() {
                "reasoning" | "compaction" => {
                    if item.kind == "reasoning" {
                        saw_reasoning = true;
                    }
                    reasoning.extend(capture_encrypted_item(
                        &item,
                        index,
                        calls.len(),
                        issuer,
                        issuer_model,
                    ));
                }
                "message" if item.role.as_deref().is_none_or(|r| r == "assistant") => {
                    let parts: Vec<String> = item
                        .content
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|p| {
                            if p.kind == "output_text" || p.kind == "refusal" {
                                p.text.or(p.refusal)
                            } else {
                                None
                            }
                        })
                        .collect();
                    let item_text = parts.concat();
                    if !item_text.is_empty() && !is_commentary_phase(item.phase.as_deref()) {
                        terminal_text.push_str(&item_text);
                    }
                    reasoning.push(capture_message_item(&item, &parts, index, calls.len()));
                }
                "function_call" => {
                    if item
                        .status
                        .as_deref()
                        .is_some_and(|status| !status.eq_ignore_ascii_case("completed"))
                    {
                        return Err(io::Error::other(
                            "Responses API returned an incomplete function call",
                        )
                        .into());
                    }
                    let id = item
                        .call_id
                        .filter(|s| !s.trim().is_empty())
                        .or(item.id)
                        .unwrap_or_default();
                    calls.push(parse_tool_call(
                        id,
                        item.name.unwrap_or_default(),
                        &item.arguments.ok_or_else(|| {
                            io::Error::other("Responses API function call has no arguments")
                        })?,
                    )?);
                }
                _ => {}
            }
        }
        if !saw_reasoning_delta {
            let readable = hermes_contracts::reasoning::reasoning_text(&reasoning);
            if !readable.is_empty() {
                output.push_reasoning(readable).await?;
            }
        }
        if !calls.is_empty() {
            if !tools_enabled {
                return Err(io::Error::other(
                    "Responses API returned a function call without enabled tools",
                )
                .into());
            }
            let reply = ModelReply::ToolCalls {
                calls,
                content: None,
                reasoning,
            };
            report_normalized_usage_with_tier(
                output,
                usage.as_ref(),
                UsageMode::Responses,
                served_tier.as_deref(),
            )
            .await?;
            return Ok(Attempt::Reply(reply, false));
        }
        let terminal_text_empty = terminal_text.trim().is_empty();
        if text.is_empty() && !terminal_text.is_empty() {
            output.push(terminal_text).await?;
        }
        report_normalized_usage_with_tier(
            output,
            usage.as_ref(),
            UsageMode::Responses,
            served_tier.as_deref(),
        )
        .await?;
        let thinking_only = saw_reasoning && text.trim().is_empty() && terminal_text_empty;
        Ok(Attempt::Reply(
            ModelReply::Text {
                chunks: Vec::new(),
                reasoning,
            },
            thinking_only,
        ))
    }
}

/// Continuations allowed after `max_output_tokens` truncation (`_codex_incomplete_retries` cap).
const MAX_CONTINUATIONS: usize = 3;

enum Attempt {
    Reply(ModelReply, bool),
    /// `incomplete` at the output cap with the visible partial text kept.
    Truncated(String),
    /// `incomplete` with `content_filter`, with whatever refusal text came back.
    Refused(String),
}

/// `continue_codex_incomplete`: replay each partial as an assistant message; from the second
/// continuation on a bare retry would be byte-identical, so add the user nudge.
fn continuation_items(partials: &[String]) -> Vec<Value> {
    let mut items: Vec<Value> = partials
        .iter()
        .map(|text| json!({"type":"message","role":"assistant","content":text}))
        .collect();
    if partials.len() >= 2 {
        items.push(json!({"type":"message","role":"user","content":INCOMPLETE_NUDGE}));
    }
    items
}

fn message_text<'a>(items: impl IntoIterator<Item = &'a OutputItem>) -> String {
    items
        .into_iter()
        .filter(|item| {
            item.kind == "message" && item.role.as_deref().is_none_or(|r| r == "assistant")
        })
        .flat_map(|item| item.content.iter().flatten())
        .filter_map(|p| match p.kind.as_str() {
            "output_text" | "refusal" => p.text.clone().or_else(|| p.refusal.clone()),
            _ => None,
        })
        .collect()
}

/// Route a non-completed terminal: truncation with visible text and no function call is
/// continued, a content_filter block becomes a reply, anything else is a typed error.
fn incomplete_outcome(
    status: Option<&str>,
    details: Option<&Value>,
    error: Option<&Value>,
    text: String,
    has_call: bool,
) -> io::Result<Attempt> {
    let incomplete = status.is_some_and(|s| s.trim().eq_ignore_ascii_case("incomplete"));
    let reason = details
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .map(|r| r.trim().to_ascii_lowercase());
    match reason.as_deref() {
        Some("content_filter") if incomplete => Ok(Attempt::Refused(text)),
        Some("max_output_tokens" | "length")
            if incomplete && !has_call && !text.trim().is_empty() =>
        {
            Ok(Attempt::Truncated(text))
        }
        _ => Err(terminal_failure(status, details, error)),
    }
}

fn stream_incomplete(
    status: Option<&str>,
    frame: &Value,
    streamed: &str,
    completed: &BTreeMap<usize, OutputItem>,
    pending_call: bool,
) -> Result<Attempt, AdapterError> {
    let frame_items: Vec<OutputItem> = frame
        .pointer("/response/output")
        .and_then(Value::as_array)
        .map(|output| {
            output
                .iter()
                .filter_map(|item| serde_json::from_value(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    let items = || completed.values().chain(&frame_items);
    let text = if streamed.trim().is_empty() {
        let from_frame = message_text(&frame_items);
        if from_frame.trim().is_empty() {
            message_text(completed.values())
        } else {
            from_frame
        }
    } else {
        streamed.to_owned()
    };
    let has_call = pending_call || items().any(|item| item.kind == "function_call");
    incomplete_outcome(
        status,
        frame.pointer("/response/incomplete_details"),
        frame.pointer("/response/error"),
        text,
        has_call,
    )
    .map_err(Into::into)
}

/// `add_empty_response_retry_hint`: suffix only the outgoing tail.
fn append_hint(input: &mut [Value], hint: &str) {
    let Some(tail) = input.last_mut() else {
        return;
    };
    let key = match tail["type"].as_str() {
        Some("function_call_output") => "output",
        Some("message") if tail["role"] == "user" => "content",
        _ => return,
    };
    let text = tail[key].as_str().unwrap_or_default();
    tail[key] = json!(format!("{text}\n\n{hint}"));
}

struct PendingCall {
    id: Option<String>,
    arguments: String,
}
impl PendingCall {
    fn from_item(item: OutputItem) -> Self {
        Self {
            id: item.id,
            arguments: item.arguments.unwrap_or_default(),
        }
    }
}

fn nonempty_text(parts: Vec<String>) -> Option<String> {
    let text = parts.join("\n").trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn text_content(role: &str, text: &str, typed_text_only: bool) -> Value {
    if typed_text_only {
        let kind = if role == "assistant" {
            "output_text"
        } else {
            "input_text"
        };
        json!([{"type": kind, "text": text}])
    } else {
        Value::String(text.to_owned())
    }
}

fn responses_input(
    history: &[Message],
    tools_enabled: bool,
    typed_text_only: bool,
    drop_replay_item_ids: bool,
    replay_enabled: bool,
    issuer_kind: Option<&str>,
    issuer_model: Option<&str>,
) -> io::Result<Vec<Value>> {
    responses_input_with_native(
        history,
        tools_enabled,
        typed_text_only,
        drop_replay_item_ids,
        replay_enabled,
        issuer_kind,
        issuer_model,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn responses_input_with_native(
    history: &[Message],
    tools_enabled: bool,
    typed_text_only: bool,
    drop_replay_item_ids: bool,
    replay_enabled: bool,
    issuer_kind: Option<&str>,
    issuer_model: Option<&str>,
    native_compaction_eligible: bool,
) -> io::Result<Vec<Value>> {
    let mut input = Vec::new();
    let mut seen = HashSet::new();
    for message in history {
        match message {
            Message::User { content } => input.push(json!({
                "type":"message",
                "role":"user",
                "content": text_content("user", content, typed_text_only),
            })),
            Message::Assistant { content, reasoning } => {
                let reasoning_items = if replay_enabled {
                    replay_reasoning(
                        reasoning,
                        &mut seen,
                        issuer_kind,
                        issuer_model,
                        native_compaction_eligible,
                    )
                } else {
                    Vec::new()
                };
                let linked_to_reasoning = reasoning.iter().any(|item| {
                    item.get("type").and_then(Value::as_str) != Some("message")
                        && item
                            .get("encrypted_content")
                            .and_then(Value::as_str)
                            .is_some_and(|text| !text.trim().is_empty())
                });
                let imported_items = super::reasoning_replay::message_items(reasoning);
                let message_items = replay_message_items(
                    imported_items.unwrap_or(reasoning),
                    drop_replay_item_ids,
                    issuer_kind,
                    linked_to_reasoning,
                );
                let mut replay = reasoning_items;
                replay.extend(message_items);
                replay.sort_by_key(|item| item.index);
                let has_message_item = !replay.is_empty()
                    && replay.iter().any(|item| {
                        item.wire.get("type").and_then(Value::as_str) == Some("message")
                    });
                // Upstream emits no message for empty content without replayed
                // reasoning, and a single space after reasoning.
                let content = if has_message_item {
                    None
                } else if !content.trim().is_empty() {
                    Some(content.as_str())
                } else if replay.is_empty() {
                    None
                } else {
                    Some(" ")
                };
                input.extend(replay.into_iter().map(|item| item.wire));
                if let Some(content) = content {
                    input.push(json!({
                        "type":"message",
                        "role":"assistant",
                        "content": text_content("assistant", content, typed_text_only),
                    }));
                }
            }
            Message::AssistantToolCalls {
                calls,
                content,
                reasoning,
            } if tools_enabled => {
                let reasoning_items = if replay_enabled {
                    replay_reasoning(
                        reasoning,
                        &mut seen,
                        issuer_kind,
                        issuer_model,
                        native_compaction_eligible,
                    )
                } else {
                    Vec::new()
                };
                let linked_to_reasoning = reasoning.iter().any(|item| {
                    item.get("type").and_then(Value::as_str) != Some("message")
                        && item
                            .get("encrypted_content")
                            .and_then(Value::as_str)
                            .is_some_and(|text| !text.trim().is_empty())
                });
                let imported_items = super::reasoning_replay::message_items(reasoning);
                let message_items = replay_message_items(
                    imported_items.unwrap_or(reasoning),
                    drop_replay_item_ids,
                    issuer_kind,
                    linked_to_reasoning,
                );
                let mut replayed = reasoning_items;
                replayed.extend(message_items);
                replayed.sort_by_key(|item| item.index);
                let has_message_item = replayed
                    .iter()
                    .any(|item| item.wire.get("type").and_then(Value::as_str) == Some("message"));
                let mut replayed = replayed.into_iter().peekable();
                while let Some(item) = replayed.next_if(|item| item.calls_before == 0) {
                    input.push(item.wire);
                }
                if !has_message_item
                    && let Some(content) = content.as_ref().filter(|s| !s.trim().is_empty())
                {
                    input.push(json!({
                        "type":"message",
                        "role":"assistant",
                        "content": text_content("assistant", content, typed_text_only),
                    }));
                }
                for (position, call) in calls.iter().enumerate() {
                    input.push(json!({"type":"function_call","call_id":call.id,"name":call.name,"arguments":call.arguments.to_string()}));
                    let done = position + 1;
                    let last = done == calls.len();
                    while let Some(item) =
                        replayed.next_if(|item| last || item.calls_before <= done as u64)
                    {
                        input.push(item.wire);
                    }
                }
            }
            Message::Tool {
                tool_call_id,
                content,
                ..
            } if tools_enabled => {
                input.push(
                    json!({"type":"function_call_output","call_id":tool_call_id,"output":content}),
                );
            }
            _ => {
                return Err(io::Error::other(
                    "enable a toolset to replay a tool session",
                ));
            }
        }
    }
    if native_compaction_eligible {
        input = native::prune_pre_checkpoint_items(
            &input,
            RETAINED_USER_MESSAGE_TOKEN_BUDGET,
            RETAINED_SUMMARY_TOKEN_BUDGET,
            true,
            &[],
        );
    }
    Ok(input)
}

struct ReplayItem {
    index: u64,
    calls_before: u64,
    wire: Value,
}

/// Mirrors `_capture_encrypted_item`: keep reasoning/compaction items carrying an
/// encrypted blob (skipping transient `rs_tmp_` ids), stamped with issuer provenance.
fn capture_encrypted_item(
    item: &OutputItem,
    index: usize,
    calls_before: usize,
    issuer_kind: &str,
    issuer_model: Option<&str>,
) -> Option<Value> {
    let summary_parts = || -> Vec<Value> {
        item.summary
            .iter()
            .flatten()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .map(|text| json!({"type": "summary_text", "text": text}))
            .collect()
    };
    let Some(encrypted) = item
        .encrypted_content
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        // A summary-only reasoning item has no replay blob, but its readable
        // summary still belongs on the assistant turn for display and storage.
        if item.kind == "reasoning" {
            let summary = summary_parts();
            if !summary.is_empty() {
                return Some(json!({
                    "type": "reasoning",
                    "summary": summary,
                    "_codex_output_index": index,
                    "_codex_calls_before": calls_before,
                }));
            }
        }
        return None;
    };
    if item.kind == "reasoning"
        && item
            .id
            .as_deref()
            .is_some_and(|id| id.starts_with("rs_tmp_"))
    {
        return None;
    }
    let kind = if item.kind == "compaction" {
        "compaction"
    } else {
        "reasoning"
    };
    let mut raw = json!({
        "type": kind,
        "encrypted_content": encrypted,
        "_codex_output_index": index,
        "_codex_calls_before": calls_before,
    });
    if !issuer_kind.is_empty() {
        raw["_issuer_kind"] = json!(issuer_kind);
    }
    if let Some(model) = issuer_model.filter(|model| !model.trim().is_empty()) {
        raw["_issuer_model"] = json!(model);
    }
    if kind == "compaction" {
        return Some(raw);
    }
    if let Some(id) = item.id.as_deref().filter(|s| !s.trim().is_empty()) {
        raw["id"] = json!(id);
    }
    if item.summary.is_some() {
        raw["summary"] = json!(summary_parts());
    }
    Some(raw)
}

/// Capture assistant `message` output items so later turns replay the exact item
/// (prefix-cache hit) subject to endpoint item-id policy, like upstream `_OutputScan._message`.
fn capture_message_item(
    item: &OutputItem,
    parts: &[String],
    index: usize,
    calls_before: usize,
) -> Value {
    let id = item.id.as_deref().filter(|id| !id.trim().is_empty());
    let phase = item
        .phase
        .as_deref()
        .map(|phase| phase.trim().to_ascii_lowercase())
        .filter(|phase| !phase.is_empty());
    let status = normalize_message_status(item.status.as_deref());
    let mut raw = json!({
        "type": "message",
        "role": "assistant",
        "status": status,
        "content": parts.iter().map(|text| json!({"type":"output_text","text":text})).collect::<Vec<_>>(),
        "_codex_output_index": index,
        "_codex_calls_before": calls_before,
    });
    if let Some(id) = id {
        raw["id"] = json!(id.trim());
    }
    if let Some(phase) = phase {
        raw["phase"] = json!(phase);
    }
    raw
}

fn is_commentary_phase(phase: Option<&str>) -> bool {
    phase.is_some_and(|phase| {
        matches!(
            phase.trim().to_ascii_lowercase().as_str(),
            "commentary" | "analysis"
        )
    })
}

fn normalize_message_status(value: Option<&str>) -> String {
    let normalized = value
        .unwrap_or("completed")
        .trim()
        .to_ascii_lowercase()
        .replace(['-', ' '], "_");
    if matches!(
        normalized.as_str(),
        "completed" | "incomplete" | "in_progress"
    ) {
        normalized
    } else {
        "completed".to_owned()
    }
}

/// Mirrors `_replay_reasoning_items` plus `_preflight_encrypted`: drop blob-less,
/// duplicate-id, compaction (unless native compaction is active), foreign-issuer and
/// foreign-model items; strip `id` and Hermes provenance fields.
fn replay_reasoning(
    items: &[Value],
    seen: &mut HashSet<String>,
    current_issuer_kind: Option<&str>,
    current_issuer_model: Option<&str>,
    native_compaction_eligible: bool,
) -> Vec<ReplayItem> {
    let mut replayed = Vec::new();
    for item in items {
        let kind = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("reasoning");
        if kind != "reasoning" && kind != "compaction" {
            continue;
        }
        let Some(encrypted) = item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        if kind == "compaction" && !native_compaction_eligible {
            continue;
        }
        if let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            && !seen.insert(id.to_owned())
        {
            continue;
        }
        let item_issuer =
            route::canonical_issuer_kind(item.get("_issuer_kind").and_then(Value::as_str));
        let item_model = item.get("_issuer_model").and_then(Value::as_str);
        let foreign_issuer = current_issuer_kind.is_some()
            && item_issuer.is_some()
            && item_issuer.as_deref() != current_issuer_kind;
        let foreign_model =
            !route::model_can_read_blob(current_issuer_kind, item_model, current_issuer_model);
        if foreign_issuer || foreign_model {
            continue;
        }
        let wire = if kind == "compaction" {
            json!({"type":"compaction","encrypted_content":encrypted})
        } else {
            let summary = item
                .get("summary")
                .filter(|value| value.is_array())
                .cloned()
                .unwrap_or_else(|| json!([]));
            json!({"type":"reasoning","encrypted_content":encrypted,"summary":summary})
        };
        let index = item
            .get("_codex_output_index")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let calls_before = item
            .get("_codex_calls_before")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        replayed.push(ReplayItem {
            index,
            calls_before,
            wire,
        });
    }
    replayed
}

/// `_replay_message_items`: replay stored assistant message items, dropping their id when
/// the turn carries encrypted reasoning (the bound reasoning item id is stripped with
/// store=false) or the endpoint binds replayed ids to a connection.
fn replay_message_items(
    items: &[Value],
    drop_replay_item_ids: bool,
    current_issuer_kind: Option<&str>,
    linked_to_reasoning: bool,
) -> Vec<ReplayItem> {
    let mut replayed = Vec::new();
    for raw_item in items {
        if raw_item.get("type").and_then(Value::as_str) != Some("message")
            || raw_item.get("role").and_then(Value::as_str) != Some("assistant")
        {
            continue;
        }
        let parts: Vec<String> = raw_item
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|part| {
                matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("output_text" | "text")
                )
            })
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        if parts.is_empty() {
            continue;
        }
        let item_id = raw_item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let mut keep_id = !drop_replay_item_ids
            && !linked_to_reasoning
            && item_id.is_some_and(|id| id.chars().count() <= 64);
        if keep_id
            && current_issuer_kind == Some("codex_backend")
            && !item_id.is_some_and(|id| id.starts_with("msg"))
        {
            keep_id = false;
        }
        let content = json!(
            parts
                .iter()
                .map(|text| json!({"type":"output_text","text":text}))
                .collect::<Vec<_>>()
        );
        let mut wire = json!({
            "type": "message",
            "role": "assistant",
            "status": normalize_message_status(raw_item.get("status").and_then(Value::as_str)),
            "content": content,
        });
        if keep_id && let Some(id) = item_id {
            wire["id"] = json!(id);
        }
        if let Some(phase) = raw_item
            .get("phase")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|phase| !phase.is_empty())
        {
            wire["phase"] = json!(phase);
        }
        let index = raw_item
            .get("_codex_output_index")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let calls_before = raw_item
            .get("_codex_calls_before")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        replayed.push(ReplayItem {
            index,
            calls_before,
            wire,
        });
    }
    replayed
}

fn parse_tool_call(id: String, name: String, arguments: &str) -> io::Result<ToolCall> {
    let arguments: Value = serde_json::from_str(arguments)
        .map_err(|_| io::Error::other("invalid function call arguments"))?;
    if id.trim().is_empty() || name.trim().is_empty() || !arguments.is_object() {
        return Err(io::Error::other(
            "model returned an incomplete function call",
        ));
    }
    Ok(ToolCall {
        id,
        name,
        arguments,
    })
}

#[derive(Deserialize)]
struct ApiResponse {
    status: Option<String>,
    incomplete_details: Option<Value>,
    error: Option<Value>,
    usage: Option<Value>,
    #[serde(default)]
    service_tier: Option<String>,
    #[serde(default)]
    output: Vec<OutputItem>,
    output_text: Option<String>,
}
#[derive(Deserialize)]
struct OutputItem {
    #[serde(rename = "type", default)]
    kind: String,
    role: Option<String>,
    status: Option<String>,
    id: Option<String>,
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
    content: Option<Vec<OutputPart>>,
    encrypted_content: Option<String>,
    summary: Option<Vec<Value>>,
    phase: Option<String>,
}
#[derive(Clone, Deserialize)]
struct OutputPart {
    #[serde(rename = "type", default)]
    kind: String,
    text: Option<String>,
    refusal: Option<String>,
}

fn official_openai_api_host(base_url: &str) -> bool {
    let Ok(url) = Url::parse(base_url) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    url.scheme() == "https" && (host == "api.openai.com" || host.ends_with(".api.openai.com"))
}

/// Classify a non-completed terminal Responses object like upstream's
/// `_normalize_codex_response`: an `incomplete` response with reason
/// `content_filter` is a provider safety block, other incomplete reasons
/// (`max_output_tokens`, ...) are truncation, and `failed`/`cancelled` carry
/// only the status. The provider error body is never surfaced.
fn terminal_failure(
    status: Option<&str>,
    incomplete_details: Option<&Value>,
    error: Option<&Value>,
) -> io::Error {
    let status = status.map(|s| s.trim().to_ascii_lowercase());
    match status.as_deref() {
        Some("incomplete") => {
            let reason = incomplete_details
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str)
                .map(|r| r.trim().to_ascii_lowercase())
                .filter(|r| !r.is_empty());
            match reason.as_deref() {
                Some("content_filter") => io::Error::other(
                    "Responses API response blocked by the provider (content_filter)",
                ),
                Some(reason)
                    if reason
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_') =>
                {
                    io::Error::other(format!(
                        "Responses API response was truncated (incomplete: {reason})"
                    ))
                }
                _ => io::Error::other("Responses API response was truncated (incomplete)"),
            }
        }
        Some(kind @ ("failed" | "cancelled")) => {
            // The provider error body is deliberately not echoed.
            let _ = error;
            io::Error::other(format!("Responses API response {kind}"))
        }
        _ => io::Error::other("Responses API did not return a completed response"),
    }
}

fn summary_terminal_failure(
    status: Option<&str>,
    incomplete_details: Option<&Value>,
    _error: Option<&Value>,
    usage: Option<hermes_contracts::TokenUsage>,
) -> AdapterError {
    let status = status.map(|s| s.trim().to_ascii_lowercase());
    match status.as_deref() {
        Some("incomplete") => {
            let reason = incomplete_details
                .and_then(|details| details.get("reason"))
                .and_then(Value::as_str)
                .map(|reason| reason.trim().to_ascii_lowercase());
            if reason.as_deref() == Some("content_filter") {
                super::summary_failure(
                    FailureKind::Refusal,
                    "summary response was blocked by the provider (content_filter)",
                    usage,
                )
            } else {
                super::summary_failure(FailureKind::Truncated, super::TRUNCATED_SUMMARY, usage)
            }
        }
        Some(kind @ ("failed" | "cancelled")) => super::summary_failure(
            FailureKind::Http,
            &format!("Responses API response {kind}"),
            usage,
        ),
        _ => super::summary_failure(
            FailureKind::Http,
            "Responses API did not return a completed response",
            usage,
        ),
    }
}

fn output_text_from_item(item: &OutputItem) -> (String, bool) {
    let mut text = String::new();
    let mut refused = false;
    for part in item.content.iter().flatten() {
        match part.kind.as_str() {
            "output_text" => {
                if let Some(body) = &part.text {
                    text.push_str(body);
                }
            }
            "refusal" => {
                refused = true;
                if let Some(body) = part.refusal.as_ref().or(part.text.as_ref()) {
                    text.push_str(body);
                }
            }
            _ => {}
        }
    }
    (text, refused)
}

/// Aggregate a streamed Responses summary: text deltas (or completed message items when a host
/// only sends `output_item.done`) plus the terminal usage/status.
async fn read_summary_stream(
    response: reqwest::Response,
) -> Result<(String, Option<hermes_contracts::TokenUsage>), AdapterError> {
    let mut events = Box::pin(crate::model::response_events(response));
    let mut streamed = String::new();
    let mut item_text = String::new();
    let mut refused = false;
    let mut usage_value: Option<Value> = None;
    let mut served_tier: Option<String> = None;
    let mut terminal = false;
    while let Some(event) = events.next().await {
        let event = event?;
        if event.event.eq_ignore_ascii_case("error") {
            return Err(super::summary_failure(
                FailureKind::Http,
                "Responses API stream emitted an error event",
                None,
            ));
        }
        let frame: Value = serde_json::from_str(&event.data).map_err(|_| {
            super::summary_failure(
                FailureKind::InvalidJson,
                "invalid Responses API stream event",
                None,
            )
        })?;
        let kind = frame
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(&event.event);
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = frame.get("delta").and_then(Value::as_str) {
                    streamed.push_str(delta);
                }
            }
            "response.refusal.delta" => {
                refused = true;
                if let Some(delta) = frame.get("delta").and_then(Value::as_str) {
                    streamed.push_str(delta);
                }
            }
            "response.output_item.done" => {
                if let Some(item_value) = frame.get("item")
                    && let Ok(item) = serde_json::from_value::<OutputItem>(item_value.clone())
                    && item.role.as_deref().is_none_or(|role| role == "assistant")
                {
                    let (text, item_refused) = output_text_from_item(&item);
                    item_text.push_str(&text);
                    refused |= item_refused;
                }
            }
            "response.completed" => {
                let status = frame.pointer("/response/status").and_then(Value::as_str);
                usage_value = frame.pointer("/response/usage").cloned();
                served_tier = frame
                    .pointer("/response/service_tier")
                    .and_then(Value::as_str)
                    .or_else(|| frame.get("service_tier").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|tier| !tier.is_empty())
                    .map(str::to_owned);
                if !status.is_some_and(|status| status.eq_ignore_ascii_case("completed")) {
                    let usage = super::normalize_usage_with_tier(
                        usage_value.as_ref(),
                        super::UsageMode::Responses,
                        served_tier.as_deref(),
                    );
                    return Err(summary_terminal_failure(
                        status,
                        frame.pointer("/response/incomplete_details"),
                        frame.pointer("/response/error"),
                        usage,
                    ));
                }
                terminal = true;
                break;
            }
            "response.failed" | "response.incomplete" => {
                let status = frame
                    .pointer("/response/status")
                    .and_then(Value::as_str)
                    .or(Some(if kind == "response.failed" {
                        "failed"
                    } else {
                        "incomplete"
                    }));
                usage_value = frame.pointer("/response/usage").cloned();
                served_tier = frame
                    .pointer("/response/service_tier")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|tier| !tier.is_empty())
                    .map(str::to_owned);
                let usage = super::normalize_usage_with_tier(
                    usage_value.as_ref(),
                    super::UsageMode::Responses,
                    served_tier.as_deref(),
                );
                return Err(summary_terminal_failure(
                    status,
                    frame.pointer("/response/incomplete_details"),
                    frame.pointer("/response/error"),
                    usage,
                ));
            }
            _ => {}
        }
    }
    if !terminal {
        return Err(super::summary_failure(
            FailureKind::Connection,
            "Responses API stream ended before response.completed",
            None,
        ));
    }
    let usage = super::normalize_usage_with_tier(
        usage_value.as_ref(),
        super::UsageMode::Responses,
        served_tier.as_deref(),
    );
    if refused {
        return Err(super::summary_failure(
            FailureKind::Refusal,
            "summary response was refusal content",
            usage,
        ));
    }
    let text = if streamed.trim().is_empty() {
        item_text
    } else {
        streamed
    };
    if text.trim().is_empty() {
        return Err(super::summary_failure(
            FailureKind::Empty,
            "summary response was empty",
            usage,
        ));
    }
    Ok((text, usage))
}

/// `_cache_scope_from_session_id`: strip cron per-fire timestamp so repeat fires share a scope.
fn cache_scope_from_session_id(session_id: &str) -> String {
    let sid = session_id.trim();
    if sid.starts_with("cron_")
        && let Some((head, seconds)) = sid.rsplit_once('_')
        && seconds.len() == 6
        && seconds.bytes().all(|b| b.is_ascii_digit())
        && let Some((base, date)) = head.rsplit_once('_')
        && date.len() == 8
        && date.bytes().all(|b| b.is_ascii_digit())
    {
        return base.to_owned();
    }
    sid.to_owned()
}

/// `_content_cache_key`: `pck_<sha256[:24]>` of (scope, instructions, name-sorted tools).
fn content_cache_key(instructions: &str, tools: &[Value], scope: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    if instructions.is_empty() && tools.is_empty() {
        return None;
    }
    let mut sorted: Vec<&Value> = tools.iter().collect();
    sorted.sort_by_key(|tool| {
        tool.get("name")
            .and_then(Value::as_str)
            .or_else(|| tool.get("type").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned()
    });
    let tools_part = if sorted.is_empty() {
        String::new()
    } else {
        serde_json::to_string(&sorted).unwrap_or_default()
    };
    let content = format!("{scope}\0{instructions}\0{tools_part}");
    let digest = Sha256::digest(content.as_bytes());
    let hex: String = digest
        .iter()
        .take(12)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Some(format!("pck_{hex}"))
}

const EXTENDED_PROMPT_CACHE_MODELS: [&str; 12] = [
    "gpt-5.5-pro",
    "gpt-5.5",
    "gpt-5.4",
    "gpt-5.2",
    "gpt-5.1-codex-max",
    "gpt-5.1-codex-mini",
    "gpt-5.1-chat-latest",
    "gpt-5.1-codex",
    "gpt-5.1",
    "gpt-5-codex",
    "gpt-5",
    "gpt-4.1",
];

/// `_default_prompt_cache_retention_for_request`: Meta Model API and Bedrock Mantle models.
fn default_prompt_cache_retention(model: &str, base_url: &str) -> Option<&'static str> {
    let host = reqwest::Url::parse(base_url.trim())
        .ok()
        .and_then(|url| {
            url.host_str()
                .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
        })
        .unwrap_or_default();
    if host == "api.meta.ai" {
        return Some("24h");
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() != 4
        || parts[0] != "bedrock-mantle"
        || parts[1].is_empty()
        || parts[2] != "api"
        || parts[3] != "aws"
    {
        return None;
    }
    let normalized = model.trim().to_ascii_lowercase().replace('_', "-");
    let base = if normalized.len() > 11 {
        let (head, date) = normalized.split_at(normalized.len() - 11);
        let valid_date = date.starts_with('-')
            && date.as_bytes()[5] == b'-'
            && date.as_bytes()[8] == b'-'
            && date
                .bytes()
                .enumerate()
                .all(|(i, b)| i == 0 || i == 5 || i == 8 || b.is_ascii_digit());
        if valid_date {
            head
        } else {
            normalized.as_str()
        }
    } else {
        normalized.as_str()
    };
    let matched = EXTENDED_PROMPT_CACHE_MODELS.iter().any(|name| {
        base == *name
            || ['.', '/', ':']
                .iter()
                .any(|sep| base.ends_with(&format!("{sep}{name}")))
    });
    matched.then_some("24h")
}

#[cfg(test)]
mod auth_tests {
    use super::official_openai_api_host;

    #[test]
    fn ambient_openai_key_host_match_is_exact_and_https_only() {
        assert!(official_openai_api_host("https://api.openai.com/v1"));
        assert!(official_openai_api_host("https://tenant.api.openai.com/v1"));
        assert!(official_openai_api_host("https://api.openai.com./v1"));
        assert!(!official_openai_api_host("http://api.openai.com/v1"));
        assert!(!official_openai_api_host(
            "https://api.openai.com.attacker.test/v1"
        ));
        assert!(!official_openai_api_host(
            "https://proxy.test/api.openai.com/v1"
        ));
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use hermes_config::model::ReasoningConfig;

    fn user(text: &str) -> Message {
        Message::User {
            content: text.to_owned(),
        }
    }

    fn assistant(content: &str, reasoning: Vec<Value>) -> Message {
        Message::Assistant {
            content: content.to_owned(),
            reasoning,
        }
    }

    #[test]
    fn codex_backend_sends_typed_text_parts_and_other_routes_strings() {
        let history = [user("hi"), assistant("pong", Vec::new()), user("again")];
        let codex = responses_input(
            &history,
            false,
            true,
            false,
            true,
            Some("codex_backend"),
            Some("m"),
        )
        .unwrap();
        assert_eq!(
            codex[0]["content"],
            json!([{"type":"input_text","text":"hi"}])
        );
        assert_eq!(
            codex[1]["content"],
            json!([{"type":"output_text","text":"pong"}])
        );
        let generic = responses_input(
            &history,
            false,
            false,
            false,
            true,
            Some("other:x"),
            Some("m"),
        )
        .unwrap();
        assert_eq!(generic[0]["content"], "hi");
        assert_eq!(generic[1]["content"], "pong");
    }

    #[test]
    fn message_item_ids_replay_per_endpoint_and_drop_when_linked_to_reasoning() {
        let message = json!({
            "type":"message","role":"assistant","status":"completed","id":"msg_short",
            "phase":"final_answer","content":[{"type":"output_text","text":"pong"}],
            "_codex_output_index":1
        });
        let history = [
            user("hi"),
            assistant("pong", vec![message.clone()]),
            user("again"),
        ];
        let generic = responses_input(
            &history,
            false,
            false,
            false,
            true,
            Some("other:x"),
            Some("m"),
        )
        .unwrap();
        let replayed = generic
            .iter()
            .find(|item| item["type"] == "message" && item["role"] == "assistant")
            .unwrap();
        assert_eq!(replayed["id"], "msg_short");
        assert_eq!(replayed["phase"], "final_answer");
        assert_eq!(replayed["status"], "completed");
        assert_eq!(
            replayed["content"],
            json!([{"type":"output_text","text":"pong"}])
        );

        let dropped = responses_input(
            &history,
            false,
            false,
            true,
            true,
            Some("other:x"),
            Some("m"),
        )
        .unwrap();
        let replayed = dropped
            .iter()
            .find(|item| item["type"] == "message" && item["role"] == "assistant")
            .unwrap();
        assert!(replayed.get("id").is_none());

        // Codex backend only accepts msg-prefixed item ids.
        let mut foreign = message.clone();
        foreign["id"] = json!("123e4567-e89b-12d3-a456-426614174000");
        let foreign_history = [user("hi"), assistant("pong", vec![foreign]), user("again")];
        let codex = responses_input(
            &foreign_history,
            false,
            true,
            false,
            true,
            Some("codex_backend"),
            Some("m"),
        )
        .unwrap();
        let replayed = codex
            .iter()
            .find(|item| item["type"] == "message" && item["role"] == "assistant")
            .unwrap();
        assert!(replayed.get("id").is_none());
        assert_eq!(
            replayed["content"],
            json!([{"type":"output_text","text":"pong"}])
        );

        // A turn carrying encrypted reasoning drops its message id (orphan rs_* id stripped).
        let reasoning = json!({"type":"reasoning","encrypted_content":"blob","summary":[]});
        let linked_history = [
            user("hi"),
            assistant("pong", vec![reasoning, message]),
            user("again"),
        ];
        let linked = responses_input(
            &linked_history,
            false,
            false,
            false,
            true,
            Some("other:x"),
            Some("m"),
        )
        .unwrap();
        let replayed = linked
            .iter()
            .find(|item| item["type"] == "message" && item["role"] == "assistant")
            .unwrap();
        assert!(replayed.get("id").is_none());
        assert_eq!(
            linked
                .iter()
                .filter(|item| item["type"] == "reasoning")
                .count(),
            1
        );
    }

    #[test]
    fn assistant_message_items_are_captured_without_id_or_phase_and_replay_parts() {
        let item = OutputItem {
            kind: "message".to_owned(),
            role: Some("assistant".to_owned()),
            status: Some("completed".to_owned()),
            id: None,
            call_id: None,
            name: None,
            arguments: None,
            content: None,
            encrypted_content: None,
            summary: None,
            phase: None,
        };
        let captured = capture_message_item(&item, &["pong".to_owned()], 1, 0);
        assert_eq!(captured["status"], "completed");
        assert!(captured.get("id").is_none());
        assert!(captured.get("phase").is_none());
        let history = [user("hi"), assistant("pong", vec![captured]), user("again")];
        let generic = responses_input(
            &history,
            false,
            false,
            false,
            true,
            Some("other:x"),
            Some("m"),
        )
        .unwrap();
        let replayed = generic
            .iter()
            .find(|item| item["type"] == "message" && item["role"] == "assistant")
            .unwrap();
        assert_eq!(
            replayed["content"],
            json!([{"type":"output_text","text":"pong"}])
        );
        assert_eq!(replayed["status"], "completed");
        assert!(replayed.get("id").is_none());
    }

    #[test]
    fn reasoning_replay_requires_matching_issuer_and_model_but_keeps_legacy_items() {
        let issuer = "other:https://responses.example.com/v1";
        let stamped = json!({
            "type":"reasoning","encrypted_content":"model-a-blob",
            "_issuer_kind":issuer,"_issuer_model":"gpt-5.6-sol"
        });
        let legacy =
            json!({"type":"reasoning","encrypted_content":"legacy-blob","_issuer_kind":issuer});
        let unstamped = json!({"type":"reasoning","encrypted_content":"unstamped-blob"});
        let history = [assistant("done", vec![stamped, legacy, unstamped])];

        let same = responses_input(
            &history,
            false,
            false,
            false,
            true,
            Some(issuer),
            Some("gpt-5.6-sol"),
        )
        .unwrap();
        let blobs: Vec<_> = same
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .map(|item| item["encrypted_content"].as_str().unwrap())
            .collect();
        assert_eq!(blobs, ["model-a-blob", "legacy-blob", "unstamped-blob"]);
        assert!(
            same.iter()
                .all(|item| item.get("_issuer_kind").is_none()
                    && item.get("_issuer_model").is_none())
        );

        let other_model = responses_input(
            &history,
            false,
            false,
            false,
            true,
            Some(issuer),
            Some("gpt-5.7-sol"),
        )
        .unwrap();
        let blobs: Vec<_> = other_model
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .map(|item| item["encrypted_content"].as_str().unwrap())
            .collect();
        assert_eq!(blobs, ["legacy-blob", "unstamped-blob"]);

        // Endpoint-stamped legacy items replay only on the matching issuer; unstamped
        // items stay backwards-compatible and replay everywhere.
        let foreign_issuer = responses_input(
            &history,
            false,
            false,
            false,
            true,
            Some("codex_backend"),
            Some("gpt-5.6-sol"),
        )
        .unwrap();
        let blobs: Vec<_> = foreign_issuer
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .map(|item| item["encrypted_content"].as_str().unwrap())
            .collect();
        assert_eq!(blobs, ["unstamped-blob"]);
    }

    #[test]
    fn compaction_items_are_recorded_but_not_replayed_without_native_compaction() {
        let compaction = json!({
            "type":"compaction","encrypted_content":"checkpoint",
            "_issuer_kind":"other:x","_issuer_model":"m"
        });
        let history = [assistant("done", vec![compaction.clone()])];
        let items = responses_input(
            &history,
            false,
            false,
            false,
            true,
            Some("other:x"),
            Some("m"),
        )
        .unwrap();
        assert!(items.iter().all(|item| item["type"] != "compaction"));
        let mut seen = HashSet::new();
        assert!(
            replay_reasoning(
                std::slice::from_ref(&compaction),
                &mut seen,
                Some("other:x"),
                Some("m"),
                false
            )
            .is_empty()
        );
        assert_eq!(
            replay_reasoning(&[compaction], &mut seen, Some("other:x"), Some("m"), true).len(),
            1
        );
    }

    #[test]
    fn native_compaction_payload_is_gated_and_prunes_checkpoint_input() {
        let client = |model: &str, base_url: &str, provider: &str| {
            Responses::with_system_prompt(base_url, model.to_owned(), false, Vec::new(), None)
                .unwrap()
                .with_provider(Some(provider.to_owned()))
        };
        let eligible = client("gpt-5.6", "https://api.openai.com/v1", "openai")
            .with_native_compaction(true, None, Some(250_000), false);
        let (is_xai, is_codex, quirks, _) = eligible.route();
        assert_eq!(
            eligible.native_context_management(is_xai, is_codex, quirks),
            Some(vec![
                json!({"type":"compaction","compact_threshold":241_808})
            ])
        );
        let disabled = client("gpt-5.6", "https://api.openai.com/v1", "openai")
            .with_native_compaction(false, None, None, false);
        let (is_xai, is_codex, quirks, _) = disabled.route();
        assert!(
            disabled
                .native_context_management(is_xai, is_codex, quirks)
                .is_none()
        );
        let checkpoint_gated = client("gpt-5.6", "https://api.openai.com/v1", "openai")
            .with_native_compaction(true, None, None, true);
        let (is_xai, is_codex, quirks, _) = checkpoint_gated.route();
        assert!(
            checkpoint_gated
                .native_context_management(is_xai, is_codex, quirks)
                .is_none()
        );
        let relay = client("gpt-5.6", "https://openrouter.ai/api/v1", "openrouter")
            .with_native_compaction(true, None, None, false);
        let (is_xai, is_codex, quirks, _) = relay.route();
        assert!(
            relay
                .native_context_management(is_xai, is_codex, quirks)
                .is_none()
        );
        let wrong_model = client("gpt-5.1", "https://api.openai.com/v1", "openai")
            .with_native_compaction(true, None, None, false);
        let (is_xai, is_codex, quirks, _) = wrong_model.route();
        assert!(
            wrong_model
                .native_context_management(is_xai, is_codex, quirks)
                .is_none()
        );

        let checkpoint = json!({
            "type":"compaction","encrypted_content":"checkpoint",
            "_issuer_kind":"other:https://api.openai.com/v1","_issuer_model":"gpt-5.6"
        });
        let history = vec![
            Message::User {
                content: "old ask".into(),
            },
            assistant("done", vec![checkpoint]),
            Message::User {
                content: "new ask".into(),
            },
        ];
        let off = responses_input(
            &history,
            false,
            false,
            true,
            true,
            Some("other:https://api.openai.com/v1"),
            Some("gpt-5.6"),
        )
        .unwrap();
        assert!(off.iter().all(|item| item["type"] != "compaction"));
        let on = responses_input_with_native(
            &history,
            false,
            false,
            true,
            true,
            Some("other:https://api.openai.com/v1"),
            Some("gpt-5.6"),
            true,
        )
        .unwrap();
        assert_eq!(on[0]["type"], "compaction");
        assert!(on.iter().any(|item| item["content"] == "old ask"));
        assert_eq!(on.last().unwrap()["content"], "new ask");
    }

    #[test]
    fn first_encrypted_rung_only_strips_unverified_but_sent_items() {
        let own = "other:https://api.openai.com/v1";
        let items = vec![
            json!({"type":"reasoning","encrypted_content":"OWN","_issuer_kind":own,"_issuer_model":"gpt-5.5"}),
            json!({"type":"reasoning","encrypted_content":"LEGACY"}),
            json!({"type":"reasoning","encrypted_content":"XAI","_issuer_kind":"xai_responses","_issuer_model":"grok-4.3"}),
            json!({"type":"reasoning","encrypted_content":"O4","_issuer_kind":own,"_issuer_model":"o4-mini"}),
            json!({"type":"compaction","encrypted_content":"CHECKPOINT"}),
        ];
        let mut history = vec![assistant("a", items)];
        let removed =
            route::strip_unverified_reasoning_items(&mut history, Some(own), Some("gpt-5.5"));
        assert_eq!(removed, 1);
        let kept: Vec<_> = route::reasoning_items(&history[0])
            .iter()
            .map(|item| item["encrypted_content"].as_str().unwrap())
            .collect();
        assert_eq!(kept, ["OWN", "XAI", "O4", "CHECKPOINT"]);
        assert_eq!(
            route::strip_unverified_reasoning_items(&mut history, Some(own), Some("gpt-5.5")),
            0
        );
    }

    #[test]
    fn xai_and_profile_reasoning_routes_shape_fields() {
        let include = vec!["reasoning.encrypted_content"];
        let (reasoning, inc) = reasoning::fields_for(
            "grok-4.6",
            "https://api.x.ai/v1",
            None,
            true,
            false,
            None,
            false,
        );
        assert_eq!(reasoning, Some(json!({"effort":"medium"})));
        assert_eq!(inc, include);
        let (reasoning, inc) = reasoning::fields_for(
            "grok-4.20-0309",
            "https://api.x.ai/v1",
            Some(&ReasoningConfig::Effort("high".into())),
            true,
            false,
            None,
            false,
        );
        assert_eq!(reasoning, None);
        assert_eq!(inc, include);
        let (reasoning, inc) = reasoning::fields_for(
            "grok-4.6",
            "https://api.x.ai/v1",
            Some(&ReasoningConfig::Disabled),
            true,
            false,
            None,
            false,
        );
        assert_eq!(reasoning, None);
        assert!(inc.is_empty());

        let payload = json!({"effort":"low"});
        let (reasoning, inc) = reasoning::fields_for(
            "gpt-5.4",
            "https://api.githubcopilot.com",
            None,
            false,
            true,
            Some(&payload),
            false,
        );
        assert_eq!(reasoning, Some(json!({"effort":"low","summary":"auto"})));
        assert!(inc.is_empty());

        let (reasoning, _) = reasoning::fields_for(
            "gpt-5.5",
            "https://api.openai.com/v1",
            None,
            false,
            false,
            None,
            true,
        );
        assert_eq!(
            reasoning,
            Some(json!({"effort":"medium","summary":"auto","context":"all_turns"}))
        );
    }

    #[test]
    fn all_turns_only_on_verified_openai_models() {
        let model = |name: &str| {
            Responses::with_system_prompt(
                "https://api.openai.com/v1",
                name.to_owned(),
                false,
                Vec::new(),
                None,
            )
            .unwrap()
        };
        for (name, codex, expected) in [
            ("gpt-5.5", false, true),
            ("gpt-6.1-sol", false, true),
            ("o4-mini", false, false),
            ("gpt-5-mini", false, false),
            ("gpt-5.5", true, false),
        ] {
            let client = model(name);
            assert_eq!(
                client.sends_all_turns(codex, name),
                expected,
                "{name}/{codex}"
            );
        }
        let relay = Responses::with_system_prompt(
            "https://relay.example.com/v1",
            "gpt-5.5".into(),
            false,
            Vec::new(),
            None,
        )
        .unwrap();
        assert!(!relay.sends_all_turns(false, "gpt-5.5"));
        let client = model("gpt-5.5");
        client
            .all_turns_rejected
            .lock()
            .unwrap()
            .insert("gpt-5.5".to_owned());
        assert!(!client.sends_all_turns(false, "gpt-5.5"));
    }

    #[test]
    fn summary_body_applies_reasoning_controls_cache_key_and_defaults() {
        let wire = vec![
            json!({"role": "system", "content": "Summarize compactly."}),
            json!({"role": "user", "content": "TURNS TO SUMMARIZE"}),
        ];
        // Default: no reasoning/include/stream and no cache key without a scope.
        let plain = Responses::with_system_prompt(
            "http://127.0.0.1:9/v1",
            "test-model".into(),
            false,
            Vec::new(),
            None,
        )
        .unwrap();
        let body = plain.summary_body(&wire).unwrap();
        assert!(body.get("reasoning").is_none());
        assert!(body.get("include").is_none());
        assert!(body.get("prompt_cache_key").is_none());
        assert!(body.get("stream").is_none());

        let reasoning = Responses::with_system_prompt(
            "https://api.openai.com/v1",
            "gpt-5.6".into(),
            false,
            Vec::new(),
            None,
        )
        .unwrap()
        .with_reasoning(Some(ReasoningConfig::Effort("high".into())))
        .with_cache_scope(Some("sess-1".into()));
        let body = reasoning.summary_body(&wire).unwrap();
        assert_eq!(body["reasoning"], json!({"effort":"high","summary":"auto"}));
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        let key = body["prompt_cache_key"].as_str().unwrap();
        assert!(key.starts_with("pck_") && key.len() == 28, "{key}");
        // Same scope + static instructions hash to the same key; a new scope rotates it.
        assert_eq!(
            reasoning.summary_body(&wire).unwrap()["prompt_cache_key"],
            json!(key)
        );
        let other_scope = Responses::with_system_prompt(
            "https://api.openai.com/v1",
            "gpt-5.6".into(),
            false,
            Vec::new(),
            None,
        )
        .unwrap()
        .with_reasoning(Some(ReasoningConfig::Effort("high".into())))
        .with_cache_scope(Some("sess-2".into()));
        assert_ne!(
            other_scope.summary_body(&wire).unwrap()["prompt_cache_key"],
            json!(key)
        );

        let disabled = Responses::with_system_prompt(
            "https://api.openai.com/v1",
            "gpt-5.1".into(),
            false,
            Vec::new(),
            None,
        )
        .unwrap()
        .with_reasoning(Some(ReasoningConfig::Disabled));
        let body = disabled.summary_body(&wire).unwrap();
        assert_eq!(body["reasoning"], json!({"effort":"none"}));
        assert!(body.get("include").is_none());

        // Chat-era OpenAI models reject any reasoning field.
        let chat_era = Responses::with_system_prompt(
            "https://api.openai.com/v1",
            "gpt-4o".into(),
            false,
            Vec::new(),
            None,
        )
        .unwrap()
        .with_reasoning(Some(ReasoningConfig::Effort("high".into())));
        let body = chat_era.summary_body(&wire).unwrap();
        assert!(body.get("reasoning").is_none());
        assert!(body.get("include").is_none());

        // Task extra_body reasoning wins and falsey effort defaults to medium.
        let mut extra = Responses::with_system_prompt(
            "https://relay.example/v1",
            "gpt-5.6".into(),
            false,
            Vec::new(),
            None,
        )
        .unwrap()
        .with_cache_scope(Some("sess-1".into()));
        extra.extra_body = json!({"reasoning": {"effort": null}, "prompt_cache_key": "caller"})
            .as_object()
            .cloned()
            .unwrap();
        let body = extra.summary_body(&wire).unwrap();
        assert_eq!(
            body["reasoning"],
            json!({"effort":"medium","summary":"auto"})
        );
        assert_eq!(body["prompt_cache_key"], json!("caller"));

        // xAI keeps prompt_cache_key off the top-level body.
        let xai = Responses::with_system_prompt(
            "https://api.x.ai/v1",
            "grok-4.6".into(),
            false,
            Vec::new(),
            None,
        )
        .unwrap()
        .with_provider(Some("xai".into()))
        .with_cache_scope(Some("sess-1".into()));
        let body = xai.summary_body(&wire).unwrap();
        assert!(body.get("prompt_cache_key").is_none());
        assert!(body.get("prompt_cache_retention").is_none());
    }

    #[test]
    fn summary_body_sets_default_cache_retention_for_meta_routes() {
        let wire = vec![json!({"role":"user","content":"TURNS"})];
        let meta = Responses::with_system_prompt(
            "https://api.meta.ai/v1",
            "muse-spark".into(),
            false,
            Vec::new(),
            None,
        )
        .unwrap();
        assert_eq!(
            meta.summary_body(&wire).unwrap()["prompt_cache_retention"],
            json!("24h")
        );
    }

    #[tokio::test]
    async fn streamed_summary_aggregates_sse_text_and_usage() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while bytes.len() < header_end + length {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            let request: Value = serde_json::from_slice(&bytes[header_end..]).unwrap();
            let sse = concat!(
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"STREAMED \"}\n\n",
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"SUMMARY\"}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":2}}}}\n\n"
            );
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            )
            .unwrap();
            request
        });
        let client = Responses::with_system_prompt(
            &format!("http://{address}/v1"),
            "test-model".into(),
            false,
            Vec::new(),
            None,
        )
        .unwrap()
        .with_streamed_summary(true);
        let wire = vec![
            json!({"role":"system","content":"SYS"}),
            json!({"role":"user","content":"TURNS TO SUMMARIZE"}),
        ];
        let (text, usage) = client.summarize(SummaryRoute::Main, &wire).await.unwrap();
        assert_eq!(text, "STREAMED SUMMARY");
        let usage = usage.expect("usage");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.cache_read_tokens, 2);
        assert_eq!(usage.output_tokens, 5);
        let request = server.join().unwrap();
        assert_eq!(request["stream"], json!(true));
        assert!(request["input"].is_array());
    }

    #[test]
    fn cache_controls_follow_meta_mantle_hosts_and_content_hash() {
        assert_eq!(
            default_prompt_cache_retention("anything", "https://api.meta.ai/v1"),
            Some("24h")
        );
        assert_eq!(
            default_prompt_cache_retention("anything", "https://API.META.AI:443/v1"),
            Some("24h")
        );
        assert_eq!(
            default_prompt_cache_retention("gpt-5.5", "https://generic.example/v1"),
            None
        );
        let mantle = "https://bedrock-mantle.us-east-1.api.aws/v1";
        assert_eq!(
            default_prompt_cache_retention("openai.gpt-5.5-pro", mantle),
            Some("24h")
        );
        assert_eq!(
            default_prompt_cache_retention("openai/gpt-5.1-codex-2026-01-01", mantle),
            Some("24h")
        );
        assert_eq!(default_prompt_cache_retention("gpt-4o", mantle), None);
        assert_eq!(
            default_prompt_cache_retention("gpt-5.5", "https://bedrock-mantle.api.aws/v1"),
            None
        );

        assert_eq!(
            cache_scope_from_session_id("cron_job_20260624_143000"),
            "cron_job"
        );
        assert_eq!(cache_scope_from_session_id("conv-1"), "conv-1");
        let tools = vec![
            json!({"type":"function","name":"b"}),
            json!({"type":"function","name":"a"}),
        ];
        let one = content_cache_key("Stay concise.", &tools, "conv-1").unwrap();
        assert!(one.starts_with("pck_") && one.len() == 28);
        let two = content_cache_key(
            "Stay concise.",
            &[tools[1].clone(), tools[0].clone()],
            "conv-1",
        )
        .unwrap();
        assert_eq!(one, two);
        let other = content_cache_key("Stay concise.", &tools, "conv-2").unwrap();
        assert_ne!(one, other);
    }

    fn serve_responses_once(reply: &'static str) -> (String, std::thread::JoinHandle<Value>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while bytes.len() < header_end + length {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            let request: Value = serde_json::from_slice(&bytes[header_end..]).unwrap();
            let content_type = if reply.contains("data:") {
                "text/event-stream"
            } else {
                "application/json"
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
            request
        });
        (format!("http://{address}/v1"), server)
    }

    #[tokio::test]
    async fn non_streaming_commentary_phase_routes_to_reasoning_and_is_captured() {
        let reply = r#"{"status":"completed","output":[
            {"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Checking the repo."}]},
            {"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Done."}]}
        ],"usage":{"input_tokens":5,"output_tokens":2}}"#;
        let (base, server) = serve_responses_once(reply);
        let client =
            Responses::with_system_prompt(&base, "test-model".into(), false, Vec::new(), None)
                .unwrap();
        let mut model = crate::model::ChatModel::Responses(client);
        let (reply, streamed, _) = hermes_runtime::complete_model_reply(&mut model, &[user("hi")])
            .await
            .unwrap();
        assert_eq!(streamed, "");
        let ModelReply::Text { chunks, reasoning } = reply else {
            panic!("expected text reply");
        };
        assert_eq!(chunks, vec!["Done.".to_owned()]);
        assert_eq!(
            hermes_contracts::reasoning::reasoning_text(&reasoning),
            "Checking the repo."
        );
        assert!(
            reasoning
                .iter()
                .any(|item| { item["type"] == "message" && item["phase"] == "commentary" })
        );
        let request = server.join().unwrap();
        assert!(request.get("stream").is_none(), "{request}");
    }

    #[tokio::test]
    async fn streamed_commentary_deltas_stay_off_the_answer_and_stream_reasoning() {
        let reply = concat!(
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_c\",\"role\":\"assistant\",\"phase\":\"commentary\",\"content\":[]}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"item_id\":\"msg_c\",\"delta\":\"Planning. \"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_c\",\"role\":\"assistant\",\"status\":\"completed\",\"phase\":\"commentary\",\"content\":[{\"type\":\"output_text\",\"text\":\"Planning. \"}]}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"message\",\"id\":\"msg_f\",\"role\":\"assistant\",\"phase\":\"final_answer\",\"content\":[]}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"item_id\":\"msg_f\",\"delta\":\"Answer.\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"message\",\"id\":\"msg_f\",\"role\":\"assistant\",\"status\":\"completed\",\"phase\":\"final_answer\",\"content\":[{\"type\":\"output_text\",\"text\":\"Answer.\"}]}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n"
        );
        let (base, server) = serve_responses_once(reply);
        let client =
            Responses::with_system_prompt(&base, "test-model".into(), true, Vec::new(), None)
                .unwrap();
        let mut model = crate::model::ChatModel::Responses(client);
        let (reply, streamed, _) = hermes_runtime::complete_model_reply(&mut model, &[user("hi")])
            .await
            .unwrap();
        assert_eq!(streamed, "Answer.");
        let ModelReply::Text { reasoning, .. } = reply else {
            panic!("expected text reply");
        };
        assert_eq!(
            hermes_contracts::reasoning::reasoning_text(&reasoning),
            "Planning."
        );
        let request = server.join().unwrap();
        assert_eq!(request["stream"], json!(true));
    }
}
