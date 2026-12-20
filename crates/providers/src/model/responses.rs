use std::{
    collections::{BTreeMap, HashSet},
    io,
    sync::Arc,
};

use anyhow::{Result, ensure};
use futures_util::StreamExt;
use hermes_config::model::ReasoningConfig;
use hermes_contracts::{Message, ModelReply, ToolCall};
use hermes_runtime::compaction::FailureKind;
use hermes_runtime::{AdapterError, SummaryRoute, TextOutput};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};

mod reasoning;

use super::truncation::{
    EmptyLadder, INCOMPLETE_NUDGE, content_policy_reply, runaway_stop_copy, terminal_notice,
};
use super::{
    UsageMode, apply_extra_body, model_endpoint, read_response, report_normalized_usage,
    response_events,
};
use crate::key_cmd::CommandTokenSource;
use crate::tls::TlsConfig;

pub struct Responses {
    client: Client,
    endpoint: Url,
    pub(super) model: String,
    key: Option<String>,
    tools: Vec<Value>,
    stream: bool,
    pub(super) system_prompt: Option<String>,
    base_url: String,
    pub(super) reasoning: Option<ReasoningConfig>,
    pub(super) summary_model: Option<String>,
    headers: Vec<(String, String)>,
    tls: TlsConfig,
    pub(super) extra_body: serde_json::Map<String, Value>,
    pub(super) key_source: Option<Arc<CommandTokenSource>>,
    pub(super) auxiliary: Option<Box<super::Auxiliary>>,
    pub(super) pool: Option<Box<crate::pool::Binding>>,
    pub(super) api_note: Option<String>,
}

impl Responses {
    pub(super) fn billing_route(&self) -> hermes_runtime::pricing::BillingRoute {
        hermes_runtime::pricing::BillingRoute {
            provider: String::new(),
            model: self.model.clone(),
            base_url: self.endpoint.as_str().to_owned(),
        }
    }

    /// Apply the profile's `agent.reasoning_effort`.
    pub fn with_reasoning(mut self, reasoning: Option<ReasoningConfig>) -> Self {
        self.reasoning = reasoning;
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
            summary_model: None,
            headers: Vec::new(),
            tls: TlsConfig::default(),
            extra_body: serde_json::Map::new(),
            key_source: None,
            api_note: None,
            auxiliary: None,
            pool: None,
        })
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

    /// Send a custom provider's `extra_headers` on every request.
    pub fn with_extra_headers(mut self, headers: &[(String, String)]) -> Result<Self> {
        self.headers = headers.to_vec();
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
    pub fn summary_body(&self, wire: &[Value]) -> io::Result<Value> {
        let (system, history) = super::summary_history(wire)?;
        let mut input = responses_input(&history, true)?;
        if input.is_empty() {
            input.push(json!({"type":"message","role":"user","content":""}));
        }
        let mut body = json!({
            "model": self.model,
            "instructions": system.unwrap_or_else(|| "You are a helpful assistant.".to_owned()),
            "input": input,
            "store": false,
        });
        apply_extra_body(&mut body, &self.extra_body);
        Ok(body)
    }

    /// One non-streaming, tool-less summary call: upstream's `_CodexCompletionsAdapter` body
    /// (`instructions` from the system message, shared chat-to-Responses input, `store: false`;
    /// no reasoning, `include`, tools or output cap).
    pub async fn summarize(
        &self,
        route: SummaryRoute,
        wire: &[Value],
    ) -> Result<(String, Option<hermes_contracts::TokenUsage>), AdapterError> {
        let mut body = self.summary_body(wire)?;
        body["model"] = json!(self.summary_model_name(route));
        let mut request = self.client.post(self.endpoint.clone()).json(&body);
        if let Some(key) = self.request_key()? {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.map_err(super::transport_failure)?;
        if !response.status().is_success() {
            return Err(super::http_failure(response.status()));
        }
        let bytes = read_response(response).await?;
        let response: ApiResponse = serde_json::from_slice(&bytes).map_err(|_| {
            super::summary_failure(
                FailureKind::InvalidJson,
                "invalid Responses API response",
                None,
            )
        })?;
        let usage = super::normalize_usage(response.usage.as_ref(), super::UsageMode::Responses);
        if !response
            .status
            .as_deref()
            .is_some_and(|status| status.eq_ignore_ascii_case("completed"))
        {
            return Err(io::Error::other("summary response was not completed").into());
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
        loop {
            let extra = continuation_items(&partials);
            match self.attempt(history, output, hint, &extra).await? {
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
        }
    }

    async fn attempt(
        &self,
        history: &[Message],
        output: &mut TextOutput<'_>,
        hint: Option<&str>,
        extra: &[Value],
    ) -> Result<Attempt, AdapterError> {
        let tools_enabled = !self.tools.is_empty();
        let mut input = responses_input(history, tools_enabled)?;
        if let Some(hint) = hint {
            append_hint(&mut input, hint);
        }
        input.extend_from_slice(extra);
        let (reasoning_field, include) =
            reasoning::fields(&self.model, &self.base_url, self.reasoning.as_ref());
        let mut body = json!({"model": self.model, "input": input, "store": false});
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
        apply_extra_body(&mut body, &self.extra_body);
        let mut request = self.client.post(self.endpoint.clone()).json(&body);
        if let Some(key) = self.request_key()? {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            return Err(super::http_failure(response.status()));
        }
        if self.stream {
            return self.read_stream(response, output, tools_enabled).await;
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
        let mut text_parts = Vec::new();
        let mut calls = Vec::new();
        let mut reasoning = Vec::new();
        let mut saw_reasoning = false;
        for (index, item) in response.output.into_iter().enumerate() {
            match item.kind.as_str() {
                "reasoning" => {
                    saw_reasoning = true;
                    reasoning.extend(capture_reasoning(&item, index, calls.len()));
                }
                "message" if item.role.as_deref().is_none_or(|r| r == "assistant") => {
                    let parts: Vec<String> = item
                        .content
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|p| match p.kind.as_str() {
                            "output_text" | "refusal" => p.text.or(p.refusal),
                            _ => None,
                        })
                        .collect();
                    let text = parts.join("");
                    if !text.trim().is_empty() {
                        text_parts.push(text.trim().to_owned());
                    }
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
            report_normalized_usage(output, usage.as_ref(), UsageMode::Responses).await?;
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
        report_normalized_usage(output, usage.as_ref(), UsageMode::Responses).await?;
        Ok(Attempt::Reply(reply, thinking_only))
    }

    async fn read_stream(
        &self,
        response: reqwest::Response,
        output: &mut TextOutput<'_>,
        tools_enabled: bool,
    ) -> Result<Attempt, AdapterError> {
        let mut events = Box::pin(response_events(response));
        let mut terminal = false;
        let mut text = String::new();
        let mut completed_items = BTreeMap::<usize, OutputItem>::new();
        let mut pending_calls = BTreeMap::<usize, PendingCall>::new();
        let mut next_index = 0;
        let mut usage = None;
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
                "response.output_text.delta" | "response.refusal.delta" => {
                    if let Some(delta) = frame
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        text.push_str(delta);
                        output.push(delta.to_owned()).await?;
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
                    if let Some(item) = frame.get("item")
                        && let Ok(item) = serde_json::from_value::<OutputItem>(item.clone())
                        && item.kind == "function_call"
                    {
                        pending_calls.insert(index, PendingCall::from_item(item));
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
                "reasoning" => {
                    saw_reasoning = true;
                    reasoning.extend(capture_reasoning(&item, index, calls.len()));
                }
                "message" if item.role.as_deref().is_none_or(|r| r == "assistant") => {
                    let item_text = item
                        .content
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|p| {
                            if p.kind == "output_text" || p.kind == "refusal" {
                                p.text.or(p.refusal)
                            } else {
                                None
                            }
                        })
                        .collect::<String>();
                    if !item_text.is_empty() {
                        terminal_text.push_str(&item_text);
                    }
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
            report_normalized_usage(output, usage.as_ref(), UsageMode::Responses).await?;
            return Ok(Attempt::Reply(reply, false));
        }
        let terminal_text_empty = terminal_text.trim().is_empty();
        if text.is_empty() && !terminal_text.is_empty() {
            output.push(terminal_text).await?;
        }
        report_normalized_usage(output, usage.as_ref(), UsageMode::Responses).await?;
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

fn has_encrypted_reasoning(reasoning: &[Value]) -> bool {
    reasoning.iter().any(|item| {
        item.get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    })
}

const MAX_RESPONSES_ITEM_ID_LENGTH: usize = 64;

/// `_replay_message_items`: replay exact assistant `message` items stored in
/// `codex_message_items` instead of regenerating the turn's message from `content`.
fn replay_message_items(items: &[Value], linked_to_reasoning: bool) -> Vec<Value> {
    let mut replayed = Vec::new();
    for raw in items {
        let Some(object) = raw.as_object() else {
            continue;
        };
        if object.get("type").and_then(Value::as_str) != Some("message")
            || object.get("role").and_then(Value::as_str) != Some("assistant")
        {
            continue;
        }
        let content: Vec<Value> = object
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|part| {
                let part = part.as_object()?;
                let kind = part.get("type").and_then(Value::as_str)?.trim();
                if !matches!(kind, "output_text" | "text") {
                    return None;
                }
                let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                Some(json!({"type": "output_text", "text": text}))
            })
            .collect();
        if content.is_empty() {
            continue;
        }
        let status = object
            .get("status")
            .and_then(Value::as_str)
            .map(|status| status.trim().to_lowercase().replace(['-', ' '], "_"));
        let status = match status.as_deref() {
            Some("incomplete") => "incomplete",
            Some("in_progress") => "in_progress",
            _ => "completed",
        };
        let mut wire = serde_json::Map::new();
        wire.insert("type".into(), json!("message"));
        wire.insert("role".into(), json!("assistant"));
        wire.insert("status".into(), json!(status));
        wire.insert("content".into(), Value::Array(content));
        if let Some(id) = object
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty() && id.chars().count() <= MAX_RESPONSES_ITEM_ID_LENGTH)
            && !linked_to_reasoning
        {
            wire.insert("id".into(), json!(id));
        }
        if let Some(phase) = object
            .get("phase")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|phase| !phase.is_empty())
        {
            wire.insert("phase".into(), json!(phase));
        }
        replayed.push(Value::Object(wire));
    }
    replayed
}

fn responses_input(history: &[Message], tools_enabled: bool) -> io::Result<Vec<Value>> {
    let mut input = Vec::new();
    let mut seen = HashSet::new();
    for message in history {
        match message {
            Message::User { content } => {
                input.push(json!({"type":"message","role":"user","content":content}))
            }
            Message::Assistant { content, reasoning } => {
                let replayed = replay_reasoning(reasoning, &mut seen);
                let had_replayed = !replayed.is_empty();
                let linked = has_encrypted_reasoning(reasoning);
                let exact = super::reasoning_replay::message_items(reasoning)
                    .map(|items| replay_message_items(items, linked))
                    .unwrap_or_default();
                input.extend(replayed.into_iter().map(|(_, item)| item));
                if !exact.is_empty() {
                    input.extend(exact);
                    continue;
                }
                // Upstream emits no message for empty content without replayed
                // reasoning, and a single space after reasoning.
                let content = if !content.trim().is_empty() {
                    Some(content.as_str())
                } else if !had_replayed {
                    None
                } else {
                    Some(" ")
                };
                if let Some(content) = content {
                    input.push(json!({"type":"message","role":"assistant","content":content}));
                }
            }
            Message::AssistantToolCalls {
                calls,
                content,
                reasoning,
            } if tools_enabled => {
                let linked = has_encrypted_reasoning(reasoning);
                let exact = super::reasoning_replay::message_items(reasoning)
                    .map(|items| replay_message_items(items, linked))
                    .unwrap_or_default();
                // Upstream sorts reasoning, message and call items by output index;
                // a reasoning item that followed calls stays after them.
                let mut replayed = replay_reasoning(reasoning, &mut seen)
                    .into_iter()
                    .peekable();
                while let Some((_, item)) = replayed.next_if(|(before, _)| *before == 0) {
                    input.push(item);
                }
                if !exact.is_empty() {
                    input.extend(exact);
                } else if let Some(content) = content.as_ref().filter(|s| !s.trim().is_empty()) {
                    input.push(json!({"type":"message","role":"assistant","content":content}));
                }
                for (position, call) in calls.iter().enumerate() {
                    input.push(json!({"type":"function_call","call_id":call.id,"name":call.name,"arguments":call.arguments.to_string()}));
                    let done = position + 1;
                    let last = done == calls.len();
                    while let Some((_, item)) =
                        replayed.next_if(|(before, _)| last || *before <= done as u64)
                    {
                        input.push(item);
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
    Ok(input)
}

/// Mirrors `_capture_encrypted_item`: keep reasoning items that carry an
/// encrypted blob (skipping transient `rs_tmp_` ids) with their output index.
fn capture_reasoning(item: &OutputItem, index: usize, calls_before: usize) -> Option<Value> {
    let encrypted = item
        .encrypted_content
        .as_deref()
        .filter(|s| !s.trim().is_empty())?;
    if item
        .id
        .as_deref()
        .is_some_and(|id| id.starts_with("rs_tmp_"))
    {
        return None;
    }
    let mut raw = json!({"type": "reasoning", "encrypted_content": encrypted, "_codex_output_index": index, "_codex_calls_before": calls_before});
    if let Some(id) = item.id.as_deref().filter(|s| !s.trim().is_empty()) {
        raw["id"] = json!(id);
    }
    if let Some(summary) = &item.summary {
        raw["summary"] = summary
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .map(|text| json!({"type": "summary_text", "text": text}))
            .collect();
    }
    Some(raw)
}

/// Mirrors `_replay_reasoning_items` plus `_preflight_encrypted`: drop
/// blob-less or duplicate-id items, strip `id` and Hermes provenance fields,
/// and order by the captured output index.
fn replay_reasoning(items: &[Value], seen: &mut HashSet<String>) -> Vec<(u64, Value)> {
    let mut wire = Vec::new();
    for item in items {
        let Some(encrypted) = item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        if let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            && !seen.insert(id.to_owned())
        {
            continue;
        }
        let index = item
            .get("_codex_output_index")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let summary = item
            .get("summary")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([]));
        let calls_before = item
            .get("_codex_calls_before")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        wire.push((
            index,
            calls_before,
            json!({"type":"reasoning","encrypted_content":encrypted,"summary":summary}),
        ));
    }
    wire.sort_by_key(|(index, _, _)| *index);
    wire.into_iter()
        .map(|(_, before, item)| (before, item))
        .collect()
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
}
#[derive(Deserialize)]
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
