//! Native Google Gemini / Vertex AI `generateContent` / `streamGenerateContent` adapter.
//!
//! Sends OpenAI-shaped runtime history and tool definitions to the native Gemini REST schema
//! (`contents`, `systemInstruction`, function declarations, `generationConfig`) and translates
//! candidates, function calls and `usageMetadata` back into the shared `ModelReply`/`TokenUsage`
//! contracts. Authentication is either `x-goog-api-key` (AI Studio / Vertex express API key) or
//! `Authorization: Bearer` (Vertex OAuth access token), resolved through `NativeConfig` and the
//! standard Google environment variables.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use anyhow::{Result, ensure};
use hermes_config::model::{NativeConfig, ReasoningConfig};
use hermes_contracts::{Message, ModelReply, TokenUsage, ToolCall};
use hermes_runtime::compaction::FailureKind;
use hermes_runtime::{AdapterError, SummaryRoute, TextOutput};
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};

use super::truncation::{Attempt, Recovery, Step, strip_think_blocks};
use super::{
    apply_extra_body, merge_headers, model_endpoint, read_response, record_request_trace,
    response_events, response_failure, transport_failure,
};
use crate::key_cmd::CommandTokenSource;
use crate::native::{
    GOOGLE_ADC_KEY, GeminiAuth, bare_gemini_model_id, normalize_gemini_base_url,
    resolve_gemini_auth,
};
use crate::tls::TlsConfig;
use futures_util::StreamExt;

const GEMINI_DEFAULT_MAX_OUTPUT_TOKENS: u32 = 65535;
const INTERRUPTED_PLACEHOLDER: &str =
    "[The previous response was interrupted before it completed.]";
const SKIP_SIGNATURE: &str = "skip_thought_signature_validator";

pub struct Gemini {
    client: Client,
    base_url: String,
    pub(super) model: String,
    pub(super) provider: Option<String>,
    key: Option<String>,
    stream: bool,
    pub(super) tools: Vec<Value>,
    pub(super) system_prompt: Option<String>,
    pub(super) reasoning: Option<ReasoningConfig>,
    pub(super) summary_model: Option<String>,
    headers: Vec<(String, String)>,
    tls: TlsConfig,
    pub(super) extra_body: serde_json::Map<String, Value>,
    pub(super) key_source: Option<Arc<CommandTokenSource>>,
    pub(super) auxiliary: Option<Box<super::Auxiliary>>,
    pub(super) pool: Option<Box<crate::pool::Binding>>,
    pub(super) api_note: Option<String>,
    pub(super) request_trace: Option<crate::request_trace::RequestTrace>,
    pub(super) native: NativeConfig,
    pub(super) output_tokens_cap: Option<u32>,
}

impl Gemini {
    pub(super) fn billing_route(&self) -> hermes_runtime::pricing::BillingRoute {
        hermes_runtime::pricing::BillingRoute {
            provider: self.provider.clone().unwrap_or_default(),
            model: self.model.clone(),
            base_url: self.base_url.clone(),
        }
    }

    pub fn with_system_prompt(
        base_url: &str,
        model: String,
        stream: bool,
        tools: Vec<Value>,
        system_prompt: Option<String>,
    ) -> Result<Self> {
        ensure!(!model.trim().is_empty(), "model name is empty");
        let (client, _) = model_endpoint(base_url)?;
        Ok(Self {
            client,
            base_url: base_url.trim().trim_end_matches('/').to_owned(),
            model,
            provider: None,
            key: None,
            stream,
            tools,
            system_prompt,
            reasoning: None,
            summary_model: None,
            headers: Vec::new(),
            tls: TlsConfig::default(),
            extra_body: serde_json::Map::new(),
            key_source: None,
            auxiliary: None,
            pool: None,
            api_note: None,
            request_trace: None,
            native: NativeConfig::default(),
            output_tokens_cap: None,
        })
    }

    #[must_use]
    pub fn with_provider(mut self, provider: Option<String>) -> Self {
        self.provider = provider
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
        self
    }

    #[must_use]
    pub fn with_request_trace(mut self, trace: crate::request_trace::RequestTrace) -> Self {
        self.request_trace = Some(trace);
        self
    }

    #[must_use]
    pub fn with_reasoning(mut self, reasoning: Option<ReasoningConfig>) -> Self {
        self.reasoning = reasoning;
        self
    }

    #[must_use]
    pub fn with_api_key(mut self, key: String) -> Self {
        self.key = (!key.trim().is_empty()).then_some(key);
        self.key_source = None;
        self
    }

    pub(super) fn set_api_key(&mut self, key: &str) {
        if !key.trim().is_empty() {
            self.key = Some(key.to_owned());
        }
        self.key_source = None;
    }

    pub fn with_extra_headers(mut self, headers: &[(String, String)]) -> Result<Self> {
        merge_headers(&mut self.headers, headers);
        self.rebuild_client()?;
        Ok(self)
    }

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
        let mut endpoint = Url::parse(&self.base_url).or_else(|_| {
            Url::parse(&normalize_gemini_base_url(
                self.provider.as_deref(),
                &self.base_url,
                &self.native,
            ))
        })?;
        endpoint.set_query(None);
        self.client = super::build_client(&endpoint, &self.headers, &self.tls)?;
        Ok(())
    }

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

    fn request_key(&self) -> Result<Option<String>, AdapterError> {
        if let Some(source) = &self.key_source {
            return source
                .token()
                .map(Some)
                .map_err(|error| io::Error::other(error.to_string()).into());
        }
        Ok(self.key.clone())
    }

    fn base(&self) -> String {
        normalize_gemini_base_url(self.provider.as_deref(), &self.base_url, &self.native)
    }

    fn endpoint_url(&self, model: &str) -> Result<Url, AdapterError> {
        let base = self.base();
        let bare = bare_gemini_model_id(model);
        let method = if self.stream {
            "streamGenerateContent?alt=sse"
        } else {
            "generateContent"
        };
        let raw = format!("{base}/models/{bare}:{method}");
        Url::parse(&raw)
            .map_err(|error| io::Error::other(format!("invalid Gemini endpoint: {error}")).into())
    }

    fn authorize(&self, request: RequestBuilder) -> Result<RequestBuilder, AdapterError> {
        let key = self.request_key()?;
        let explicit_key = key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty() && *key != GOOGLE_ADC_KEY);
        let base = self.base();
        let auth = resolve_gemini_auth(self.provider.as_deref(), &base, &self.native, explicit_key)
            .map_err(io::Error::other)?;
        let request = match auth {
            GeminiAuth::ApiKey(key) => request.header("x-goog-api-key", key),
            GeminiAuth::Bearer(token) => request.bearer_auth(token),
        };
        Ok(request
            .header("x-goog-api-client", "hermes-agent gemini-native")
            .header("user-agent", "hermes-agent (gemini-native)"))
    }

    fn request_body(&self, history: &[Message], model: &str, max_tokens: Option<u32>) -> Value {
        let tools_enabled = !self.tools.is_empty();
        let base = self.base();
        let json_schema_tools = base.to_ascii_lowercase().ends_with("/v1beta");
        let contents = build_gemini_contents(history, self.system_prompt.as_deref(), model);
        let mut body = json!({"contents": contents});
        if let Some(system) = self
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
        {
            body["systemInstruction"] = json!({"parts": [{"text": system}]});
        }
        if tools_enabled {
            let declarations: Vec<Value> = self
                .tools
                .iter()
                .filter_map(|tool| function_declaration(tool, json_schema_tools))
                .collect();
            if !declarations.is_empty() {
                body["tools"] = json!([{"functionDeclarations": declarations}]);
            }
        }
        let thinking = gemini_thinking_config(model, self.reasoning.as_ref());
        let mut generation = serde_json::Map::new();
        let requested = max_tokens.unwrap_or(GEMINI_DEFAULT_MAX_OUTPUT_TOKENS);
        let cap = if thinking
            .as_ref()
            .is_some_and(gemini_thinking_requests_headroom)
        {
            requested.max(GEMINI_DEFAULT_MAX_OUTPUT_TOKENS)
        } else {
            requested
        };
        generation.insert("maxOutputTokens".to_owned(), json!(cap));
        if let Some(thinking) = thinking {
            generation.insert("thinkingConfig".to_owned(), thinking);
        }
        body["generationConfig"] = Value::Object(generation);
        apply_extra_body(&mut body, &self.extra_body);
        body
    }

    pub fn summary_body(&self, wire: &[Value]) -> io::Result<Value> {
        let (system, history) = super::summary_history(&tool_history_as_text(wire))?;
        let contents = build_gemini_contents(&history, system.as_deref(), &self.model);
        let mut body = json!({
            "contents": contents,
            "generationConfig": {
                "maxOutputTokens": self
                    .output_tokens_cap
                    .unwrap_or(GEMINI_DEFAULT_MAX_OUTPUT_TOKENS)
            },
        });
        if let Some(system) = system.filter(|text| !text.trim().is_empty()) {
            body["systemInstruction"] = json!({"parts": [{"text": system}]});
        }
        apply_extra_body(&mut body, &self.extra_body);
        Ok(body)
    }

    async fn send_json(
        &self,
        url: &Url,
        body: &Value,
    ) -> Result<(reqwest::StatusCode, Vec<u8>), AdapterError> {
        let request = self.client.post(url.clone()).json(body);
        let request = self.authorize(request)?;
        let response = request.send().await.map_err(transport_failure)?;
        let status = response.status();
        if !status.is_success() {
            return Err(response_failure(response).await);
        }
        let bytes = read_response(response).await?;
        Ok((status, bytes))
    }

    pub async fn summarize(
        &self,
        route: SummaryRoute,
        wire: &[Value],
    ) -> Result<(String, Option<TokenUsage>), AdapterError> {
        let mut body = self.summary_body(wire)?;
        let model = self.summary_model_name(route).to_owned();
        if let Value::Object(map) = &mut body {
            map.insert("__model".to_owned(), json!(model));
        }
        let model = body
            .get("__model")
            .and_then(Value::as_str)
            .unwrap_or(&self.model)
            .to_owned();
        if let Some(map) = body.as_object_mut() {
            map.remove("__model");
        }
        record_request_trace(
            &self.request_trace,
            "gemini_native",
            self.provider.clone(),
            &self.model,
            &self.base_url,
            &body,
        );
        let url = self.endpoint_url(&model)?;
        let (_, bytes) = self.send_json(&url, &body).await?;
        let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| {
            super::summary_failure(FailureKind::InvalidJson, "invalid model response", None)
        })?;
        if let Some(block) = prompt_block_reason(&parsed) {
            return Err(super::summary_failure(FailureKind::Refusal, &block, None));
        }
        let (text, usage, finish) = parse_gemini_response(&parsed)?;
        if matches!(finish.as_str(), "MAX_TOKENS" | "CONTINUATION") {
            return Err(super::summary_failure(
                FailureKind::Truncated,
                super::TRUNCATED_SUMMARY,
                Some(usage),
            ));
        }
        if text.trim().is_empty() {
            return Err(super::summary_failure(
                FailureKind::Empty,
                "summary response was empty",
                Some(usage),
            ));
        }
        Ok((text, Some(usage)))
    }

    pub async fn complete(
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
        let body = self.request_body(history, &self.model, max_tokens);
        record_request_trace(
            &self.request_trace,
            "gemini_native",
            self.provider.clone(),
            &self.model,
            &self.base_url,
            &body,
        );
        let url = self.endpoint_url(&self.model)?;
        let request = self.client.post(url).json(&body);
        let request = self.authorize(request)?;
        let response = request.send().await.map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            return Err(response_failure(response).await);
        }
        if self.stream {
            return read_stream(response, output, tools_enabled).await;
        }
        let bytes = read_response(response).await?;
        let parsed: Value = serde_json::from_slice(&bytes)
            .map_err(|_| io::Error::other("invalid model response"))?;
        if let Some(block) = prompt_block_reason(&parsed) {
            return Ok(Attempt::Refused(block));
        }
        let (text, usage, finish) = parse_gemini_response(&parsed)?;
        let calls = parse_gemini_calls(&parsed)?;
        let reasoning = parse_gemini_reasoning(&parsed);
        output.report_usage(usage).await.map_err(io::Error::other)?;
        attempt_from_parts(text, calls, reasoning, &finish, tools_enabled, false)
    }
}

fn attempt_from_parts(
    text: String,
    calls: Vec<ToolCall>,
    reasoning: Vec<Value>,
    finish: &str,
    tools_enabled: bool,
    streamed: bool,
) -> Result<Attempt, AdapterError> {
    let finish_upper = finish.to_ascii_uppercase();
    if matches!(finish_upper.as_str(), "MAX_TOKENS" | "CONTINUATION")
        && (calls.is_empty() || tools_enabled)
    {
        return Ok(Attempt::Truncated {
            text,
            has_call: !calls.is_empty(),
        });
    }
    if matches!(
        finish_upper.as_str(),
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT"
    ) && calls.is_empty()
    {
        return Ok(Attempt::Refused(text));
    }
    if !calls.is_empty() {
        if !tools_enabled {
            return Err(io::Error::other("unsupported model tool call").into());
        }
        let content = (!streamed && !text.trim().is_empty()).then_some(text);
        return Ok(Attempt::Reply(ModelReply::ToolCalls {
            reasoning,
            calls,
            content,
        }));
    }
    if strip_think_blocks(&text).trim().is_empty() {
        return Ok(Attempt::Blank {
            thinking: !reasoning.is_empty(),
            inline: !text.trim().is_empty(),
        });
    }
    Ok(Attempt::Reply(ModelReply::Text {
        reasoning,
        chunks: if streamed { Vec::new() } else { vec![text] },
    }))
}

fn prompt_block_reason(payload: &Value) -> Option<String> {
    let feedback = payload.get("promptFeedback")?;
    let reason = feedback.get("blockReason").and_then(Value::as_str)?;
    if reason.is_empty() {
        return None;
    }
    let message = feedback
        .get("blockReasonMessage")
        .and_then(Value::as_str)
        .filter(|message| !message.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Gemini blocked this prompt (blockReason={reason})"));
    Some(message)
}

fn parse_gemini_usage(usage: Option<&Value>) -> TokenUsage {
    let Some(usage) = usage else {
        return TokenUsage::default();
    };
    let count = |key: &str| {
        usage
            .get(key)
            .and_then(Value::as_u64)
            .or_else(|| {
                usage
                    .get(key)
                    .and_then(Value::as_f64)
                    .map(|v| v.max(0.0) as u64)
            })
            .unwrap_or(0)
    };
    let cached = count("cachedContentTokenCount");
    let thoughts = count("thoughtsTokenCount");
    let prompt = count("promptTokenCount");
    TokenUsage {
        input_tokens: prompt.saturating_sub(cached),
        output_tokens: count("candidatesTokenCount").saturating_add(thoughts),
        cache_read_tokens: cached,
        cache_write_tokens: 0,
        reasoning_tokens: thoughts,
        cache_write_1h_tokens: 0,
        ..TokenUsage::default()
    }
}

fn parse_gemini_response(payload: &Value) -> Result<(String, TokenUsage, String), AdapterError> {
    if let Some(error) = payload.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Gemini returned an error payload");
        return Err(io::Error::other(format!("Gemini error: {message}")).into());
    }
    let candidates = payload
        .get("candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let candidate = candidates.first().cloned().unwrap_or(Value::Null);
    let finish = candidate
        .get("finishReason")
        .and_then(Value::as_str)
        .unwrap_or("STOP")
        .to_owned();
    let mut text = String::new();
    for part in candidate["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(value) = part.get("text").and_then(Value::as_str)
            && part.get("thought").and_then(Value::as_bool) != Some(true)
        {
            text.push_str(value);
        }
    }
    let usage = parse_gemini_usage(payload.get("usageMetadata"));
    Ok((text, usage, finish))
}

fn extract_thought_signature(part: &Value) -> Option<String> {
    part.get("thoughtSignature")
        .or_else(|| part.get("thought_signature"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|signature| !signature.is_empty())
        .map(str::to_owned)
}

fn parse_gemini_reasoning(payload: &Value) -> Vec<Value> {
    let mut reasoning = Vec::new();
    let candidates = payload
        .get("candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some(candidate) = candidates.first() else {
        return reasoning;
    };
    for part in candidate["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(text) = part.get("text").and_then(Value::as_str)
            && part.get("thought").and_then(Value::as_bool) == Some(true)
            && !text.is_empty()
        {
            reasoning.push(json!({"type": "thinking", "thinking": text}));
        }
        if let Some(signature) = extract_thought_signature(part) {
            if part.get("functionCall").is_some() {
                if let Some(name) = part["functionCall"].get("name").and_then(Value::as_str) {
                    reasoning.push(json!({
                        "type": "google_tool_signature",
                        "name": name,
                        "thought_signature": signature,
                    }));
                }
            } else {
                reasoning.push(json!({
                    "type": "google_thought_signature",
                    "thought_signature": signature,
                }));
            }
        }
    }
    reasoning
}

fn parse_gemini_calls(payload: &Value) -> Result<Vec<ToolCall>, AdapterError> {
    let mut calls = Vec::new();
    let candidates = payload
        .get("candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some(candidate) = candidates.first() else {
        return Ok(calls);
    };
    let mut index = 0usize;
    for part in candidate["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if part.get("text").is_some() {
            continue;
        }
        let Some(function_call) = part.get("functionCall") else {
            continue;
        };
        let name = function_call
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if name.is_empty() {
            return Err(io::Error::other("model returned an incomplete tool call").into());
        }
        let id = function_call
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("call_{}", uuid_like(index)));
        let arguments = function_call
            .get("args")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let arguments = if arguments.is_object() {
            arguments
        } else {
            json!({"value": arguments})
        };
        calls.push(ToolCall {
            id,
            name,
            arguments,
        });
        index += 1;
    }
    Ok(calls)
}

fn uuid_like(seed: usize) -> String {
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("{}{}", &random[..8], seed)
}

async fn read_stream(
    response: reqwest::Response,
    output: &mut TextOutput<'_>,
    tools_enabled: bool,
) -> Result<Attempt, AdapterError> {
    let mut events = Box::pin(response_events(response));
    let mut text = String::new();
    let mut reasoning: Vec<Value> = Vec::new();
    let mut calls: Vec<ToolCall> = Vec::new();
    let mut call_last_args: BTreeMap<usize, String> = BTreeMap::new();
    let mut call_by_id: BTreeMap<String, usize> = BTreeMap::new();
    let mut finish = String::from("STOP");
    let mut usage: Option<Value> = None;
    while let Some(event) = events.next().await {
        let event = event?;
        if event.data.trim() == "[DONE]" {
            break;
        }
        if event.data.trim().is_empty() {
            continue;
        }
        let payload: Value = serde_json::from_str(&event.data)
            .map_err(|_| io::Error::other("invalid Gemini stream frame"))?;
        if let Some(error) = payload.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Gemini returned an error payload");
            return Err(io::Error::other(format!("Gemini stream error: {message}")).into());
        }
        if let Some(block) = prompt_block_reason(&payload) {
            return Ok(Attempt::Refused(block));
        }
        if let Some(usage_meta) = payload.get("usageMetadata") {
            usage = Some(usage_meta.clone());
        }
        let candidates = payload
            .get("candidates")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let Some(candidate) = candidates.first() else {
            continue;
        };
        if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
            finish = reason.to_owned();
        }
        for part in candidate["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(value) = part.get("text").and_then(Value::as_str) {
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    if !value.is_empty() {
                        reasoning.push(json!({"type": "thinking", "thinking": value}));
                    }
                } else if !value.is_empty() {
                    text.push_str(value);
                    output.push(value.to_owned()).await?;
                }
            }
            if let Some(signature) = extract_thought_signature(part) {
                if let Some(function_call) = part.get("functionCall") {
                    if let Some(name) = function_call.get("name").and_then(Value::as_str) {
                        reasoning.push(json!({
                            "type": "google_tool_signature",
                            "name": name,
                            "thought_signature": signature,
                        }));
                    }
                } else {
                    reasoning.push(json!({
                        "type": "google_thought_signature",
                        "thought_signature": signature,
                    }));
                }
            }
            let Some(function_call) = part.get("functionCall") else {
                continue;
            };
            let name = function_call
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            if name.is_empty() {
                return Err(io::Error::other("model returned an incomplete tool call").into());
            }
            let provider_id = function_call
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let arguments = function_call
                .get("args")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let arguments = if arguments.is_object() {
                arguments
            } else {
                json!({"value": arguments})
            };
            let args_text = arguments.to_string();
            let slot = if let Some(id) = &provider_id {
                call_by_id.get(id).copied()
            } else {
                calls
                    .iter()
                    .enumerate()
                    .find(|(index, call)| {
                        call.name == name
                            && call_last_args
                                .get(index)
                                .is_some_and(|last| args_text.starts_with(last))
                    })
                    .map(|(index, _)| index)
            };
            if let Some(index) = slot {
                calls[index].name = name;
                calls[index].arguments = arguments;
                call_last_args.insert(index, args_text);
            } else {
                let id = provider_id.unwrap_or_else(|| format!("call_{}", uuid_like(calls.len())));
                let index = calls.len();
                if let Some(provider_id) = function_call
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    call_by_id.insert(provider_id.to_owned(), index);
                }
                call_last_args.insert(index, args_text);
                calls.push(ToolCall {
                    id,
                    name,
                    arguments,
                });
            }
        }
    }
    let usage = parse_gemini_usage(usage.as_ref());
    output.report_usage(usage).await.map_err(io::Error::other)?;
    if !calls.is_empty() && !tools_enabled {
        return Err(io::Error::other("unsupported streamed tool call").into());
    }
    attempt_from_parts(text, calls, reasoning, &finish, tools_enabled, true)
}

// ── OpenAI-shaped history → Gemini contents ─────────────────────────────────

fn gemini_version(model: &str) -> (u64, u64) {
    let bare = bare_gemini_model_id(model).to_ascii_lowercase();
    let Some(rest) = bare.strip_prefix("gemini-") else {
        return (0, 0);
    };
    let mut parts = rest.splitn(2, ['-', '.']);
    let major = parts
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let minor = parts
        .next()
        .and_then(|value| {
            value
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(0);
    (major, minor)
}

fn requires_tool_call_ids(model: &str) -> bool {
    gemini_version(model) >= (3, 0)
}

fn uses_thinking_level(model: &str) -> bool {
    let bare = bare_gemini_model_id(model).to_ascii_lowercase();
    (bare.starts_with("gemini-") && bare.ends_with("-latest")) || gemini_version(model) >= (3, 0)
}

fn gemini_thinking_requests_headroom(thinking_config: &Value) -> bool {
    let Some(object) = thinking_config.as_object() else {
        return false;
    };
    if object.get("includeThoughts").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    let budget_disabled = object
        .get("thinkingBudget")
        .and_then(Value::as_i64)
        .is_some_and(|budget| budget <= 0)
        && !object.contains_key("thinkingLevel");
    !object.is_empty() && !budget_disabled
}

fn gemini_thinking_config(model: &str, reasoning: Option<&ReasoningConfig>) -> Option<Value> {
    let reasoning = reasoning?;
    let bare = bare_gemini_model_id(model).to_ascii_lowercase();
    if !bare.starts_with("gemini") {
        return None;
    }
    let (disabled, effort) = match reasoning {
        ReasoningConfig::Disabled => (true, String::new()),
        ReasoningConfig::Effort(level) => {
            let lower = level.trim().to_ascii_lowercase();
            (lower == "none", lower)
        }
    };
    if bare.starts_with("gemini-4") {
        if disabled {
            return Some(json!({"includeThoughts": false, "thinkingLevel": "low"}));
        }
        let level = match effort.as_str() {
            "minimal" | "low" => "low",
            "medium" => "medium",
            "high" | "xhigh" | "max" | "ultra" => {
                if bare.contains("argon") || bare.contains("carbon") {
                    "high"
                } else {
                    "xhigh"
                }
            }
            _ => "medium",
        };
        return Some(json!({"includeThoughts": true, "thinkingLevel": level}));
    }
    if disabled {
        let mut config = json!({"includeThoughts": false});
        if bare.starts_with("gemini-2.5-") {
            config["thinkingBudget"] = json!(0);
        } else if uses_thinking_level(&bare) {
            config["thinkingLevel"] = json!("low");
        }
        return Some(config);
    }
    if bare.starts_with("gemini-2.5-") {
        return Some(json!({"includeThoughts": true}));
    }
    if uses_thinking_level(&bare) {
        let level = match effort.as_str() {
            "minimal" | "low" => "low",
            "high" | "xhigh" | "max" | "ultra" => "high",
            _ => {
                if bare.contains("pro") {
                    "low"
                } else {
                    "medium"
                }
            }
        };
        return Some(json!({"includeThoughts": true, "thinkingLevel": level}));
    }
    None
}

fn function_call_signature(reasoning: &[Value], name: &str) -> Option<String> {
    for item in reasoning {
        if item.get("type").and_then(Value::as_str) == Some("google_tool_signature")
            && item.get("name").and_then(Value::as_str) == Some(name)
            && let Some(signature) = item.get("thought_signature").and_then(Value::as_str)
        {
            return Some(signature.to_owned());
        }
    }
    None
}

fn text_signature(reasoning: &[Value]) -> Option<String> {
    reasoning
        .iter()
        .rev()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("google_thought_signature"))
        .and_then(|item| item.get("thought_signature").and_then(Value::as_str))
        .map(str::to_owned)
}

fn looks_like_json_schema(node: &Value) -> bool {
    match node {
        Value::Object(map) => map.iter().any(|(key, value)| {
            (key == "$ref" && value.as_str().is_some_and(|text| text.starts_with("#/")))
                || looks_like_json_schema(value)
        }),
        Value::Array(items) => items.iter().any(looks_like_json_schema),
        _ => false,
    }
}

fn function_response_part(
    tool_call_id: &str,
    name: &str,
    content: &str,
    include_id: bool,
) -> Value {
    let trimmed = content.trim();
    let parsed = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        serde_json::from_str::<Value>(trimmed).ok()
    } else {
        None
    };
    let structured = parsed
        .as_ref()
        .filter(|value| value.is_object() && !looks_like_json_schema(value))
        .cloned();
    let response = structured.unwrap_or_else(|| json!({"output": content}));
    let mut part = json!({
        "functionResponse": {
            "name": name,
            "response": response,
        }
    });
    if include_id {
        part["functionResponse"]["id"] = json!(tool_call_id);
    }
    part
}

fn merge_contents(contents: Vec<Value>) -> Vec<Value> {
    fn has_function_response(content: &Value) -> bool {
        content["parts"].as_array().is_some_and(|parts| {
            parts
                .iter()
                .any(|part| part.get("functionResponse").is_some())
        })
    }
    let mut merged: Vec<Value> = Vec::new();
    for content in contents {
        let mut same_role = merged
            .last()
            .is_some_and(|previous| previous["role"] == content["role"]);
        if same_role
            && content["role"] == "user"
            && has_function_response(merged.last().unwrap_or(&Value::Null))
                != has_function_response(&content)
        {
            same_role = false;
            merged.push(json!({
                "role": "model",
                "parts": [{"text": INTERRUPTED_PLACEHOLDER}]
            }));
        }
        if same_role {
            if let (Some(previous_parts), Some(parts)) = (
                merged
                    .last_mut()
                    .and_then(|previous| previous["parts"].as_array_mut()),
                content["parts"].as_array(),
            ) {
                previous_parts.extend(parts.clone());
            }
        } else {
            merged.push(content);
        }
    }
    merged
}

fn build_gemini_contents(
    history: &[Message],
    _system_prompt: Option<&str>,
    model: &str,
) -> Vec<Value> {
    let include_ids = requires_tool_call_ids(model);
    let mut contents: Vec<Value> = Vec::new();
    let mut tool_names: BTreeMap<String, String> = BTreeMap::new();
    for message in history {
        match message {
            Message::User { content } => {
                contents.push(json!({
                    "role": "user",
                    "parts": [{"text": content}],
                }));
            }
            Message::Assistant { content, reasoning } => {
                let mut parts = Vec::new();
                if !content.is_empty() {
                    let mut part = json!({"text": content});
                    if let Some(signature) = text_signature(reasoning) {
                        part["thoughtSignature"] = json!(signature);
                    }
                    parts.push(part);
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "model", "parts": parts}));
                }
            }
            Message::AssistantToolCalls {
                calls,
                content,
                reasoning,
            } => {
                let mut parts = Vec::new();
                if let Some(content) = content.as_deref().filter(|text| !text.is_empty()) {
                    let mut part = json!({"text": content});
                    if let Some(signature) = text_signature(reasoning) {
                        part["thoughtSignature"] = json!(signature);
                    }
                    parts.push(part);
                }
                for call in calls {
                    tool_names.insert(call.id.clone(), call.name.clone());
                    let mut function_call = json!({
                        "name": call.name,
                        "args": call.arguments,
                    });
                    if include_ids {
                        function_call["id"] = json!(call.id);
                    }
                    let signature = function_call_signature(reasoning, &call.name)
                        .unwrap_or_else(|| SKIP_SIGNATURE.to_owned());
                    parts.push(json!({
                        "functionCall": function_call,
                        "thoughtSignature": signature,
                    }));
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "model", "parts": parts}));
                }
            }
            Message::Tool {
                tool_call_id,
                content,
                ..
            } => {
                let name = tool_names
                    .get(tool_call_id)
                    .cloned()
                    .unwrap_or_else(|| tool_call_id.clone());
                let part = function_response_part(tool_call_id, &name, content, include_ids);
                contents.push(json!({"role": "user", "parts": [part]}));
            }
        }
    }
    merge_contents(contents)
}

fn tool_history_as_text(wire: &[Value]) -> Vec<Value> {
    wire.iter()
        .map(|message| {
            let text = message["content"].as_str().unwrap_or_default();
            match message["role"].as_str() {
                Some("tool") => {
                    let id = message["tool_call_id"].as_str().unwrap_or_default();
                    json!({"role": "assistant", "content": format!("[Tool result {id}]: {text}")})
                }
                Some("assistant")
                    if message["tool_calls"]
                        .as_array()
                        .is_some_and(|calls| !calls.is_empty()) =>
                {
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
                    let prefix = if text.is_empty() {
                        String::new()
                    } else {
                        format!("{text}\n")
                    };
                    json!({"role": "assistant", "content": format!("{prefix}[Tool calls:\n{}\n]", calls.join("\n"))})
                }
                _ => message.clone(),
            }
        })
        .collect()
}

// ── Tool schema translation ─────────────────────────────────────────────────

const ALLOWED_SCHEMA_KEYS: &[&str] = &[
    "type",
    "format",
    "title",
    "description",
    "nullable",
    "enum",
    "maxItems",
    "minItems",
    "properties",
    "required",
    "minProperties",
    "maxProperties",
    "minLength",
    "maxLength",
    "pattern",
    "example",
    "anyOf",
    "propertyOrdering",
    "default",
    "items",
    "minimum",
    "maximum",
];

fn sanitize_gemini_schema(schema: &Value) -> Value {
    let Some(object) = schema.as_object() else {
        return json!({});
    };
    let mut cleaned = serde_json::Map::new();
    for (key, value) in object {
        if !ALLOWED_SCHEMA_KEYS.contains(&key.as_str()) {
            continue;
        }
        let value = match key.as_str() {
            "properties" => match value.as_object() {
                Some(properties) => Value::Object(
                    properties
                        .iter()
                        .map(|(name, sub)| (name.clone(), sanitize_gemini_schema(sub)))
                        .collect(),
                ),
                None => continue,
            },
            "items" => sanitize_gemini_schema(value),
            "anyOf" => Value::Array(
                value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(sanitize_gemini_schema)
                    .collect(),
            ),
            _ => value.clone(),
        };
        cleaned.insert(key.clone(), value);
    }
    if let Some(types) = cleaned.get("type").and_then(Value::as_array).cloned() {
        cleaned.remove("type");
        let nullable = types.iter().any(|value| value.as_str() == Some("null"));
        let non_null: Vec<String> = types
            .iter()
            .filter_map(Value::as_str)
            .filter(|value| *value != "null")
            .map(str::to_owned)
            .collect();
        let structural_keys = [
            "items",
            "minItems",
            "maxItems",
            "properties",
            "required",
            "minProperties",
            "maxProperties",
            "propertyOrdering",
        ];
        let structural: Vec<(String, Value)> = structural_keys
            .iter()
            .filter_map(|key| {
                cleaned
                    .get(*key)
                    .cloned()
                    .map(|value| ((*key).to_owned(), value))
            })
            .collect();
        for key in structural_keys {
            cleaned.remove(key);
        }
        let branch_constraints = cleaned.get("anyOf").cloned();
        let allowed_for = |kind: &str, key: &str| match kind {
            "array" => matches!(key, "items" | "minItems" | "maxItems"),
            "object" => matches!(
                key,
                "properties" | "required" | "minProperties" | "maxProperties" | "propertyOrdering"
            ),
            _ => false,
        };
        if non_null.len() == 1 {
            let kind = &non_null[0];
            cleaned.insert("type".to_owned(), json!(kind));
            for (key, value) in &structural {
                if allowed_for(kind, key) {
                    cleaned.insert(key.clone(), value.clone());
                }
            }
        } else if !non_null.is_empty() {
            let branches: Vec<Value> = non_null
                .iter()
                .map(|kind| {
                    let mut branch = serde_json::Map::new();
                    branch.insert("type".to_owned(), json!(kind));
                    for (key, value) in &structural {
                        if allowed_for(kind, key) {
                            branch.insert(key.clone(), value.clone());
                        }
                    }
                    if let Some(constraints) = &branch_constraints {
                        branch.insert("anyOf".to_owned(), constraints.clone());
                    }
                    sanitize_gemini_schema(&Value::Object(branch))
                })
                .collect();
            cleaned.insert("anyOf".to_owned(), Value::Array(branches));
        } else if nullable {
            cleaned.insert("type".to_owned(), json!("null"));
        }
        if nullable && !non_null.is_empty() {
            cleaned.insert("nullable".to_owned(), json!(true));
        }
    }
    if let Some(enum_values) = cleaned.get("enum").and_then(Value::as_array).cloned() {
        let stringify = cleaned
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| matches!(kind, "integer" | "number" | "boolean"))
            || enum_values.iter().any(|value| !value.is_string());
        if stringify {
            let mut values: Vec<Value> = Vec::new();
            for value in enum_values {
                let converted = match value {
                    Value::Bool(value) => Some(Value::String(
                        if value { "true" } else { "false" }.to_owned(),
                    )),
                    Value::Number(number) => Some(Value::String(number.to_string())),
                    Value::String(text) => Some(Value::String(text)),
                    _ => None,
                };
                if let Some(converted) = converted
                    && !values.contains(&converted)
                {
                    values.push(converted);
                }
            }
            if values.is_empty() {
                cleaned.remove("enum");
            } else {
                cleaned.insert("enum".to_owned(), Value::Array(values));
            }
        }
    }
    if let Some(required) = cleaned.get("required").and_then(Value::as_array).cloned() {
        let property_names: Vec<&str> = cleaned
            .get("properties")
            .and_then(Value::as_object)
            .map(|properties| properties.keys().map(String::as_str).collect())
            .unwrap_or_default();
        let valid: Vec<Value> = required
            .into_iter()
            .filter(|value| {
                value
                    .as_str()
                    .is_some_and(|name| property_names.contains(&name))
            })
            .collect();
        if valid.is_empty() {
            cleaned.remove("required");
        } else {
            cleaned.insert("required".to_owned(), Value::Array(valid));
        }
    }
    Value::Object(cleaned)
}

fn resolve_json_pointer<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let rest = reference.strip_prefix("#/")?;
    let mut node = root;
    for raw in rest.split('/') {
        let part = raw.replace("~1", "/").replace("~0", "~");
        node = node.get(part)?;
    }
    Some(node)
}

fn inline_json_refs(
    node: &Value,
    root: &Value,
    budget: &mut usize,
    stack: &[String],
) -> Result<Value, ()> {
    match node {
        Value::Array(items) => Ok(Value::Array(
            items
                .iter()
                .map(|item| inline_json_refs(item, root, budget, stack))
                .collect::<Result<_, _>>()?,
        )),
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str)
                && reference.starts_with("#/")
            {
                if stack.iter().any(|seen| seen == reference) || *budget == 0 {
                    return Err(());
                }
                let target = resolve_json_pointer(root, reference).ok_or(())?;
                *budget -= 1;
                let mut next_stack = stack.to_vec();
                next_stack.push(reference.to_owned());
                let mut inlined = inline_json_refs(target, root, budget, &next_stack)?;
                if let (Some(target_map), Some(current_map)) = (inlined.as_object_mut(), Some(map))
                {
                    for (key, value) in current_map {
                        if key != "$ref" {
                            target_map
                                .insert(key.clone(), inline_json_refs(value, root, budget, stack)?);
                        }
                    }
                }
                return Ok(inlined);
            }
            let mut out = serde_json::Map::new();
            for (key, value) in map {
                out.insert(key.clone(), inline_json_refs(value, root, budget, stack)?);
            }
            Ok(Value::Object(out))
        }
        _ => Ok(node.clone()),
    }
}

fn prepare_gemini_tool_parameters(parameters: &Value) -> Value {
    let Some(object) = parameters.as_object() else {
        return json!({"type": "object", "properties": {}});
    };
    if object.is_empty() {
        return json!({"type": "object", "properties": {}});
    }
    let mut schema = parameters.clone();
    if let Some(map) = schema.as_object_mut() {
        map.remove("$schema");
    }
    let mut budget = 256usize;
    if let Ok(inlined) = inline_json_refs(&schema, &schema, &mut budget, &[]) {
        schema = inlined;
        if let Some(map) = schema.as_object_mut() {
            map.remove("$defs");
            map.remove("definitions");
            if map.is_empty() {
                return json!({"type": "object", "properties": {}});
            }
            if map.get("type").and_then(Value::as_str) == Some("object")
                && !map.contains_key("properties")
            {
                map.insert("properties".to_owned(), json!({}));
            }
        }
    }
    schema
}

fn function_declaration(tool: &Value, json_schema: bool) -> Option<Value> {
    let function = tool.get("function")?.as_object()?;
    let name = function.get("name")?.as_str()?.trim();
    if name.is_empty() {
        return None;
    }
    let mut declaration = serde_json::Map::new();
    declaration.insert("name".to_owned(), json!(name));
    if let Some(description) = function
        .get("description")
        .and_then(Value::as_str)
        .filter(|description| !description.is_empty())
    {
        declaration.insert("description".to_owned(), json!(description));
    }
    if let Some(parameters) = function.get("parameters").filter(|value| value.is_object()) {
        if json_schema {
            declaration.insert(
                "parametersJsonSchema".to_owned(),
                prepare_gemini_tool_parameters(parameters),
            );
        } else {
            declaration.insert("parameters".to_owned(), sanitize_gemini_schema(parameters));
        }
    }
    Some(Value::Object(declaration))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking_headroom_only_applies_when_thoughts_consume_output_tokens() {
        assert!(gemini_thinking_requests_headroom(
            &json!({"includeThoughts": true, "thinkingLevel": "high"})
        ));
        // Hidden thoughts / a zero budget never balloon a small caller cap.
        assert!(!gemini_thinking_requests_headroom(
            &json!({"includeThoughts": false, "thinkingLevel": "low"})
        ));
        assert!(!gemini_thinking_requests_headroom(
            &json!({"includeThoughts": false, "thinkingBudget": 0})
        ));
        // Gemini 4 still carries a low level with hidden thoughts; includeThoughts false wins.
        assert!(!gemini_thinking_requests_headroom(
            &json!({"includeThoughts": false, "thinkingLevel": "low"})
        ));
    }
}
