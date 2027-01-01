//! Native AWS Bedrock Converse / ConverseStream adapter.
//!
//! Speaks the Bedrock Runtime REST API directly (`POST /model/{modelId}/converse` and
//! `/converse-stream`), signs requests with AWS Signature Version 4 (or sends a Bedrock API-key
//! bearer), and decodes the binary `application/vnd.amazon.eventstream` stream into the shared
//! runtime message/tool-call contracts. Credentials and region resolve from the route key,
//! `NativeConfig`, and the standard `AWS_*` environment / `~/.aws` profile files.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use hermes_config::credentials;
use hermes_config::model::{NativeConfig, ReasoningConfig};
use hermes_contracts::{Message, ModelReply, TokenUsage, ToolCall};
use hermes_runtime::compaction::FailureKind;
use hermes_runtime::{AdapterError, SummaryRoute, TextOutput};
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};

use super::reasoning_replay;

mod cache_point;
use super::truncation::{Attempt, Recovery, Step, strip_think_blocks};
use super::{
    apply_extra_body, merge_headers, model_endpoint, read_response, record_request_trace,
    response_failure, transport_failure,
};
use crate::key_cmd::CommandTokenSource;
use crate::native::{
    AwsAuth, canonical_query, canonical_uri, collapse_whitespace, hex_bytes, hex_sha256,
    hmac_sha256, resolve_aws_auth, signing_key, uri_encode,
};
use crate::tls::TlsConfig;

const EMPTY_TEXT: &str = "(empty)";
const DEFAULT_MAX_TOKENS: u32 = 4096;

/// Clear the process-wide Bedrock cachePoint rejection verdicts (tests / profile switches).
pub fn reset_bedrock_cache_point_rejections() {
    cache_point::reset_rejections();
}

pub struct Bedrock {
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

impl Bedrock {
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
        let trimmed = base_url.trim().trim_end_matches('/');
        ensure!(!trimmed.is_empty(), "Bedrock requires a base URL");
        let (client, _) = model_endpoint(trimmed)?;
        let key = credentials::get("AWS_BEARER_TOKEN_BEDROCK")
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty());
        Ok(Self {
            client,
            base_url: trimmed.to_owned(),
            model,
            provider: None,
            key,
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
        let endpoint = Url::parse(&self.base_url).context("invalid Bedrock base URL")?;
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

    fn converse_url(&self, model: &str) -> Result<Url, AdapterError> {
        let encoded = uri_encode(model, true);
        let action = if self.stream {
            "converse-stream"
        } else {
            "converse"
        };
        let raw = format!(
            "{}/model/{encoded}/{action}",
            self.base_url.trim_end_matches('/')
        );
        Url::parse(&raw)
            .map_err(|error| io::Error::other(format!("invalid Bedrock endpoint: {error}")).into())
    }

    fn sentinel_key(key: Option<&str>) -> bool {
        key.is_none_or(|key| matches!(key.trim(), "" | "aws-sdk" | "no-key-required"))
    }

    fn authorize_request(
        &self,
        request: RequestBuilder,
        url: &Url,
        body: &[u8],
        key: Option<String>,
    ) -> Result<RequestBuilder, AdapterError> {
        let auth = resolve_aws_auth(&self.native, key.as_deref(), &self.base_url)
            .map_err(io::Error::other)?;
        match auth {
            AwsAuth::Bearer(token) => Ok(request.bearer_auth(token)),
            AwsAuth::SigV4 {
                access_key,
                secret_key,
                session_token,
                region,
            } => {
                let timestamp = chrono::Utc::now();
                let amz_date = timestamp.format("%Y%m%dT%H%M%SZ").to_string();
                let date = timestamp.format("%Y%m%d").to_string();
                let canonical_host = match url.port() {
                    Some(port) => format!("{}:{port}", url.host_str().unwrap_or_default()),
                    None => url.host_str().unwrap_or_default().to_owned(),
                };
                let mut signed = vec![
                    ("content-type".to_owned(), "application/json".to_owned()),
                    ("host".to_owned(), canonical_host.clone()),
                    ("x-amz-date".to_owned(), amz_date.clone()),
                ];
                if let Some(token) = &session_token {
                    signed.push(("x-amz-security-token".to_owned(), token.clone()));
                }
                for (name, value) in &self.headers {
                    let lower = name.trim().to_ascii_lowercase();
                    if lower == "authorization" || lower == "host" || lower == "content-type" {
                        continue;
                    }
                    if let Some((_, existing)) = signed.iter_mut().find(|(key, _)| *key == lower) {
                        *existing = value.trim().to_owned();
                    } else {
                        signed.push((lower, value.trim().to_owned()));
                    }
                }
                signed.sort_by(|a, b| a.0.cmp(&b.0));
                signed.dedup_by(|a, b| a.0 == b.0);
                let canonical_headers: String = signed
                    .iter()
                    .map(|(name, value)| format!("{name}:{}\n", collapse_whitespace(value)))
                    .collect();
                let signed_headers = signed
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>()
                    .join(";");
                let canonical_uri = canonical_uri(url);
                let canonical_query = canonical_query(url);
                let payload_hash = hex_sha256(body);
                let canonical_request = format!(
                    "POST\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
                );
                let scope = format!("{date}/{region}/bedrock/aws4_request");
                let string_to_sign = format!(
                    "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
                    hex_sha256(canonical_request.as_bytes())
                );
                let signing_key = signing_key(&secret_key, &date, &region, "bedrock");
                let signature = hex_bytes(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));
                let authorization = format!(
                    "AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={signature}"
                );
                let mut request = request
                    .header("content-type", "application/json")
                    .header("host", canonical_host)
                    .header("x-amz-date", amz_date)
                    .header("authorization", authorization);
                if let Some(token) = session_token {
                    request = request.header("x-amz-security-token", token);
                }
                Ok(request)
            }
        }
    }

    fn request_body(&self, history: &[Message], max_tokens: Option<u32>) -> io::Result<Value> {
        let tools_enabled = !self.tools.is_empty();
        let (system, messages) = convert_messages(
            history,
            self.system_prompt.as_deref(),
            tools_enabled,
            Some(&self.model),
        )?;
        let mut body = json!({"messages": messages});
        if let Some(system) = system {
            body["system"] = system;
        }
        if tools_enabled {
            let tools: Vec<Value> = self
                .tools
                .iter()
                .filter_map(|tool| {
                    let function = &tool["function"];
                    let name = function["name"].as_str()?.trim();
                    if name.is_empty() {
                        return None;
                    }
                    let parameters = function
                        .get("parameters")
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                    Some(json!({
                        "toolSpec": {
                            "name": name,
                            "description": function["description"].as_str().unwrap_or(""),
                            "inputSchema": {"json": parameters},
                        }
                    }))
                })
                .collect();
            if !tools.is_empty() {
                body["toolConfig"] = json!({"tools": tools});
            }
        }
        let mut max_tokens = max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
        let mut temperature = None;
        let lower_model = self.model.to_ascii_lowercase();
        if self.reasoning.is_some() && lower_model.contains("claude") {
            let (fields, boosted, temp) = super::anthropic::bedrock_thinking_fields(
                self.reasoning.as_ref(),
                &self.model,
                Some(max_tokens),
            );
            if let Some(cap) = boosted {
                max_tokens = cap;
            }
            temperature = temp;
            if fields.as_object().is_some_and(|fields| !fields.is_empty()) {
                body["additionalModelRequestFields"] = fields;
            }
        } else if self.reasoning.is_some()
            && lower_model.contains("amazon.nova-2-lite")
            && !matches!(self.reasoning, Some(ReasoningConfig::Disabled))
        {
            let effort = match &self.reasoning {
                Some(ReasoningConfig::Effort(level)) => match level.to_ascii_lowercase().as_str() {
                    "minimal" | "low" => "low",
                    "medium" => "medium",
                    _ => "high",
                },
                _ => "medium",
            };
            body["additionalModelRequestFields"] = json!({
                "reasoningConfig": {"type": "enabled", "maxReasoningEffort": effort}
            });
            if effort == "high" {
                // Nova 2 rejects maxTokens/temperature/topP at the high effort.
                max_tokens = 0;
            }
        }
        let mut inference = serde_json::Map::new();
        if max_tokens > 0 {
            inference.insert("maxTokens".to_owned(), json!(max_tokens));
        }
        if let Some(temp) = temperature {
            inference.insert("temperature".to_owned(), json!(temp));
        }
        body["inferenceConfig"] = Value::Object(inference);
        if self.native.has_guardrail() {
            let mut guardrail = serde_json::Map::new();
            guardrail.insert(
                "guardrailIdentifier".to_owned(),
                json!(&self.native.guardrail_identifier),
            );
            guardrail.insert(
                "guardrailVersion".to_owned(),
                json!(&self.native.guardrail_version),
            );
            if let Some(mode) = &self.native.guardrail_stream_processing_mode {
                guardrail.insert("streamProcessingMode".to_owned(), json!(mode));
            }
            if let Some(trace) = &self.native.guardrail_trace {
                guardrail.insert("trace".to_owned(), json!(trace));
            }
            body["guardrailConfig"] = Value::Object(guardrail);
        }
        cache_point::apply_prompt_cache_points(&mut body, &self.model);
        apply_extra_body(&mut body, &self.extra_body);
        Ok(body)
    }

    pub fn summary_body(&self, wire: &[Value]) -> io::Result<Value> {
        let (system, history) = super::summary_history(&tool_history_as_text(wire))?;
        let (system_blocks, messages) =
            convert_messages(&history, system.as_deref(), false, Some(&self.model))?;
        let mut body = json!({
            "messages": messages,
            "inferenceConfig": {
                "maxTokens": self.output_tokens_cap.unwrap_or(DEFAULT_MAX_TOKENS)
            },
        });
        if let Some(system) = system_blocks {
            body["system"] = system;
        }
        apply_extra_body(&mut body, &self.extra_body);
        Ok(body)
    }

    pub async fn summarize(
        &self,
        route: SummaryRoute,
        wire: &[Value],
    ) -> Result<(String, Option<TokenUsage>), AdapterError> {
        let body = self.summary_body(wire)?;
        let model = self.summary_model_name(route);
        record_request_trace(
            &self.request_trace,
            "bedrock_converse",
            self.provider.clone(),
            &self.model,
            &self.base_url,
            &body,
        );
        let url = self.converse_url(model)?;
        let bytes = serde_json::to_vec(&body)
            .map_err(|_| io::Error::other("invalid Bedrock request body"))?;
        let key = self.request_key()?;
        let mut retried_auth = false;
        let response = loop {
            let request = self.client.post(url.clone()).body(bytes.clone());
            let request = self.authorize_request(request, &url, &bytes, key.clone())?;
            let response = request.send().await.map_err(transport_failure)?;
            if response.status().as_u16() == 401
                && !retried_auth
                && Self::sentinel_key(key.as_deref())
            {
                retried_auth = true;
                crate::native::clear_aws_cache();
                continue;
            }
            break response;
        };
        if !response.status().is_success() {
            return Err(response_failure(response).await);
        }
        let raw = read_response(response).await?;
        let parsed: Value = serde_json::from_slice(&raw).map_err(|_| {
            super::summary_failure(FailureKind::InvalidJson, "invalid model response", None)
        })?;
        let (text, usage, stop) = parse_converse_response_value(&parsed, true)?;
        if stop.eq_ignore_ascii_case("max_tokens") {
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
        let mut body = self.request_body(history, max_tokens)?;
        let url = self.converse_url(&self.model)?;
        let key = self.request_key()?;
        let mut retried_redacted = false;
        let mut retried_cache_point = false;
        let mut retried_auth = false;
        loop {
            record_request_trace(
                &self.request_trace,
                "bedrock_converse",
                self.provider.clone(),
                &self.model,
                &self.base_url,
                &body,
            );
            let bytes = serde_json::to_vec(&body)
                .map_err(|_| io::Error::other("invalid Bedrock request body"))?;
            let request = self.client.post(url.clone()).body(bytes.clone());
            let request = self.authorize_request(request, &url, &bytes, key.clone())?;
            let response = request.send().await.map_err(reqwest::Error::without_url)?;
            if !response.status().is_success() {
                let (status, headers, raw) = super::read_error_response(response).await;
                if status.as_u16() == 401 && !retried_auth && Self::sentinel_key(key.as_deref()) {
                    retried_auth = true;
                    crate::native::clear_aws_cache();
                    continue;
                }
                if status.as_u16() == 400 {
                    let detail = String::from_utf8_lossy(&raw);
                    if !retried_cache_point
                        && cache_point::recover_from_rejection(&self.model, &detail, &mut body)
                    {
                        retried_cache_point = true;
                        continue;
                    }
                    if !retried_redacted
                        && is_redacted_reasoning_rejection(&detail)
                        && strip_redacted_reasoning(&mut body)
                    {
                        retried_redacted = true;
                        continue;
                    }
                }
                return Err(super::http_failure_with_body(status, headers, raw));
            }
            if self.stream {
                return read_stream(response, output, tools_enabled, &self.model).await;
            }
            let raw = read_response(response).await?;
            let parsed: Value = serde_json::from_slice(&raw)
                .map_err(|_| io::Error::other("invalid model response"))?;
            let (text, usage, stop) = parse_converse_response_value(&parsed, true)?;
            let calls = parse_converse_calls(&parsed)?;
            let reasoning = parse_converse_reasoning(&parsed, &self.model);
            let readable = hermes_contracts::reasoning::reasoning_text(&reasoning);
            if !readable.is_empty() {
                output.push_reasoning(readable).await?;
            }
            report_usage(output, usage).await?;
            return attempt_from_parts(text, calls, reasoning, &stop, tools_enabled, false);
        }
    }
}

async fn report_usage(output: &mut TextOutput<'_>, usage: TokenUsage) -> Result<(), AdapterError> {
    output.report_usage(usage).await.map_err(io::Error::other)?;
    Ok(())
}

fn attempt_from_parts(
    text: String,
    calls: Vec<ToolCall>,
    reasoning: Vec<Value>,
    stop: &str,
    tools_enabled: bool,
    streamed: bool,
) -> Result<Attempt, AdapterError> {
    let stop_lower = stop.to_ascii_lowercase();
    if stop_lower == "max_tokens" && (calls.is_empty() || tools_enabled) {
        return Ok(Attempt::Truncated {
            text,
            has_call: !calls.is_empty(),
        });
    }
    if matches!(
        stop_lower.as_str(),
        "content_filtered" | "guardrail_intervened"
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
    if matches!(
        stop_lower.as_str(),
        "end_turn" | "stop_sequence" | "tool_use"
    ) {
        if strip_think_blocks(&text).trim().is_empty() {
            return Ok(Attempt::Blank {
                thinking: !reasoning.is_empty(),
                inline: !text.trim().is_empty(),
            });
        }
        return Ok(Attempt::Reply(ModelReply::Text {
            reasoning,
            chunks: if streamed { Vec::new() } else { vec![text] },
        }));
    }
    Err(io::Error::other("model did not return a completed supported reply").into())
}

fn parse_converse_response_value(
    response: &Value,
    _finish: bool,
) -> Result<(String, TokenUsage, String), AdapterError> {
    let mut text_parts = Vec::new();
    for block in response["output"]["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(text) = block.get("text").and_then(Value::as_str) {
            text_parts.push(text.to_owned());
        }
    }
    let text = text_parts.join("\n");
    let usage = parse_converse_usage(response.get("usage"));
    let stop = response
        .get("stopReason")
        .and_then(Value::as_str)
        .unwrap_or("end_turn")
        .to_owned();
    Ok((text, usage, stop))
}

const CONVERSE_ISSUER_TYPE: &str = "bedrock.native_assistant";

/// Persisted carrier carrying signed/redacted thinking details and the issuer
/// model stamp (upstream `CONVERSE_ISSUER_TYPE`).
fn converse_reasoning_carrier(details: Vec<Value>, model: &str) -> Vec<Value> {
    if details.is_empty() {
        return Vec::new();
    }
    let joined = details
        .iter()
        .filter(|detail| detail["type"] == "thinking")
        .filter_map(|detail| detail.get("thinking").and_then(Value::as_str))
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut all = details;
    if !model.trim().is_empty() {
        all.push(json!({"type": CONVERSE_ISSUER_TYPE, "model": model}));
    }
    let mut carrier = json!({
        "type": reasoning_replay::IMPORTED_REASONING_TYPE,
        "reasoning_details": all,
    });
    if !joined.is_empty() {
        carrier["reasoning"] = json!(joined);
        carrier["reasoning_content"] = json!(joined);
    }
    vec![carrier]
}

fn parse_converse_reasoning(response: &Value, model: &str) -> Vec<Value> {
    let mut details = Vec::new();
    for block in response["output"]["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let Some(reasoning_content) = block.get("reasoningContent") else {
            continue;
        };
        let text = reasoning_content
            .get("reasoningText")
            .and_then(|reasoning_text| reasoning_text.get("text"))
            .and_then(Value::as_str)
            .or_else(|| reasoning_content.get("text").and_then(Value::as_str))
            .unwrap_or_default();
        let signature = reasoning_content
            .get("reasoningText")
            .and_then(|reasoning_text| reasoning_text.get("signature"))
            .and_then(Value::as_str)
            .or_else(|| reasoning_content.get("signature").and_then(Value::as_str));
        if !text.is_empty() {
            let mut item = json!({"type": "thinking", "thinking": text});
            if let Some(signature) = signature.filter(|signature| !signature.is_empty()) {
                item["signature"] = json!(signature);
            }
            details.push(item);
        }
        let redacted = reasoning_content
            .get("redactedContent")
            .or_else(|| reasoning_content.get("redactedContentBase64"))
            .and_then(Value::as_str)
            .filter(|data| !data.is_empty());
        if let Some(data) = redacted {
            details.push(json!({"type": "redacted_thinking", "data": data}));
        }
    }
    converse_reasoning_carrier(details, model)
}

fn parse_converse_calls(response: &Value) -> Result<Vec<ToolCall>, AdapterError> {
    let mut calls = Vec::new();
    for block in response["output"]["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let Some(tool_use) = block.get("toolUse") else {
            continue;
        };
        let id = tool_use
            .get("toolUseId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let name = tool_use
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let input = tool_use.get("input").cloned().unwrap_or_else(|| json!({}));
        if id.trim().is_empty() || name.trim().is_empty() || !input.is_object() {
            return Err(io::Error::other("model returned an incomplete tool call").into());
        }
        calls.push(ToolCall {
            id,
            name,
            arguments: input,
        });
    }
    Ok(calls)
}

fn parse_converse_usage(usage: Option<&Value>) -> TokenUsage {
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
                    .map(|value| value.max(0.0) as u64)
            })
            .unwrap_or(0)
    };
    TokenUsage {
        input_tokens: count("inputTokens"),
        output_tokens: count("outputTokens"),
        cache_read_tokens: count("cacheReadInputTokens"),
        cache_write_tokens: count("cacheWriteInputTokens"),
        reasoning_tokens: 0,
        cache_write_1h_tokens: 0,
        ..TokenUsage::default()
    }
}

fn is_redacted_reasoning_rejection(body: &str) -> bool {
    let text = body.to_ascii_lowercase();
    text.contains("validationexception") && (text.contains("redacted") || text.contains("encrypt"))
}

/// Drop Converse `reasoningContent.redactedContent` blocks from a request body.
/// Returns false when nothing was removed (a retry cannot help).
fn strip_redacted_reasoning(body: &mut Value) -> bool {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut removed = false;
    messages.retain_mut(|message| {
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = content.len();
        content.retain(|block| {
            !block
                .get("reasoningContent")
                .and_then(Value::as_object)
                .is_some_and(|reasoning| reasoning.contains_key("redactedContent"))
        });
        if content.len() != before {
            removed = true;
        }
        !content.is_empty()
    });
    removed
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConverseReplayPolicy {
    Signed,
    Strip,
    Issuer,
    Unsigned,
}

fn converse_replay_policy(model: Option<&str>) -> ConverseReplayPolicy {
    let Some(model) = model else {
        return ConverseReplayPolicy::Signed;
    };
    let lower = model.to_ascii_lowercase();
    if lower.contains("claude") {
        ConverseReplayPolicy::Signed
    } else if lower.contains("openai.gpt-6") {
        ConverseReplayPolicy::Issuer
    } else if lower.contains("deepseek.r1")
        || lower.contains("deepseek-r1")
        || lower.contains("moonshotai.kimi-k3")
    {
        ConverseReplayPolicy::Strip
    } else {
        ConverseReplayPolicy::Unsigned
    }
}

fn converse_issuer(reasoning: &[Value]) -> Option<String> {
    for item in reasoning {
        if item.get("type").and_then(Value::as_str) == Some(CONVERSE_ISSUER_TYPE) {
            return item.get("model").and_then(Value::as_str).map(str::to_owned);
        }
        if let Some(details) = item.get("reasoning_details").and_then(Value::as_array) {
            for detail in details {
                if detail.get("type").and_then(Value::as_str) == Some(CONVERSE_ISSUER_TYPE) {
                    return detail
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
            }
        }
    }
    None
}

fn minted_outside_claude(issuer: &str) -> bool {
    // An unresolved application-profile ARN is unknown, not foreign.
    if issuer.trim().to_ascii_lowercase().starts_with("arn:") {
        return false;
    }
    converse_replay_policy(Some(issuer)) != ConverseReplayPolicy::Signed
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReasoningKeep {
    Verbatim,
    Without,
    Unsigned,
}

fn converse_reasoning_filter(
    policy: ConverseReplayPolicy,
    issuer: Option<&str>,
    own: bool,
    in_loop: bool,
) -> ReasoningKeep {
    let (prior, inside_loop) = match policy {
        ConverseReplayPolicy::Signed => (ReasoningKeep::Verbatim, ReasoningKeep::Verbatim),
        ConverseReplayPolicy::Strip => (ReasoningKeep::Without, ReasoningKeep::Verbatim),
        ConverseReplayPolicy::Unsigned => (ReasoningKeep::Unsigned, ReasoningKeep::Verbatim),
        ConverseReplayPolicy::Issuer => (ReasoningKeep::Without, ReasoningKeep::Without),
    };
    if own {
        return if in_loop
            || matches!(
                policy,
                ConverseReplayPolicy::Unsigned | ConverseReplayPolicy::Issuer
            ) {
            ReasoningKeep::Verbatim
        } else {
            prior
        };
    }
    if let Some(issuer) = issuer {
        if policy == ConverseReplayPolicy::Signed && minted_outside_claude(issuer) {
            return ReasoningKeep::Without;
        }
        return prior;
    }
    if in_loop { inside_loop } else { prior }
}

fn converse_reasoning_details(reasoning: &[Value]) -> Vec<Value> {
    let mut details = Vec::new();
    let mut plain = None;
    for item in reasoning {
        if let Some(array) = item.get("reasoning_details").and_then(Value::as_array) {
            for detail in array {
                if detail.get("type").and_then(Value::as_str) != Some(CONVERSE_ISSUER_TYPE) {
                    details.push(detail.clone());
                }
            }
        } else if matches!(
            item.get("type").and_then(Value::as_str),
            Some("thinking" | "redacted_thinking")
        ) {
            details.push(item.clone());
        }
        if plain.is_none() {
            plain = item
                .get("reasoning_content")
                .or_else(|| item.get("reasoning"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
        }
    }
    if details.is_empty()
        && let Some(text) = plain
    {
        details.push(json!({"type": "thinking", "thinking": text}));
    }
    details
}

fn converse_reasoning_blocks(details: &[Value], policy: ConverseReplayPolicy) -> Vec<Value> {
    let mut blocks = Vec::new();
    for detail in details {
        match detail.get("type").and_then(Value::as_str) {
            Some("thinking") => {
                let text = detail
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty());
                let signature = detail
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|signature| !signature.is_empty());
                if policy == ConverseReplayPolicy::Signed && signature.is_none() {
                    // Claude only replays Anthropic-signed thinking blocks.
                    continue;
                }
                let Some(text) = text else {
                    continue;
                };
                let mut reasoning_text = json!({"text": text});
                if let Some(signature) = signature {
                    reasoning_text["signature"] = json!(signature);
                }
                blocks.push(json!({
                    "reasoningContent": {"reasoningText": reasoning_text}
                }));
            }
            Some("redacted_thinking") => {
                if let Some(data) = detail
                    .get("data")
                    .and_then(Value::as_str)
                    .filter(|data| !data.is_empty())
                {
                    blocks.push(json!({
                        "reasoningContent": {"redactedContent": data}
                    }));
                }
            }
            _ => {}
        }
    }
    blocks
}

fn filter_converse_reasoning(blocks: Vec<Value>, keep: ReasoningKeep) -> Vec<Value> {
    match keep {
        ReasoningKeep::Verbatim => blocks,
        ReasoningKeep::Without => Vec::new(),
        ReasoningKeep::Unsigned => blocks
            .into_iter()
            .filter_map(|block| {
                let reasoning = block.get("reasoningContent")?.as_object()?;
                let text = reasoning
                    .get("reasoningText")?
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())?;
                Some(json!({"reasoningContent": {"reasoningText": {"text": text}}}))
            })
            .collect(),
    }
}

fn convert_messages(
    history: &[Message],
    system_prompt: Option<&str>,
    tools_enabled: bool,
    model: Option<&str>,
) -> io::Result<(Option<Value>, Vec<Value>)> {
    let system = system_prompt
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
        .map(|prompt| json!([{"text": prompt}]));
    let policy = converse_replay_policy(model);
    // The in-flight tool loop begins after the last human user message (tool
    // results are role `tool`, distinct from `user`).
    let loop_start = history
        .iter()
        .rposition(|message| matches!(message, Message::User { .. }))
        .unwrap_or(0);
    let mut messages: Vec<Value> = Vec::new();
    fn append(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
        if blocks.is_empty() {
            return;
        }
        if let Some(last) = messages.last_mut()
            && last["role"] == role
            && let Some(content) = last["content"].as_array_mut()
        {
            content.extend(blocks);
            return;
        }
        messages.push(json!({"role": role, "content": blocks}));
    }
    for (index, message) in history.iter().enumerate() {
        match message {
            Message::User { content } => {
                append(
                    &mut messages,
                    "user",
                    vec![json!({"text": nonblank(content)})],
                );
            }
            Message::Assistant { content, reasoning } => {
                let details = converse_reasoning_details(reasoning);
                let issuer = converse_issuer(reasoning);
                let own = model.is_some() && issuer.as_deref() == model;
                let keep =
                    converse_reasoning_filter(policy, issuer.as_deref(), own, index >= loop_start);
                let mut blocks =
                    filter_converse_reasoning(converse_reasoning_blocks(&details, policy), keep);
                if !content.trim().is_empty() {
                    blocks.push(json!({"text": content}));
                }
                if blocks.is_empty() {
                    blocks.push(json!({"text": EMPTY_TEXT}));
                }
                append(&mut messages, "assistant", blocks);
            }
            Message::AssistantToolCalls {
                calls,
                content,
                reasoning,
            } if tools_enabled => {
                let details = converse_reasoning_details(reasoning);
                let issuer = converse_issuer(reasoning);
                let own = model.is_some() && issuer.as_deref() == model;
                let keep =
                    converse_reasoning_filter(policy, issuer.as_deref(), own, index >= loop_start);
                let mut blocks =
                    filter_converse_reasoning(converse_reasoning_blocks(&details, policy), keep);
                if let Some(content) = content.as_deref().filter(|text| !text.trim().is_empty()) {
                    blocks.push(json!({"text": content}));
                }
                for call in calls {
                    blocks.push(json!({
                        "toolUse": {
                            "toolUseId": call.id,
                            "name": call.name,
                            "input": call.arguments,
                        }
                    }));
                }
                if blocks.is_empty() {
                    blocks.push(json!({"text": EMPTY_TEXT}));
                }
                append(&mut messages, "assistant", blocks);
            }
            Message::Tool {
                tool_call_id,
                content,
                ..
            } if tools_enabled => {
                append(
                    &mut messages,
                    "user",
                    vec![json!({
                        "toolResult": {
                            "toolUseId": tool_call_id,
                            "content": [{"text": nonblank(content)}],
                        }
                    })],
                );
            }
            _ => {
                return Err(io::Error::other(
                    "enable a toolset to replay a tool session",
                ));
            }
        }
    }
    if messages
        .first()
        .is_none_or(|message| message["role"] != "user")
    {
        messages.insert(
            0,
            json!({"role": "user", "content": [{"text": EMPTY_TEXT}]}),
        );
    }
    if messages
        .last()
        .is_none_or(|message| message["role"] != "user")
    {
        messages.push(json!({"role": "user", "content": [{"text": EMPTY_TEXT}]}));
    }
    Ok((system, messages))
}

fn nonblank(text: &str) -> &str {
    if text.trim().is_empty() {
        EMPTY_TEXT
    } else {
        text
    }
}

// ── Bedrock event-stream decoding ────────────────────────────────────────────

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn read_u16(bytes: &[u8], offset: &mut usize) -> Option<u16> {
    let slice = bytes.get(*offset..*offset + 2)?;
    *offset += 2;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: &mut usize) -> Option<u32> {
    let slice = bytes.get(*offset..*offset + 4)?;
    *offset += 4;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn parse_event_headers(bytes: &[u8]) -> Result<BTreeMap<String, String>, AdapterError> {
    let mut offset = 0;
    let mut headers = BTreeMap::new();
    while offset < bytes.len() {
        let name_len = *bytes
            .get(offset)
            .ok_or_else(|| io::Error::other("invalid Bedrock event header"))?
            as usize;
        offset += 1;
        let name = bytes
            .get(offset..offset + name_len)
            .ok_or_else(|| io::Error::other("invalid Bedrock event header"))?;
        offset += name_len;
        let kind = *bytes
            .get(offset)
            .ok_or_else(|| io::Error::other("invalid Bedrock event header"))?;
        offset += 1;
        let value = match kind {
            0 => "true".to_owned(),
            1 => "false".to_owned(),
            2 => {
                let value = *bytes
                    .get(offset)
                    .ok_or_else(|| io::Error::other("invalid Bedrock event header"))?;
                offset += 1;
                value.to_string()
            }
            3 => {
                let value = read_u16(bytes, &mut offset)
                    .ok_or_else(|| io::Error::other("invalid Bedrock event header"))?;
                value.to_string()
            }
            4 => {
                let value = read_u32(bytes, &mut offset)
                    .ok_or_else(|| io::Error::other("invalid Bedrock event header"))?;
                value.to_string()
            }
            5 => {
                let slice = bytes
                    .get(offset..offset + 8)
                    .ok_or_else(|| io::Error::other("invalid Bedrock event header"))?;
                offset += 8;
                i64::from_be_bytes(slice.try_into().unwrap_or([0; 8])).to_string()
            }
            6 => {
                let length = read_u16(bytes, &mut offset)
                    .ok_or_else(|| io::Error::other("invalid Bedrock event header"))?
                    as usize;
                let slice = bytes
                    .get(offset..offset + length)
                    .ok_or_else(|| io::Error::other("invalid Bedrock event header"))?;
                offset += length;
                hex_bytes(slice)
            }
            7 => {
                let length = read_u16(bytes, &mut offset)
                    .ok_or_else(|| io::Error::other("invalid Bedrock event header"))?
                    as usize;
                let slice = bytes
                    .get(offset..offset + length)
                    .ok_or_else(|| io::Error::other("invalid Bedrock event header"))?;
                offset += length;
                String::from_utf8_lossy(slice).into_owned()
            }
            8 => {
                let slice = bytes
                    .get(offset..offset + 8)
                    .ok_or_else(|| io::Error::other("invalid Bedrock event header"))?;
                offset += 8;
                i64::from_be_bytes(slice.try_into().unwrap_or([0; 8])).to_string()
            }
            9 => {
                let slice = bytes
                    .get(offset..offset + 16)
                    .ok_or_else(|| io::Error::other("invalid Bedrock event header"))?;
                offset += 16;
                hex_bytes(slice)
            }
            _ => return Err(io::Error::other("unsupported Bedrock event header type").into()),
        };
        headers.insert(String::from_utf8_lossy(name).into_owned(), value);
    }
    Ok(headers)
}

fn parse_event_frame(frame: &[u8]) -> Result<(BTreeMap<String, String>, Vec<u8>), AdapterError> {
    if frame.len() < 16 {
        return Err(io::Error::other("truncated Bedrock event frame").into());
    }
    let total = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
    let headers_len = u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]) as usize;
    let prelude_crc = u32::from_be_bytes([frame[8], frame[9], frame[10], frame[11]]);
    if total != frame.len() || total < 16 || headers_len > total - 16 {
        return Err(io::Error::other("invalid Bedrock event frame length").into());
    }
    if crc32(&frame[..8]) != prelude_crc {
        return Err(io::Error::other("invalid Bedrock event prelude checksum").into());
    }
    let message_crc = u32::from_be_bytes([
        frame[total - 4],
        frame[total - 3],
        frame[total - 2],
        frame[total - 1],
    ]);
    if crc32(&frame[..total - 4]) != message_crc {
        return Err(io::Error::other("invalid Bedrock event message checksum").into());
    }
    let headers = parse_event_headers(&frame[12..12 + headers_len])?;
    let payload = frame[12 + headers_len..total - 4].to_vec();
    Ok((headers, payload))
}

#[derive(Default)]
struct StreamBlock {
    text: String,
    tool_id: String,
    tool_name: String,
    tool_arguments: String,
    reasoning: String,
    signature: String,
    redacted: String,
}

async fn read_stream(
    mut response: reqwest::Response,
    output: &mut TextOutput<'_>,
    tools_enabled: bool,
    model: &str,
) -> Result<Attempt, AdapterError> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut blocks: BTreeMap<usize, StreamBlock> = BTreeMap::new();
    let mut text = String::new();
    let mut calls: Vec<ToolCall> = Vec::new();
    let mut stop_reason: Option<String> = None;
    let mut usage = TokenUsage::default();
    let mut has_tool_use = false;
    let mut current_index: Option<usize> = None;
    let mut total_bytes = 0usize;
    loop {
        let chunk = response.chunk().await.map_err(transport_failure)?;
        let Some(chunk) = chunk else {
            break;
        };
        total_bytes += chunk.len();
        if total_bytes > super::MAX_RESPONSE_BYTES {
            return Err(io::Error::other("model response exceeds size limit").into());
        }
        buffer.extend_from_slice(&chunk);
        loop {
            if buffer.len() < 12 {
                break;
            }
            let total = u32::from_be_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
            if !(16..=super::MAX_RESPONSE_BYTES).contains(&total) {
                return Err(io::Error::other("invalid Bedrock event frame length").into());
            }
            if buffer.len() < total {
                break;
            }
            let frame: Vec<u8> = buffer.drain(..total).collect();
            let (headers, payload) = parse_event_frame(&frame)?;
            let message_type = headers
                .get(":message-type")
                .map(String::as_str)
                .unwrap_or("event");
            if matches!(message_type, "exception" | "error") {
                let exception = headers
                    .get(":exception-type")
                    .or_else(|| headers.get(":error-code"))
                    .map(String::as_str)
                    .unwrap_or("BedrockException");
                let value: Value = serde_json::from_slice(&payload).unwrap_or(Value::Null);
                let message = value
                    .get("message")
                    .or_else(|| value.get("Message"))
                    .and_then(Value::as_str)
                    .unwrap_or("stream error");
                return Err(io::Error::other(format!("{exception}: {message}")).into());
            }
            let event_type = headers
                .get(":event-type")
                .map(String::as_str)
                .unwrap_or_default();
            if payload.is_empty() {
                continue;
            }
            let event: Value = serde_json::from_slice(&payload)
                .map_err(|_| io::Error::other("invalid Bedrock stream frame"))?;
            match event_type {
                "messageStart" => {}
                "contentBlockStart" => {
                    let index = event
                        .get("contentBlockIndex")
                        .and_then(Value::as_u64)
                        .map(|value| value as usize)
                        .or_else(|| current_index.map(|index| index + 1))
                        .unwrap_or(blocks.len());
                    current_index = Some(index);
                    let block = blocks.entry(index).or_default();
                    if let Some(tool_use) =
                        event.get("start").and_then(|start| start.get("toolUse"))
                    {
                        has_tool_use = true;
                        block.tool_id = tool_use
                            .get("toolUseId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        block.tool_name = tool_use
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                    }
                }
                "contentBlockDelta" => {
                    let index = event
                        .get("contentBlockIndex")
                        .and_then(Value::as_u64)
                        .map(|value| value as usize)
                        .or(current_index)
                        .unwrap_or(0);
                    current_index = Some(index);
                    let delta = event.get("delta").cloned().unwrap_or(Value::Null);
                    let block = blocks.entry(index).or_default();
                    if let Some(delta_text) = delta.get("text").and_then(Value::as_str) {
                        block.text.push_str(delta_text);
                        text.push_str(delta_text);
                        if !has_tool_use {
                            output.push(delta_text.to_owned()).await?;
                        }
                    }
                    if let Some(tool_input) = delta
                        .get("toolUse")
                        .and_then(|tool_use| tool_use.get("input"))
                        .and_then(Value::as_str)
                    {
                        block.tool_arguments.push_str(tool_input);
                    }
                    if let Some(reasoning_delta) = delta.get("reasoningContent") {
                        if let Some(delta_text) =
                            reasoning_delta.get("text").and_then(Value::as_str)
                        {
                            block.reasoning.push_str(delta_text);
                            if !delta_text.is_empty() {
                                output.push_reasoning(delta_text.to_owned()).await?;
                            }
                        }
                        if let Some(signature) =
                            reasoning_delta.get("signature").and_then(Value::as_str)
                        {
                            block.signature.push_str(signature);
                        }
                        if let Some(redacted) = reasoning_delta
                            .get("redactedContent")
                            .and_then(Value::as_str)
                        {
                            block.redacted.push_str(redacted);
                        }
                    }
                }
                "contentBlockStop" => {
                    let index = event
                        .get("contentBlockIndex")
                        .and_then(Value::as_u64)
                        .map(|value| value as usize)
                        .or(current_index)
                        .unwrap_or(0);
                    current_index = None;
                    if let Some(block) = blocks.get_mut(&index)
                        && !block.tool_name.is_empty()
                    {
                        let raw = if block.tool_arguments.trim().is_empty() {
                            "{}"
                        } else {
                            block.tool_arguments.as_str()
                        };
                        let arguments: Value = serde_json::from_str(raw).map_err(|_| {
                            io::Error::other("model returned invalid tool arguments")
                        })?;
                        if arguments.is_object()
                            && !block.tool_id.trim().is_empty()
                            && !block.tool_name.trim().is_empty()
                        {
                            calls.push(ToolCall {
                                id: block.tool_id.clone(),
                                name: block.tool_name.clone(),
                                arguments,
                            });
                        } else {
                            return Err(
                                io::Error::other("model returned an incomplete tool call").into()
                            );
                        }
                    }
                }
                "messageStop" => {
                    stop_reason = Some(
                        event
                            .get("stopReason")
                            .and_then(Value::as_str)
                            .unwrap_or("end_turn")
                            .to_owned(),
                    );
                }
                "metadata" => {
                    usage = parse_converse_usage(event.get("usage"));
                }
                _ => {}
            }
        }
    }
    let Some(stop_reason) = stop_reason else {
        return Err(io::Error::other(
            "Bedrock Converse stream ended before messageStop; response is incomplete",
        )
        .into());
    };
    let mut details = Vec::new();
    for block in blocks.values() {
        if !block.reasoning.is_empty() || !block.signature.is_empty() {
            let mut item = json!({"type": "thinking", "thinking": block.reasoning});
            if !block.signature.is_empty() {
                item["signature"] = json!(block.signature);
            }
            details.push(item);
        }
        if !block.redacted.is_empty() {
            details.push(json!({"type": "redacted_thinking", "data": block.redacted}));
        }
    }
    let reasoning = converse_reasoning_carrier(details, model);
    if !calls.is_empty() && !tools_enabled {
        return Err(io::Error::other("unsupported streamed tool call").into());
    }
    report_usage(output, usage).await?;
    attempt_from_parts(text, calls, reasoning, &stop_reason, tools_enabled, true)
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

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_contracts::Message;

    fn carrier(details: Vec<Value>, issuer: Option<&str>) -> Vec<Value> {
        let mut details = details;
        if let Some(model) = issuer {
            details.push(json!({"type": CONVERSE_ISSUER_TYPE, "model": model}));
        }
        vec![json!({
            "type": reasoning_replay::IMPORTED_REASONING_TYPE,
            "reasoning": "readable thought",
            "reasoning_content": "readable thought",
            "reasoning_details": details,
        })]
    }

    fn claude_tool_turn(question: &str, sig: &str, id: &str) -> Vec<Message> {
        vec![
            Message::User {
                content: question.to_owned(),
            },
            Message::AssistantToolCalls {
                calls: vec![ToolCall {
                    id: id.to_owned(),
                    name: "read_file".to_owned(),
                    arguments: json!({"path": "a"}),
                }],
                content: Some("checking".to_owned()),
                reasoning: carrier(
                    vec![
                        json!({"type": "thinking", "thinking": format!("plan {sig}"), "signature": sig}),
                    ],
                    Some("us.anthropic.claude-opus-4-8-v1:0"),
                ),
            },
            Message::Tool {
                tool_call_id: id.to_owned(),
                content: "ok".to_owned(),
                effect_disposition: None,
            },
        ]
    }

    fn assistant_reasoning(messages: &[Value]) -> Vec<Value> {
        messages
            .iter()
            .filter(|message| message["role"] == "assistant")
            .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
            .filter_map(|block| block.get("reasoningContent").cloned())
            .collect()
    }

    #[test]
    fn converse_replays_each_models_reasoning_contract() {
        let claude = "us.anthropic.claude-opus-4-8-v1:0";
        let mut history = claude_tool_turn("Q1", "sig_prior", "t1");
        history.push(Message::Assistant {
            content: "A1".to_owned(),
            reasoning: Vec::new(),
        });
        history.extend(claude_tool_turn("Q2", "sig_loop", "t2"));
        let (_, messages) = convert_messages(&history, None, true, Some(claude)).unwrap();
        let reasoning = assistant_reasoning(&messages);
        assert_eq!(reasoning.len(), 2);
        assert_eq!(
            reasoning[0]["reasoningText"],
            json!({"text": "plan sig_prior", "signature": "sig_prior"})
        );
        assert_eq!(
            reasoning[1]["reasoningText"],
            json!({"text": "plan sig_loop", "signature": "sig_loop"})
        );

        // DeepSeek R1 drops prior reasoning but keeps the in-flight loop replay.
        let deepseek = "us.deepseek.r1-v1:0";
        let mut turn = carrier(
            vec![json!({"type": "thinking", "thinking": "own sig_prior", "signature": "f"})],
            Some(deepseek),
        );
        let history = vec![
            Message::User {
                content: "Q1".to_owned(),
            },
            Message::Assistant {
                content: "A1".to_owned(),
                reasoning: std::mem::take(&mut turn),
            },
            Message::User {
                content: "Q2".to_owned(),
            },
            Message::AssistantToolCalls {
                calls: vec![ToolCall {
                    id: "t2".to_owned(),
                    name: "read_file".to_owned(),
                    arguments: json!({}),
                }],
                content: None,
                reasoning: carrier(
                    vec![json!({"type": "thinking", "thinking": "own sig_loop"})],
                    Some(deepseek),
                ),
            },
        ];
        let (_, messages) = convert_messages(&history, None, true, Some(deepseek)).unwrap();
        let reasoning = assistant_reasoning(&messages);
        assert_eq!(
            reasoning,
            vec![json!({"reasoningText": {"text": "own sig_loop"}})]
        );

        // Claude never receives another family's reasoning, and non-Claude
        // prior turns lose signatures/redacted blobs.
        let gpt = "us.openai.gpt-6.1-sol";
        let history = vec![
            Message::User {
                content: "Q1".to_owned(),
            },
            Message::Assistant {
                content: "A1".to_owned(),
                reasoning: carrier(
                    vec![
                        json!({"type": "thinking", "thinking": "gpt summary"}),
                        json!({"type": "redacted_thinking", "data": "R1B"}),
                    ],
                    Some(gpt),
                ),
            },
            Message::User {
                content: "Q2".to_owned(),
            },
        ];
        let (_, messages) = convert_messages(&history, None, false, Some(claude)).unwrap();
        assert!(assistant_reasoning(&messages).is_empty());
        assert!(!serde_json::to_string(&messages).unwrap().contains("R1B"));
        let (_, messages) = convert_messages(&history, None, false, Some(gpt)).unwrap();
        assert_eq!(assistant_reasoning(&messages).len(), 2);
        let (_, messages) =
            convert_messages(&history, None, false, Some("us.meta.llama3")).unwrap();
        assert_eq!(
            assistant_reasoning(&messages),
            vec![json!({"reasoningText": {"text": "gpt summary"}})]
        );
    }

    #[test]
    fn converse_signed_request_carries_betas_redaction_free() {
        let source = json!({
            "output": {"message": {"role": "assistant", "content": [
                {"reasoningContent": {"reasoningText": {"text": "plan", "signature": "SIG"}}},
                {"reasoningContent": {"redactedContent": "U0VDUkVU"}},
                {"text": "Answer"}
            ]}},
            "stopReason": "end_turn",
            "usage": {"inputTokens": 2, "outputTokens": 1}
        });
        let reasoning = parse_converse_reasoning(&source, "us.anthropic.claude-opus-4-8-v1:0");
        let details = reasoning[0]["reasoning_details"].as_array().unwrap();
        assert!(
            details.contains(&json!({"type": "thinking", "thinking": "plan", "signature": "SIG"}))
        );
        assert!(details.contains(&json!({"type": "redacted_thinking", "data": "U0VDUkVU"})));
        assert!(
            details
                .iter()
                .any(|detail| detail["type"] == CONVERSE_ISSUER_TYPE)
        );

        let mut body = json!({"messages": [{"role": "assistant", "content": [
            {"reasoningContent": {"reasoningText": {"text": "plan", "signature": "SIG"}}},
            {"reasoningContent": {"redactedContent": "U0VDUkVU"}},
            {"text": "Answer"}
        ]}]});
        assert!(is_redacted_reasoning_rejection(
            "ValidationException: invalid encryption for redacted content"
        ));
        assert!(strip_redacted_reasoning(&mut body));
        assert!(!body.to_string().contains("redactedContent"));
        assert!(body.to_string().contains("reasoningText"));
        assert!(!strip_redacted_reasoning(&mut body));
    }

    fn model(model: &str, reasoning: Option<ReasoningConfig>) -> Bedrock {
        Bedrock::with_system_prompt(
            "http://127.0.0.1:1",
            model.to_owned(),
            false,
            Vec::new(),
            None,
        )
        .unwrap()
        .with_reasoning(reasoning)
    }

    #[test]
    fn converse_reasoning_controls_reach_claude_and_nova() {
        let high = Some(ReasoningConfig::Effort("high".to_owned()));
        let adaptive = model("us.anthropic.claude-opus-4-8-v1:0", high.clone())
            .request_body(
                &[Message::User {
                    content: "hi".to_owned(),
                }],
                None,
            )
            .unwrap();
        assert_eq!(
            adaptive["additionalModelRequestFields"],
            json!({
                "thinking": {"type": "adaptive", "display": "summarized"},
                "output_config": {"effort": "high"}
            })
        );
        let manual = model("anthropic.claude-sonnet-4-5-20250929-v1:0", high.clone())
            .request_body(
                &[Message::User {
                    content: "hi".to_owned(),
                }],
                Some(4096),
            )
            .unwrap();
        assert_eq!(
            manual["additionalModelRequestFields"]["thinking"],
            json!({"type": "enabled", "budget_tokens": 16000})
        );
        assert_eq!(
            manual["additionalModelRequestFields"]["anthropic_beta"],
            json!(["interleaved-thinking-2025-05-14"])
        );
        assert_eq!(manual["inferenceConfig"]["temperature"], json!(1.0));
        assert!(manual["inferenceConfig"]["maxTokens"].as_u64().unwrap() > 16000);
        let nova = model("us.amazon.nova-2-lite-v1:0", high)
            .request_body(
                &[Message::User {
                    content: "hi".to_owned(),
                }],
                Some(4096),
            )
            .unwrap();
        assert_eq!(
            nova["additionalModelRequestFields"],
            json!({"reasoningConfig": {"type": "enabled", "maxReasoningEffort": "high"}})
        );
        assert!(nova["inferenceConfig"].get("maxTokens").is_none());
        let plain = model(
            "meta.llama3-70b-instruct-v1:0",
            Some(ReasoningConfig::Effort("high".to_owned())),
        )
        .request_body(
            &[Message::User {
                content: "hi".to_owned(),
            }],
            None,
        )
        .unwrap();
        assert!(plain.get("additionalModelRequestFields").is_none());
    }
    #[test]
    fn converse_prompt_cache_markers_apply_to_supported_families_only() {
        let _guard = cache_point::REJECTION_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache_point::reset_rejections();
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "lookup",
                "description": "Look something up",
                "parameters": {"type": "object", "properties": {}}
            }
        })];
        let history = vec![
            Message::User {
                content: "first".to_owned(),
            },
            Message::Assistant {
                content: "reply".to_owned(),
                reasoning: Vec::new(),
            },
            Message::User {
                content: "second".to_owned(),
            },
        ];
        let claude = Bedrock::with_system_prompt(
            "http://127.0.0.1:1",
            "us.anthropic.claude-sonnet-4-6-v1:0".to_owned(),
            false,
            tools.clone(),
            Some("Be helpful.".to_owned()),
        )
        .unwrap()
        .request_body(&history, None)
        .unwrap();
        let marker = json!({"cachePoint": {"type": "default"}});
        assert_eq!(claude["system"].as_array().unwrap().last(), Some(&marker));
        assert_eq!(
            claude["toolConfig"]["tools"].as_array().unwrap().last(),
            Some(&marker)
        );
        assert_eq!(
            claude["messages"][1]["content"].as_array().unwrap().last(),
            Some(&marker)
        );
        assert_ne!(
            claude["messages"][2]["content"].as_array().unwrap().last(),
            Some(&marker)
        );

        let llama = Bedrock::with_system_prompt(
            "http://127.0.0.1:1",
            "meta.llama3-70b-instruct-v1:0".to_owned(),
            false,
            tools,
            Some("Be helpful.".to_owned()),
        )
        .unwrap()
        .request_body(&history, None)
        .unwrap();
        assert!(
            !llama["system"]
                .as_array()
                .unwrap()
                .iter()
                .any(|block| block.get("cachePoint").is_some())
        );
        assert!(
            !llama["toolConfig"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|block| block.get("cachePoint").is_some())
        );
        cache_point::reset_rejections();
    }
}
