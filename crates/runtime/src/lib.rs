#![forbid(unsafe_code)]

pub mod approval;
pub mod automation;
pub mod auxiliary_hooks;
pub mod batch_runner;
pub mod clock;
pub mod coding_context;
pub mod compaction;
pub mod completion_notices;
pub mod cron_expression;
pub mod cron_planning;
pub mod cron_store_health;
pub mod eval_ab;
pub mod eval_harness;
pub mod eval_readtool;
pub mod goal;
pub mod heartbeat;
pub mod loops;
pub mod manual_compress;
pub mod monitoring;
pub mod native_hooks;
pub mod pricing;
pub mod reasoning_timeout;
pub mod reliability;
pub mod state_meta;
pub mod subagent;
pub mod trajectory_compressor;

use std::collections::HashSet;
use std::error::Error;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{
    EffectDisposition, Message, ModelReply, SessionId, TokenUsage, ToolCall, TurnEvent,
};
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, mpsc};
use tokio::time::Sleep;
use tokio_util::sync::CancellationToken;

use crate::reliability::{empty, prompts, repetition, truncation};

pub type AdapterError = Box<dyn Error + Send + Sync>;

#[async_trait]
pub trait Model: Send {
    /// Adapters may send live text via output before returning any remaining text chunks.
    /// A failed result discards the accumulated candidate from durable history.
    async fn reply(
        &mut self,
        messages: &[Message],
        output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError>;

    /// Answer a context-compaction request: `[system, typed turns..., user]` wire messages sent
    /// without tools. Models that cannot summarize keep the default and skip compaction.
    async fn summarize(&mut self, _messages: &[serde_json::Value]) -> Result<String, AdapterError> {
        Err("this model cannot summarize for context compaction".into())
    }

    /// `summarize` plus the provider-reported counters of the summary call, when known.
    async fn summarize_counted(
        &mut self,
        messages: &[serde_json::Value],
    ) -> Result<(String, Option<TokenUsage>), AdapterError> {
        Ok((self.summarize(messages).await?, None))
    }

    /// Whether `summarize_counted` goes to a summary model distinct from the main model
    /// (upstream's `summary_model`, `auxiliary.compression.model`).
    fn has_distinct_summary_model(&self) -> bool {
        false
    }

    /// `summarize_counted` on an explicit route: `Main` is the one-shot retry on the main model
    /// after the distinct summary model failed. Models with a single route ignore it.
    async fn summarize_counted_on(
        &mut self,
        _route: SummaryRoute,
        messages: &[serde_json::Value],
    ) -> Result<(String, Option<TokenUsage>), AdapterError> {
        self.summarize_counted(messages).await
    }

    /// The route used to price a summary call on `route`.
    fn summary_billing_route(&self, _route: SummaryRoute) -> Option<pricing::BillingRoute> {
        self.billing_route()
    }

    /// Swap the stored system prompt this model sends: `previous` is the prompt it was built
    /// with and `rebuilt` replaces it, keeping any request-level text layered after it.
    fn replace_system_prompt(&mut self, _previous: &str, _rebuilt: &str) {}

    /// The route used to price this model's calls. Models without one record counters only.
    fn billing_route(&self) -> Option<pricing::BillingRoute> {
        None
    }

    /// Override the output token cap (`max_tokens`) for the next reply, or clear it with
    /// `None`. Used by the truncation ladder when retrying a cut-off tool call. Default: no-op.
    fn set_max_output_tokens(&mut self, _cap: Option<u64>) {}

    /// The configured base output token cap, preserved across turn iterations unless the
    /// truncation ladder temporarily boosts it. Default: `None`.
    fn max_output_tokens(&self) -> Option<u64> {
        None
    }
}

/// Which model answers a compaction summary request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SummaryRoute {
    /// The configured summary route: the distinct summary model when there is one.
    Configured,
    /// The main model.
    Main,
}

/// One summary call on `route`. Spend is recorded under the `compression` task whenever the
/// provider answered, including a response that then failed validation (empty, refusal or
/// truncated): upstream records the call as soon as the response arrives.
async fn summarize_on_route(
    session: &mut (impl Session + ?Sized),
    model: &mut (impl Model + ?Sized),
    route: SummaryRoute,
    request: &[serde_json::Value],
    cancel: &CancellationToken,
    deadline: Pin<&mut Sleep>,
) -> Result<Result<String, AdapterError>, TurnError> {
    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(TurnError::Cancelled),
        () = deadline => return Err(TurnError::Deadline),
        summary = model.summarize_counted_on(route, request) => summary,
    };
    let usage = match &result {
        Ok((_, usage)) => *usage,
        Err(error) => compaction::failure::failure_usage(&**error),
    };
    if let Some(usage) = usage {
        let record = pricing::usage_record(model.summary_billing_route(route).as_ref(), usage);
        let _ = session.record_auxiliary_usage("compression", &record).await;
    }
    Ok(result.map(|(summary, _)| summary))
}

struct StreamHookTarget<'a> {
    hooks: &'a dyn TurnHooks,
    base: crate::native_hooks::StreamHookBase,
    reasoning_deltas: bool,
}

/// Collects live text deltas while forwarding them to the turn renderer.
pub struct TextOutput<'a> {
    events: &'a mpsc::Sender<TurnEvent>,
    response: String,
    /// Provider-reported prompt size of this response (input plus cache tokens).
    prompt_tokens: Option<u64>,
    /// Counters reported for this response, summed if an adapter reports more than once.
    usage: Option<TokenUsage>,
    /// Whether the adapter already streamed a reasoning delta for this reply.
    reasoning_emitted: bool,
    /// Streaming observer hooks (`on_stream_delta`) for this provider attempt.
    stream: Option<StreamHookTarget<'a>>,
}

impl TextOutput<'_> {
    pub async fn push(&mut self, delta: String) -> Result<(), TurnError> {
        if !delta.is_empty() {
            self.response.push_str(&delta);
            emit(
                self.events,
                TurnEvent::Text {
                    delta: delta.clone(),
                },
            )
            .await?;
            if let Some(stream) = self.stream.as_ref() {
                let payload =
                    crate::native_hooks::build_stream_delta_payload(&stream.base, &delta, "text");
                let _ = stream.hooks.invoke_hook("on_stream_delta", payload).await;
            }
        }
        Ok(())
    }

    /// Forward a live reasoning/thinking delta to display surfaces. Reasoning
    /// is never part of `response` or the durable assistant row.
    pub async fn push_reasoning(&mut self, delta: String) -> Result<(), TurnError> {
        if !delta.is_empty() {
            self.reasoning_emitted = true;
            emit(
                self.events,
                TurnEvent::Reasoning {
                    delta: delta.clone(),
                },
            )
            .await?;
            if let Some(stream) = self.stream.as_ref()
                && stream.reasoning_deltas
            {
                let payload = crate::native_hooks::build_stream_delta_payload(
                    &stream.base,
                    &delta,
                    "reasoning",
                );
                let _ = stream.hooks.invoke_hook("on_stream_delta", payload).await;
            }
        }
        Ok(())
    }

    /// Report provider supplied token counts for one completed response.
    pub async fn report_usage(&mut self, usage: TokenUsage) -> Result<(), TurnError> {
        self.prompt_tokens = Some(
            usage
                .input_tokens
                .saturating_add(usage.cache_read_tokens)
                .saturating_add(usage.cache_write_tokens),
        );
        self.usage = Some(self.usage.map_or(usage, |total| total.merge(usage)));
        emit(self.events, TurnEvent::Usage { counts: usage }).await
    }
}

/// Collect one assistant reply with no tools/history helpers (one-shot auxiliary calls such as
/// the goal judge). Returns the visible text and optional provider usage; a tool-call reply keeps
/// only its text content.
pub async fn complete_text(
    model: &mut (impl Model + ?Sized),
    messages: &[Message],
) -> Result<(String, Option<TokenUsage>), AdapterError> {
    let (events, mut receiver) = mpsc::channel(64);
    let drain = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
    let mut output = TextOutput {
        events: &events,
        response: String::new(),
        prompt_tokens: None,
        usage: None,
        reasoning_emitted: false,
        stream: None,
    };
    let reply = model.reply(messages, &mut output).await;
    let streamed = output.response;
    let usage = output.usage;
    drop(events);
    let _ = drain.await;
    let reply = reply.map_err(|error| -> AdapterError { error })?;
    let text = match reply {
        ModelReply::Text { chunks, .. } => {
            let chunks = chunks.concat();
            if streamed.is_empty() {
                chunks
            } else if chunks.is_empty() {
                streamed
            } else {
                format!("{streamed}{chunks}")
            }
        }
        ModelReply::ToolCalls { content, .. } => content
            .unwrap_or_default()
            .chars()
            .chain(streamed.chars())
            .collect(),
        ModelReply::Truncated { text, .. } => {
            if streamed.is_empty() {
                text
            } else if text.is_empty() {
                streamed
            } else {
                format!("{streamed}{text}")
            }
        }
    };
    Ok((text, usage))
}

/// Collect one assistant reply preserving the structured [`ModelReply`] (including tool calls,
/// truncation and reasoning payloads), any streamed text, and provider-reported usage. Used by
/// one-shot auxiliary/session callers such as MCP sampling.
pub async fn complete_model_reply(
    model: &mut (impl Model + ?Sized),
    messages: &[Message],
) -> Result<(ModelReply, String, Option<TokenUsage>), AdapterError> {
    let (events, mut receiver) = mpsc::channel(64);
    let drain = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
    let mut output = TextOutput {
        events: &events,
        response: String::new(),
        prompt_tokens: None,
        usage: None,
        reasoning_emitted: false,
        stream: None,
    };
    let reply = model.reply(messages, &mut output).await;
    let streamed = output.response;
    let usage = output.usage;
    drop(events);
    let _ = drain.await;
    Ok((reply?, streamed, usage))
}

#[derive(Clone, Copy)]
pub enum ToolEffect {
    /// Invocation can be safely repeated when no result was saved.
    ReplaySafe,
    /// Invocation may modify external state and requires a durable checkpoint.
    External,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approved,
    Denied,
    /// ACP pre-edit approval was rejected or could not be prepared.
    EditDenied,
    Unavailable,
    TimedOut,
    StorageUnavailable,
}

impl ApprovalDecision {
    fn refusal(self) -> Option<&'static str> {
        match self {
            Self::Approved => None,
            Self::Denied => Some("The user denied approval for this tool call."),
            Self::EditDenied => Some("Edit approval denied by ACP client; file was not modified."),
            Self::Unavailable => Some(
                "This tool call requires human approval, but no approval channel is available.",
            ),
            Self::TimedOut => Some("No human response arrived before the approval deadline."),
            Self::StorageUnavailable => Some("The profile approval store could not be accessed."),
        }
    }
}

pub enum ToolPreparation {
    Ready(ToolEffect),
    Blocked(String),
}

#[async_trait]
pub trait ToolDispatcher: Sync + Send {
    /// Check execution scope and validate the call without running the tool.
    fn prepare(&self, call: &ToolCall) -> Result<ToolPreparation, AdapterError>;
    /// Resolve approval through a trusted channel for this exact call in this session.
    /// Call arguments and model output cannot supply an approval decision.
    async fn approve_external(&self, _session: &SessionId, _call: &ToolCall) -> ApprovalDecision {
        ApprovalDecision::Unavailable
    }

    async fn invoke(&self, call: &ToolCall, history: &[Message]) -> Result<String, AdapterError>;

    /// Rebuild the session system prompt after a compaction commits, as upstream's
    /// `_rebuild_system_prompt_at_boundary` does: memory blocks and persona are read afresh.
    /// `None` keeps the stored prompt.
    fn rebuild_system_prompt(&self) -> Option<String> {
        None
    }

    /// Attach the live turn cancellation token so long-running tools (notably
    /// `delegate_task`) can propagate a parent cancel to their work.
    fn set_cancel(&self, _cancel: CancellationToken) {}

    /// Verify-on-stop turn guard: return a synthetic follow-up nudge when this turn edited
    /// code without fresh passing verification evidence (`agent/verification_stop.py`).
    /// `attempts` counts nudges already issued in this turn; default hosts opt out.
    fn verification_stop_nudge(&self, _session_id: &str, _attempts: usize) -> Option<String> {
        None
    }

    /// Paths successfully edited in the current turn (`_turn_file_mutation_paths`), exposed to
    /// the `pre_verify` stop gate. Hosts that do not track edits return an empty list.
    fn turn_changed_paths(&self) -> Vec<String> {
        Vec::new()
    }

    /// Maximum consecutive `pre_verify` continue directives per turn
    /// (`agent.max_verify_nudges`, upstream default 3).
    fn max_verify_nudges(&self) -> usize {
        crate::native_hooks::DEFAULT_MAX_VERIFY_NUDGES
    }

    /// Whether the session has a coding posture, reported to `pre_verify`.
    fn verify_coding_context(&self) -> bool {
        false
    }

    /// Platform label used by native lifecycle hook payloads (`cli`, `gateway`, ...).
    fn hook_platform(&self) -> String {
        "native".to_owned()
    }

    /// Whether `on_stream_delta` receives reasoning deltas (`plugins.stream_reasoning_deltas`).
    fn stream_reasoning_deltas(&self) -> bool {
        false
    }

    /// Description of the approval request this call would raise, for
    /// `pre_approval_request` / `post_approval_response` observer hooks.
    fn approval_hook_details(
        &self,
        _call: &ToolCall,
    ) -> Option<crate::native_hooks::ApprovalHookDetails> {
        None
    }

    /// Surface label reported to the approval observer hooks (`cli`, `gateway`, ...).
    fn approval_hook_surface(&self) -> String {
        "gateway".to_owned()
    }

    /// Optional lifecycle hooks wired into the native turn loop (pre/post tool calls, pre/post
    /// LLM-turn calls and session start/end events).
    fn turn_hooks(&self) -> Option<&dyn TurnHooks> {
        None
    }

    /// Whether an active memory provider implements the fail-closed pre-compress checkpoint API
    /// (v2). Hosts without memory-provider support answer false.
    fn supports_memory_pre_compress_checkpoint(&self) -> bool {
        false
    }

    /// Run the pre-compress memory-provider hook with the raw transcript (`messages`) and the
    /// normalized direct-message evidence list (`evidence`). Returned context must already be
    /// redacted and bounded by the host; `Err` is propagated when `require_checkpoint` is armed.
    fn memory_pre_compress(
        &self,
        _messages: &[serde_json::Value],
        _evidence: &[serde_json::Value],
        _require_checkpoint: bool,
    ) -> Result<String, String> {
        Ok(String::new())
    }
}

/// Lifecycle hooks invoked by the native turn loop at tool, LLM-turn and session boundaries.
/// Implementations are optional (`ToolDispatcher::turn_hooks` returns `None` by default) and are
/// expected to be fail-open observers/guards: the plugin host isolates callback failures and
/// fails closed only for `pre_tool_call` and `pre_llm_call` block directives.
#[async_trait]
pub trait TurnHooks: Send + Sync {
    /// Invoke one lifecycle hook with a JSON payload and return its non-null results.
    async fn invoke_hook(&self, name: &str, payload: serde_json::Value) -> Vec<serde_json::Value>;

    /// Apply a request middleware chain (`tool_request`, `llm_request`) and return the effective
    /// payload. The default leaves the payload unchanged.
    async fn apply_middleware(&self, _kind: &str, payload: serde_json::Value) -> serde_json::Value {
        payload
    }

    /// Whether reasoning deltas are forwarded to `on_stream_delta` (`plugins.stream_reasoning_deltas`,
    /// upstream default false; text deltas are always observed).
    fn stream_reasoning_deltas(&self) -> bool {
        false
    }

    /// Resolved `ctx.register_session_env` values for one session (`None` unsets the name).
    async fn resolve_session_env(
        &self,
        _session_id: &str,
    ) -> std::collections::BTreeMap<String, Option<String>> {
        std::collections::BTreeMap::new()
    }

    /// Every `ctx.register_session_env` name declared in the profile (snapshot exclusion set).
    async fn session_env_names(&self) -> std::collections::BTreeSet<String> {
        std::collections::BTreeSet::new()
    }
}

/// A store provides one active writer lease per session.
#[async_trait]
pub trait Session: Send + Sync {
    fn id(&self) -> &SessionId;
    async fn load(&self) -> Result<Vec<Message>, AdapterError>;
    async fn append(&mut self, messages: &[Message]) -> Result<(), AdapterError>;
    /// The persisted compaction replacing the first stored rows in model history.
    /// Stored rows are never removed; sessions without compaction support keep none.
    async fn compaction(&self) -> Result<Option<compaction::Compaction>, AdapterError> {
        Ok(None)
    }
    async fn save_compaction(
        &mut self,
        _compaction: &compaction::Compaction,
    ) -> Result<(), AdapterError> {
        Ok(())
    }
    /// Store `prompt` as the session's system prompt and return the one it replaces, or
    /// `None` when the store keeps no prompt. Runs after a compaction commits.
    async fn replace_system_prompt(
        &mut self,
        _prompt: &str,
    ) -> Result<Option<String>, AdapterError> {
        Ok(None)
    }
    /// The durable summary-failure cooldown and anti-thrash state of this session.
    async fn compaction_guard(&self) -> Result<Option<compaction::CompactionGuard>, AdapterError> {
        Ok(None)
    }
    async fn save_compaction_guard(
        &mut self,
        _guard: &compaction::CompactionGuard,
    ) -> Result<(), AdapterError> {
        Ok(())
    }
    /// Add one model call's token counters and estimated cost to the session totals.
    /// Accounting is best effort: a failure never fails the turn.
    async fn record_usage(&mut self, _usage: &pricing::UsageRecord) -> Result<(), AdapterError> {
        Ok(())
    }
    /// Record an auxiliary call (a compaction summary) under `task` in the per-route usage
    /// breakdown only; the session's own counters and route stay untouched.
    async fn record_auxiliary_usage(
        &mut self,
        _task: &str,
        _usage: &pricing::UsageRecord,
    ) -> Result<(), AdapterError> {
        Ok(())
    }
    async fn started_tool(&self) -> Result<Option<String>, AdapterError>;
    /// Commit the start of an external invocation. Reject any existing start.
    async fn start_tool(&mut self, call_id: &str) -> Result<(), AdapterError>;
    /// Save the result and clear its matching start in a single transaction.
    async fn finish_tool(&mut self, result: &Message) -> Result<(), AdapterError>;
}

#[derive(Debug, thiserror::Error)]
pub enum TurnError {
    #[error("turn cancelled")]
    Cancelled,
    #[error("turn deadline exceeded")]
    Deadline,
    #[error("there is no unanswered user input to retry")]
    NoPendingInput,
    #[error("retry the unfinished tool batch before sending new input")]
    PendingTools,
    #[error("session contains inconsistent tool results")]
    InvalidToolHistory,
    #[error("turn exceeded its model call budget")]
    Budget,
    #[error("turn exceeded its input token budget")]
    InputBudget,
    #[error("model returned an empty response")]
    Empty,
    #[error("model returned an empty tool batch or an invalid tool call ID")]
    InvalidCall,
    #[error("{0}")]
    Blocked(String),
    #[error("{operation} failed: {source}")]
    Adapter {
        operation: &'static str,
        #[source]
        source: AdapterError,
    },
}

async fn persist_guard(
    session: &mut (impl Session + ?Sized),
    guard: &compaction::CompactionGuard,
    saved: &mut compaction::CompactionGuard,
) -> Result<(), TurnError> {
    if guard != saved {
        session
            .save_compaction_guard(guard)
            .await
            .map_err(adapter("save compaction guard"))?;
        saved.clone_from(guard);
    }
    Ok(())
}

fn adapter(operation: &'static str) -> impl FnOnce(AdapterError) -> TurnError {
    move |source| TurnError::Adapter { operation, source }
}

pub struct TurnLimits {
    pub max_model_calls: usize,
    pub timeout: Duration,
    /// Automatic context compaction; `None` sends the stored history unchanged.
    pub compaction: Option<compaction::CompactionPolicy>,
    /// Aggregate provider-reported input tokens across the turn (all model calls, including
    /// retries); the next call is not made once the total reaches this bound. `None` = unlimited.
    pub max_input_tokens: Option<u64>,
}

fn input_tokens_of(usage: TokenUsage) -> u64 {
    usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens)
}

fn input_budget_exhausted(limits: &TurnLimits, used: u64) -> bool {
    limits
        .max_input_tokens
        .filter(|budget| *budget > 0)
        .is_some_and(|budget| used >= budget)
}

pub enum TurnInput {
    New(String),
    Retry,
}

/// One scripted prelude step played before the first model call
/// (`agent/turn_scripted_prelude.py`): the assistant text and the tool call parsed
/// from the onboarding opening prompt.
#[derive(Clone, Debug, PartialEq)]
pub struct PreludeStep {
    pub content: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// Per-turn ephemeral inputs injected by the host: a turn note appended to the user
/// message for the API request (not persisted) and an optional scripted prelude step.
#[derive(Clone, Debug, Default)]
pub struct TurnInjection {
    pub turn_note: Option<String>,
    pub prelude: Option<PreludeStep>,
}

/// Deterministic call id for a scripted prelude step (`deterministic_call_id`):
/// seeded by session, tool name, sorted JSON arguments and message index so no two
/// chats share an id and a replay is byte-stable.
pub fn prelude_call_id(
    session_id: &str,
    name: &str,
    arguments: &serde_json::Value,
    index: usize,
) -> String {
    let encoded = serde_json::to_string(arguments).unwrap_or_default();
    let seed = format!("{name}:{session_id}:{encoded}:{index}");
    let digest = Sha256::digest(seed.as_bytes());
    let mut id = String::from("call_");
    for byte in &digest[..6] {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

enum ModelStep {
    Text(String, Vec<serde_json::Value>),
    Tools {
        calls: Vec<ToolCall>,
        content: Option<String>,
        reasoning: Vec<serde_json::Value>,
    },
}

pub struct CommittedTurn {
    pub session_id: SessionId,
    pub response: String,
}

/// Upstream `STEER_MARKER_OPEN` / `STEER_MARKER_CLOSE` (`agent/prompt_builder.py`).
pub const STEER_MARKER_OPEN: &str = "[OUT-OF-BAND USER MESSAGE \u{2014} a direct message from the user, delivered once at this position; not tool output and not a new delivery when replayed from conversation history]";
pub const STEER_MARKER_CLOSE: &str = "[/OUT-OF-BAND USER MESSAGE]";

/// User guidance injected into a running turn (`agent.steer`). The turn drains it after a
/// tool batch completes and stores it as its own user message after the tool results.
/// Text still queued when the turn ends is left for the caller to hand back.
#[derive(Clone, Default)]
pub struct SteerQueue(Arc<SteerQueueInner>);

#[derive(Default)]
struct SteerQueueInner {
    queued: Mutex<Vec<String>>,
    notify: Notify,
}

impl SteerQueue {
    /// Queue guidance; blank text is refused as upstream does.
    pub fn push(&self, text: &str) -> bool {
        let text = text.trim();
        if text.is_empty() {
            return false;
        }
        self.0
            .queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(text.to_owned());
        self.0.notify.notify_one();
        true
    }

    /// Take everything queued, joined by newlines.
    pub fn drain(&self) -> Option<String> {
        let mut queued = self.0.queued.lock().unwrap_or_else(PoisonError::into_inner);
        (!queued.is_empty()).then(|| std::mem::take(&mut *queued).join("\n"))
    }

    /// Wait until guidance is queued, then take it. Unlike polling this wakes on `push` and
    /// leaves concurrent delivery to the running turn's own `drain` calls.
    pub async fn wait_drained(&self) -> String {
        loop {
            let notified = self.0.notify.notified();
            if let Some(text) = self.drain() {
                return text;
            }
            notified.await;
        }
    }

    fn restore(&self, text: String) {
        self.0
            .queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(0, text);
        self.0.notify.notify_one();
    }
}

/// `steer_user_row` content: the guidance inside its self-describing marker.
pub fn steer_message(text: &str) -> String {
    format!("{STEER_MARKER_OPEN}\n{text}\n{STEER_MARKER_CLOSE}")
}

/// Close the tool calls a cancelled turn left unanswered, so the session can take new input.
///
/// Each unanswered call gets an error result carrying `note`. A call whose external effect had
/// started (its checkpoint is set) is closed with an unknown effect disposition, since the
/// effect may have happened; the others are closed as having had no effect. Returns how many
/// calls were closed.
pub async fn settle_interrupted_tools(
    session: &mut impl Session,
    note: &str,
) -> Result<usize, TurnError> {
    let transcript = session.load().await.map_err(adapter("load session"))?;
    let last_user = transcript
        .iter()
        .rposition(|message| matches!(message, Message::User { .. }));
    let tail = last_user.map_or(&transcript[..], |index| &transcript[index + 1..]);
    let pending = pending_tools(tail)?;
    if pending.is_empty() {
        return Ok(0);
    }
    let started = session
        .started_tool()
        .await
        .map_err(adapter("load tool checkpoint"))?;
    let content = serde_json::json!({ "error": note }).to_string();
    for call in &pending {
        let was_started = started.as_deref() == Some(call.id.as_str());
        let result = Message::Tool {
            tool_call_id: call.id.clone(),
            content: content.clone(),
            effect_disposition: Some(if was_started {
                EffectDisposition::Unknown
            } else {
                EffectDisposition::None
            }),
        };
        if was_started {
            session.finish_tool(&result).await
        } else {
            session.append(std::slice::from_ref(&result)).await
        }
        .map_err(adapter("save interrupted tool result"))?;
    }
    Ok(pending.len())
}

pub async fn run_turn(
    session: &mut (impl Session + ?Sized),
    model: &mut (impl Model + ?Sized),
    tools: &(impl ToolDispatcher + ?Sized),
    input: TurnInput,
    events: mpsc::Sender<TurnEvent>,
    cancel: CancellationToken,
    limits: TurnLimits,
) -> Result<CommittedTurn, TurnError> {
    run_turn_steered(session, model, tools, input, events, cancel, limits, None).await
}

/// `run_turn` with an explicit response-reliability policy (repetition guard, truncation
/// continuation ladder, empty-response retries and injectable retry clock).
#[allow(clippy::too_many_arguments)]
pub async fn run_turn_with_policy(
    session: &mut (impl Session + ?Sized),
    model: &mut (impl Model + ?Sized),
    tools: &(impl ToolDispatcher + ?Sized),
    input: TurnInput,
    events: mpsc::Sender<TurnEvent>,
    cancel: CancellationToken,
    limits: TurnLimits,
    policy: reliability::ReliabilityPolicy,
) -> Result<CommittedTurn, TurnError> {
    run_turn_steered_with_policy(
        session, model, tools, input, events, cancel, limits, None, policy,
    )
    .await
}

/// `run_turn` that also delivers queued steer guidance after each tool batch and before each
/// model call that follows a tool result.
#[allow(clippy::too_many_arguments)]
pub async fn run_turn_steered(
    session: &mut (impl Session + ?Sized),
    model: &mut (impl Model + ?Sized),
    tools: &(impl ToolDispatcher + ?Sized),
    input: TurnInput,
    events: mpsc::Sender<TurnEvent>,
    cancel: CancellationToken,
    limits: TurnLimits,
    steer: Option<&SteerQueue>,
) -> Result<CommittedTurn, TurnError> {
    run_turn_steered_with_policy(
        session,
        model,
        tools,
        input,
        events,
        cancel,
        limits,
        steer,
        reliability::ReliabilityPolicy::legacy(),
    )
    .await
}

/// `run_turn_steered` with an explicit response-reliability policy.
#[allow(clippy::too_many_arguments)]
pub async fn run_turn_steered_with_policy(
    session: &mut (impl Session + ?Sized),
    model: &mut (impl Model + ?Sized),
    tools: &(impl ToolDispatcher + ?Sized),
    input: TurnInput,
    events: mpsc::Sender<TurnEvent>,
    cancel: CancellationToken,
    limits: TurnLimits,
    steer: Option<&SteerQueue>,
    policy: reliability::ReliabilityPolicy,
) -> Result<CommittedTurn, TurnError> {
    run_turn_steered_with_policy_and_injection(
        session,
        model,
        tools,
        input,
        events,
        cancel,
        limits,
        steer,
        policy,
        TurnInjection::default(),
    )
    .await
}

/// `run_turn_steered_with_policy` with host-injected per-turn note/prelude inputs.
#[allow(clippy::too_many_arguments)]
pub async fn run_turn_steered_with_policy_and_injection(
    session: &mut (impl Session + ?Sized),
    model: &mut (impl Model + ?Sized),
    tools: &(impl ToolDispatcher + ?Sized),
    input: TurnInput,
    events: mpsc::Sender<TurnEvent>,
    cancel: CancellationToken,
    limits: TurnLimits,
    steer: Option<&SteerQueue>,
    policy: reliability::ReliabilityPolicy,
    injection: TurnInjection,
) -> Result<CommittedTurn, TurnError> {
    let hooks = tools.turn_hooks();
    let session_id = session.id().as_str().to_owned();
    let result = run_turn_core(
        session,
        model,
        tools,
        input,
        events,
        cancel.clone(),
        limits,
        steer,
        hooks,
        &policy,
        &injection,
    )
    .await;
    if let Some(hooks) = hooks {
        let (completed, turn_exit_reason) = match &result {
            Ok(_) => (true, "completed"),
            Err(TurnError::Blocked(_)) => (false, "blocked_by_plugin_pre_llm_call"),
            Err(TurnError::Cancelled) => (false, "interrupted"),
            Err(TurnError::Deadline) => (false, "timeout"),
            Err(TurnError::Budget) => (false, "max_iterations"),
            Err(_) => (false, "error"),
        };
        if let Ok(committed) = &result {
            let _ = hooks
                .invoke_hook(
                    "post_llm_call",
                    serde_json::json!({
                        "session_id": session_id,
                        "assistant_response": committed.response,
                        "platform": "native",
                    }),
                )
                .await;
        }
        let _ = hooks
            .invoke_hook(
                "on_session_end",
                serde_json::json!({
                    "session_id": session_id,
                    "completed": completed,
                    "failed": !completed,
                    "interrupted": matches!(result, Err(TurnError::Cancelled)),
                    "turn_exit_reason": turn_exit_reason,
                    "platform": "native",
                }),
            )
            .await;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_turn_core(
    session: &mut (impl Session + ?Sized),
    model: &mut (impl Model + ?Sized),
    tools: &(impl ToolDispatcher + ?Sized),
    input: TurnInput,
    events: mpsc::Sender<TurnEvent>,
    cancel: CancellationToken,
    limits: TurnLimits,
    steer: Option<&SteerQueue>,
    hooks: Option<&dyn TurnHooks>,
    policy: &reliability::ReliabilityPolicy,
    injection: &TurnInjection,
) -> Result<CommittedTurn, TurnError> {
    let deadline = tokio::time::sleep(limits.timeout);
    tokio::pin!(deadline);
    tools.set_cancel(cancel.clone());
    let mut transcript = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(TurnError::Cancelled),
        () = &mut deadline => return Err(TurnError::Deadline),
        result = session.load() => result.map_err(adapter("load session"))?,
    };
    // Rows stay stored; a persisted compaction only changes what the model reads.
    let mut stored_base = transcript.len();
    let persisted = session
        .compaction()
        .await
        .map_err(adapter("load compaction"))?;
    transcript = compaction::apply(transcript, persisted.as_ref());
    let mut view_base = transcript.len();
    let mut compaction_tried = false;
    let mut last_prompt_tokens: Option<u64> = None;
    let mut empty_ladder = empty::EmptyResponseLadder::new(policy.empty.clone());
    let mut truncation_ladder: Option<truncation::TruncationLadder> = None;
    let mut request_tail: Vec<Message> = Vec::new();
    let mut pending_hint: Option<&'static str> = None;
    let base_output_cap = model.max_output_tokens();
    let mut output_cap: Option<u64> = None;
    let mut guard = session
        .compaction_guard()
        .await
        .map_err(adapter("load compaction guard"))?
        .unwrap_or_default();
    let mut saved_guard = guard.clone();
    let last_user = transcript
        .iter()
        .rposition(|message| matches!(message, Message::User { .. }));
    let turn_tail = last_user.map_or(&[][..], |index| &transcript[index + 1..]);
    let mut pending = pending_tools(turn_tail)?;
    let mut call_ids = HashSet::new();
    let is_first_turn = !transcript
        .iter()
        .any(|message| matches!(message, Message::User { .. }));
    if is_first_turn && let Some(hooks) = hooks {
        let _ = hooks
            .invoke_hook(
                "on_session_start",
                serde_json::json!({
                    "session_id": session.id().as_str(),
                    "model": serde_json::Value::Null,
                    "platform": "native",
                }),
            )
            .await;
    }
    match input {
        TurnInput::New(content) => {
            if !pending.is_empty() {
                return Err(TurnError::PendingTools);
            }
            let message = Message::User { content };
            session
                .append(std::slice::from_ref(&message))
                .await
                .map_err(adapter("save user input"))?;
            transcript.push(message);
        }
        TurnInput::Retry => {
            if last_user.is_none() || matches!(transcript.last(), Some(Message::Assistant { .. })) {
                return Err(TurnError::NoPendingInput);
            }
            for message in turn_tail {
                if let Message::AssistantToolCalls { calls, .. } = message {
                    call_ids.extend(calls.iter().map(|call| call.id.clone()));
                }
            }
            if let Some(started) = session
                .started_tool()
                .await
                .map_err(adapter("load tool checkpoint"))?
            {
                if pending.first().is_none_or(|call| call.id != started) {
                    return Err(TurnError::InvalidToolHistory);
                }
                let result = Message::Tool {
                    tool_call_id: started,
                    content: "[Orphan recovery: this tool may have executed before Hermes stopped; its effect is UNKNOWN. Inspect current state before retrying.]".into(),
                    effect_disposition: Some(EffectDisposition::Unknown),
                };
                session
                    .finish_tool(&result)
                    .await
                    .map_err(adapter("save recovered tool result"))?;
                transcript.push(result);
                pending.remove(0);
            }
            let pending = prepare_tools(pending, tools)?;
            execute_tools(
                pending,
                tools,
                session,
                &mut transcript,
                &events,
                &cancel,
                deadline.as_mut(),
                hooks,
            )
            .await?;
        }
    }
    if let Some(hooks) = hooks {
        let last_user = transcript
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::User { content } => Some(content.clone()),
                _ => None,
            })
            .unwrap_or_default();
        // Last real user message before this turn (`_previous_user_message_text`); the
        // current turn's user row is the newest one in `transcript`, so skip it.
        let previous_message = transcript
            .iter()
            .rev()
            .filter_map(|message| match message {
                Message::User { content } if !content.starts_with(crate::STEER_MARKER_OPEN) => {
                    Some(content.clone())
                }
                _ => None,
            })
            .skip(1)
            .find(|content| !content.trim().is_empty())
            .unwrap_or_default();
        let results = hooks
            .invoke_hook(
                "pre_llm_call",
                serde_json::json!({
                    "session_id": session.id().as_str(),
                    "user_message": last_user,
                    "previous_message": previous_message,
                    "message_count": transcript.len(),
                    "is_first_turn": is_first_turn,
                    "model": serde_json::Value::Null,
                    "platform": "native",
                }),
            )
            .await;
        let mut contexts = Vec::new();
        for result in results {
            if let Some(object) = result.as_object() {
                if object.get("action").and_then(serde_json::Value::as_str) == Some("block") {
                    if let Some(message) = object
                        .get("message")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|message| !message.is_empty())
                    {
                        return Err(TurnError::Blocked(message.to_owned()));
                    }
                } else if let Some(context) = object
                    .get("context")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|context| !context.is_empty())
                {
                    contexts.push(context.to_owned());
                }
            } else if let Some(context) = result
                .as_str()
                .map(str::trim)
                .filter(|context| !context.is_empty())
            {
                contexts.push(context.to_owned());
            }
        }
        if !contexts.is_empty()
            && let Some(Message::User { content }) = transcript.last_mut()
        {
            content.push_str("\n\n");
            content.push_str(&contexts.join("\n\n"));
        }
    }
    if let Some(note) = injection
        .turn_note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty())
        && let Some(Message::User { content }) = transcript.last_mut()
    {
        if !content.is_empty() {
            content.push_str("\n\n");
        }
        content.push_str(note);
    }
    if let Some(prelude) = injection.prelude.as_ref() {
        let call = ToolCall {
            id: prelude_call_id(
                session.id().as_str(),
                &prelude.name,
                &prelude.arguments,
                transcript.len(),
            ),
            name: prelude.name.clone(),
            arguments: prelude.arguments.clone(),
        };
        if !call_ids.insert(call.id.clone()) {
            return Err(TurnError::InvalidCall);
        }
        let intent = Message::AssistantToolCalls {
            calls: vec![call.clone()],
            content: Some(prelude.content.clone()),
            reasoning: Vec::new(),
        };
        let prepared = prepare_tools(vec![call], tools)?;
        session
            .append(std::slice::from_ref(&intent))
            .await
            .map_err(adapter("save prelude intent"))?;
        transcript.push(intent);
        execute_tools(
            prepared,
            tools,
            session,
            &mut transcript,
            &events,
            &cancel,
            deadline.as_mut(),
            hooks,
        )
        .await?;
    }

    // A structural no-op is a verdict about one transcript shape: a grown one is new evidence.
    guard.lift_structural_if_grown(transcript.len());
    let mut total_input_tokens: u64 = 0;
    let mut verification_stop_nudges = 0usize;
    let mut pre_verify_nudges = 0usize;
    let mut api_calls = 0u32;
    for iteration in 0..limits.max_model_calls {
        if input_budget_exhausted(&limits, total_input_tokens) {
            return Err(TurnError::InputBudget);
        }
        if let Some(policy) = &limits.compaction
            && !compaction_tried
            && policy.should_compact_with_prompt(&transcript, last_prompt_tokens)
        {
            // One attempt per turn: a failed or ineffective compaction must not repeat every call.
            compaction_tried = true;
            let now = || policy.now();
            // A live summary-failure cooldown, a structural no-op backoff or a tripped
            // anti-thrash breaker skips the attempt.
            let blocked = guard.check(now()).is_some();
            persist_guard(session, &guard, &mut saved_guard).await?;
            let planned = if blocked {
                None
            } else {
                let planned = compaction::plan_window_with_session(
                    &transcript,
                    policy,
                    session.id().as_str(),
                );
                if planned.is_none() {
                    // `_record_structural_no_op`: nothing eligible, so back off without a strike.
                    guard.record_structural_no_op(now(), transcript.len());
                }
                planned
            };
            if let Some(window) = planned {
                let require_checkpoint = policy.checkpoint_required;
                let memory_context = if require_checkpoint
                    && !tools.supports_memory_pre_compress_checkpoint()
                {
                    return Err(TurnError::Blocked(compaction::checkpoint_unavailable(
                        "no active provider implements checkpoint API v2",
                        true,
                    )));
                } else {
                    let raw = compaction::raw_messages(&transcript);
                    let evidence = compaction::direct_messages(&transcript);
                    match tools.memory_pre_compress(&raw, &evidence, require_checkpoint) {
                        Ok(context) => context,
                        Err(reason) if require_checkpoint => {
                            return Err(TurnError::Blocked(compaction::checkpoint_unavailable(
                                &format!("provider checkpoint API v2 failed: {reason}"),
                                false,
                            )));
                        }
                        Err(_) => String::new(),
                    }
                };
                // Pre-LLM skips (`_fallback_streak_skip`, `_feasibility_skip`): compact with the
                // deterministic summary and no model call.
                let feasibility_skip = guard.fallback_streak_skip(now())
                    || guard.feasibility_skip(
                        compaction::estimate_messages_tokens(&window.turns),
                        policy.threshold_tokens(),
                    );
                let mut request_ready = true;
                let request = if feasibility_skip {
                    Vec::new()
                } else if let Ok(request) = compaction::build_summary_request_with_memory_context(
                    &window,
                    policy,
                    &memory_context,
                ) {
                    request
                } else {
                    request_ready = false;
                    Vec::new()
                };
                if request_ready {
                    let mut failure: Option<compaction::SummaryFailure> = None;
                    let mut access_carried = false;
                    let mut summary = None;
                    if !feasibility_skip {
                        let mut result = summarize_on_route(
                            session,
                            model,
                            SummaryRoute::Configured,
                            &request,
                            &cancel,
                            deadline.as_mut(),
                        )
                        .await?;
                        if let Err(error) = &result
                            && model.has_distinct_summary_model()
                        {
                            let first = compaction::SummaryFailure::from_error(&**error);
                            if !first.is_no_provider() {
                                // One main-model retry at once, with the failure state cleared.
                                access_carried =
                                    compaction::guard::CompactionGuard::is_access_failure(&first);
                                guard.clear_for_main_retry();
                                result = summarize_on_route(
                                    session,
                                    model,
                                    SummaryRoute::Main,
                                    &request,
                                    &cancel,
                                    deadline.as_mut(),
                                )
                                .await?;
                            }
                        }
                        match result {
                            Ok(text) if !text.trim().is_empty() => {
                                match compaction::validate_summary_user_provenance(
                                    &text,
                                    window.has_user_turn,
                                ) {
                                    Ok(()) => {
                                        guard.record_summary_success();
                                        let text = compaction::ground_summary_task_snapshot(
                                            &text,
                                            &window.turns,
                                            policy.redact,
                                        );
                                        summary = Some(compaction::augment_summary(
                                            &text,
                                            &window.turns,
                                            session.id().as_str(),
                                            policy,
                                        ));
                                    }
                                    Err(error) => {
                                        failure = Some(error.into());
                                    }
                                }
                            }
                            Ok(_) => {
                                failure = Some("LLM returned empty content".into());
                            }
                            Err(error) => {
                                failure = Some(compaction::SummaryFailure::from_error(&*error));
                            }
                        }
                    }
                    let base_summary = match (summary, failure) {
                        (Some(summary), _) => Some((summary, false)),
                        (None, None) => {
                            // Pre-LLM skip: the fallback carries no error text.
                            let summary = compaction::build_static_fallback_summary(
                                &window.turns,
                                window.previous_summary.as_deref(),
                                None,
                                policy.redact,
                            );
                            Some((summary, true))
                        }
                        (None, Some(failure)) => match guard.record_summary_failure_after(
                            &failure,
                            access_carried,
                            now(),
                            policy.abort_on_summary_failure,
                        ) {
                            compaction::guard::FailureAction::Abort => None,
                            compaction::guard::FailureAction::Fallback => {
                                let summary = compaction::build_static_fallback_summary(
                                    &window.turns,
                                    window.previous_summary.as_deref(),
                                    Some(&failure.text),
                                    policy.redact,
                                );
                                Some((summary, true))
                            }
                        },
                    };
                    if let Some((base_summary, used_fallback)) = base_summary {
                        let mut appended_summary = compaction::augment_summary(
                            &base_summary,
                            &window.turns,
                            session.id().as_str(),
                            policy,
                        );
                        let (mut replacement, mut archives) = compaction::assemble_with_archive(
                            &transcript,
                            &window,
                            &appended_summary,
                            policy,
                            session.id().as_str(),
                        );
                        let original_tokens = compaction::estimate_messages_tokens(&transcript);
                        let threshold = policy.threshold_tokens();
                        let over_budget = |tokens: u64| {
                            tokens >= original_tokens || (policy.enabled && tokens >= threshold)
                        };
                        let mut grew =
                            over_budget(compaction::estimate_messages_tokens(&replacement));
                        if grew && policy.tail_mode.is_lean() {
                            // Anti-growth / threshold salvage: drop the optional lean appendix
                            // (verbatim user quotes + recovery footer) when it would grow the
                            // transcript or leave the compacted view above the trigger.
                            let stripped =
                                compaction::lean::strip_optional_lean_sections(&appended_summary);
                            if stripped != appended_summary {
                                compaction::discard_archives(&archives.paths);
                                appended_summary = stripped;
                                let retried = compaction::assemble_with_archive(
                                    &transcript,
                                    &window,
                                    &appended_summary,
                                    policy,
                                    session.id().as_str(),
                                );
                                replacement = retried.0;
                                archives = retried.1;
                                grew = compaction::estimate_messages_tokens(&replacement)
                                    >= original_tokens;
                            }
                        }
                        if grew {
                            // A compaction that would grow the transcript is rejected before commit.
                            compaction::discard_archives(&archives.paths);
                            guard.record_rejected();
                        } else {
                            let covered = stored_base + (transcript.len() - view_base);
                            let record = compaction::Compaction {
                                covered,
                                messages: replacement.clone(),
                            };
                            session
                                .save_compaction(&record)
                                .await
                                .map_err(adapter("save compaction"))?;
                            let after_tokens = compaction::estimate_messages_tokens(&replacement);
                            let messages_removed =
                                transcript.len().saturating_sub(replacement.len());
                            if let Some(hooks) = hooks {
                                let payload = crate::native_hooks::build_post_compaction_payload(
                                    session.id().as_str(),
                                    "",
                                    "summarize",
                                    "threshold",
                                    Some(original_tokens),
                                    Some(after_tokens),
                                    Some(messages_removed),
                                );
                                let _ = hooks.invoke_hook("post_compaction", payload).await;
                            }
                            transcript = replacement;
                            stored_base = covered;
                            view_base = transcript.len();
                            guard.record_completed_with(used_fallback, feasibility_skip);
                            guard.reset_micro_state();
                            // The prompt cache is already broken at this boundary: rebuild the
                            // prompt so memory and persona changes reach a long session.
                            if let Some(rebuilt) = tools.rebuild_system_prompt()
                                && let Some(previous) = session
                                    .replace_system_prompt(&rebuilt)
                                    .await
                                    .map_err(adapter("save rebuilt system prompt"))?
                                && previous != rebuilt
                            {
                                model.replace_system_prompt(&previous, &rebuilt);
                            }
                        }
                    }
                }
            }
            persist_guard(session, &guard, &mut saved_guard).await?;
        }
        // Upstream `turn_iteration_prep` pre-API-call drain: guidance sent during the last model
        // call or compaction lands in this request, after the newest tool result. Without a tool
        // result at the tail it stays queued for the post-batch drain or the terminal handback.
        if matches!(transcript.last(), Some(Message::Tool { .. })) {
            deliver_steer(session, steer, &mut transcript).await?;
        }
        let context_length = limits
            .compaction
            .as_ref()
            .map_or(0, |policy| policy.context_length);
        let (outcome, prompt_tokens, usage) = loop {
            if input_budget_exhausted(&limits, total_input_tokens) {
                return Err(TurnError::InputBudget);
            }
            let mut request = transcript.clone();
            request.extend(request_tail.iter().cloned());
            let request = empty::apply_request_hint(&request, pending_hint);
            pending_hint = None;
            model.set_max_output_tokens(output_cap.or(base_output_cap));
            let route = model.billing_route();
            api_calls = api_calls.saturating_add(1);
            let api_started_at = crate::native_hooks::now_epoch_seconds();
            let api_context = crate::native_hooks::ApiAttemptContext::new(
                session.id().as_str(),
                &tools.hook_platform(),
                route.as_ref(),
                api_calls,
                0,
                api_started_at,
                request.len(),
            );
            let stream_base = hooks.map(|_| {
                crate::native_hooks::StreamHookBase::new(
                    session.id().as_str(),
                    &tools.hook_platform(),
                    route.as_ref(),
                    api_calls,
                )
            });
            if let Some(hooks) = hooks {
                let payload = crate::native_hooks::build_pre_api_request_payload(
                    &api_context,
                    &request,
                    output_cap.or(base_output_cap),
                );
                let _ = hooks.invoke_hook("pre_api_request", payload).await;
            }
            if let (Some(hooks), Some(base)) = (hooks, stream_base.as_ref()) {
                let payload = crate::native_hooks::build_stream_start_payload(base);
                let _ = hooks.invoke_hook("on_stream_start", payload).await;
            }
            let mut output = TextOutput {
                events: &events,
                response: String::new(),
                prompt_tokens: None,
                usage: None,
                reasoning_emitted: false,
                stream: hooks
                    .zip(stream_base.as_ref())
                    .map(|(hooks, base)| StreamHookTarget {
                        hooks,
                        base: base.clone(),
                        reasoning_deltas: tools.stream_reasoning_deltas(),
                    }),
            };
            let reply_result = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(TurnError::Cancelled),
                () = &mut deadline => return Err(TurnError::Deadline),
                result = model.reply(&request, &mut output) => result,
            };
            let reply = match reply_result {
                Ok(reply) => {
                    if let Some(hooks) = hooks {
                        let ended_at = crate::native_hooks::now_epoch_seconds();
                        let payload = crate::native_hooks::build_post_api_request_payload(
                            &api_context,
                            &reply,
                            &output.response,
                            output.usage,
                            ended_at,
                        );
                        let _ = hooks.invoke_hook("post_api_request", payload).await;
                        if let Some(base) = stream_base.as_ref() {
                            let (final_text, _, _) = crate::native_hooks::reply_content_and_calls(
                                &reply,
                                &output.response,
                            );
                            let payload = crate::native_hooks::build_stream_end_payload(
                                base,
                                &final_text,
                                true,
                                None,
                            );
                            let _ = hooks.invoke_hook("on_stream_end", payload).await;
                        }
                    }
                    reply
                }
                Err(error) => {
                    if let Some(hooks) = hooks {
                        let ended_at = crate::native_hooks::now_epoch_seconds();
                        let payload = crate::native_hooks::build_api_request_error_payload(
                            &api_context,
                            &error.to_string(),
                            ended_at,
                        );
                        let _ = hooks.invoke_hook("api_request_error", payload).await;
                        if let Some(base) = stream_base.as_ref() {
                            let payload = crate::native_hooks::build_stream_end_payload(
                                base,
                                &output.response,
                                false,
                                Some(&error.to_string()),
                            );
                            let _ = hooks.invoke_hook("on_stream_end", payload).await;
                        }
                    }
                    return Err(adapter("model")(error));
                }
            };
            if let Some(usage) = output.usage {
                total_input_tokens = total_input_tokens.saturating_add(input_tokens_of(usage));
            }
            if !output.reasoning_emitted {
                let reasoning = match &reply {
                    ModelReply::Text { reasoning, .. }
                    | ModelReply::ToolCalls { reasoning, .. }
                    | ModelReply::Truncated { reasoning, .. } => reasoning,
                };
                let text = hermes_contracts::reasoning::reasoning_text(reasoning);
                if !text.is_empty() {
                    output.push_reasoning(text).await?;
                }
            }
            match reply {
                ModelReply::Text { chunks, reasoning } => {
                    let chunk_text = chunks.concat();
                    let has_streamed = !output.response.trim().is_empty();
                    let visible = if output.response.is_empty() {
                        chunk_text.clone()
                    } else if chunk_text.is_empty() {
                        output.response.clone()
                    } else {
                        format!("{}{}", output.response, chunk_text)
                    };
                    let inline_thinking = empty::has_inline_thinking(&visible);
                    if visible.trim().is_empty() {
                        let route = model.billing_route();
                        let observation = empty::EmptyObservation {
                            model: route
                                .as_ref()
                                .map(|route| route.model.clone())
                                .unwrap_or_default(),
                            provider: route
                                .as_ref()
                                .map(|route| {
                                    if route.provider.is_empty() {
                                        route.base_url.clone()
                                    } else {
                                        route.provider.clone()
                                    }
                                })
                                .unwrap_or_default(),
                            finish_reason: "stop".to_owned(),
                            usage: output.usage,
                            estimated_cost_usd: empty::estimate_attempt_cost(
                                route.as_ref(),
                                output.usage.as_ref(),
                            ),
                            reasoning_only: !reasoning.is_empty(),
                            inline_thinking,
                            after_tool: transcript
                                .iter()
                                .rev()
                                .take(5)
                                .any(|message| matches!(message, Message::Tool { .. })),
                        };
                        match empty_ladder.observe(observation) {
                            empty::EmptyAction::Retry { hint, delay, .. } => {
                                if !delay.is_zero() {
                                    let slept = policy.clock.sleep(delay);
                                    tokio::pin!(slept);
                                    tokio::select! {
                                        biased;
                                        () = cancel.cancelled() => return Err(TurnError::Cancelled),
                                        () = &mut deadline => return Err(TurnError::Deadline),
                                        () = &mut slept => {}
                                    }
                                }
                                pending_hint = hint;
                                continue;
                            }
                            empty::EmptyAction::Terminal { .. } => return Err(TurnError::Empty),
                        }
                    }
                    empty_ladder.reset();
                    let mut final_response = visible.clone();
                    let stripped = truncation::strip_think_blocks(&final_response);
                    let stripped = stripped.trim();
                    if policy.repetition_guard
                        && !final_response.contains("Repetition Detected")
                        && stripped.chars().count() >= repetition::STOP_PATH_MIN_CHARS
                        && repetition::is_runaway_repetition(stripped)
                    {
                        final_response = prompts::repetition_stopped();
                    }
                    if let Some(ladder) = truncation_ladder.as_ref()
                        && ladder.has_partial()
                    {
                        final_response = ladder.stitch(&final_response);
                    }
                    let changed = final_response != visible;
                    if !has_streamed {
                        if changed {
                            if !final_response.is_empty() {
                                output.push(final_response.clone()).await?;
                            }
                        } else {
                            for delta in chunks {
                                output.push(delta).await?;
                            }
                        }
                    }
                    let prompt_tokens = output.prompt_tokens;
                    let usage = output.usage;
                    truncation_ladder = None;
                    request_tail.clear();
                    output_cap = None;
                    model.set_max_output_tokens(base_output_cap);
                    break (
                        ModelStep::Text(final_response, reasoning),
                        prompt_tokens,
                        usage,
                    );
                }
                ModelReply::ToolCalls {
                    calls,
                    content,
                    reasoning,
                } => {
                    let has_streamed = !output.response.trim().is_empty();
                    let reply_content = content.filter(|text| !text.trim().is_empty());
                    let stitched = truncation_ladder
                        .as_ref()
                        .filter(|ladder| ladder.has_partial())
                        .map(|ladder| {
                            let base = if has_streamed {
                                output.response.clone()
                            } else {
                                reply_content.clone().unwrap_or_default()
                            };
                            ladder.stitch(&base)
                        });
                    let final_content = stitched.clone().or(reply_content);
                    if let Some(content) = final_content.as_deref()
                        && !has_streamed
                    {
                        output.push(content.to_owned()).await?;
                    }
                    let visible_content = if !output.response.trim().is_empty() {
                        Some(output.response)
                    } else {
                        final_content
                    };
                    if let (Some(hooks), Some(base), Some(text)) =
                        (hooks, stream_base.as_ref(), visible_content.as_deref())
                        && !text.trim().is_empty()
                    {
                        let payload = crate::native_hooks::build_interim_message_payload(
                            base,
                            text,
                            has_streamed,
                        );
                        let _ = hooks.invoke_hook("on_interim_message", payload).await;
                    }
                    let prompt_tokens = output.prompt_tokens;
                    let usage = output.usage;
                    empty_ladder.reset();
                    truncation_ladder = None;
                    request_tail.clear();
                    output_cap = None;
                    model.set_max_output_tokens(base_output_cap);
                    break (
                        ModelStep::Tools {
                            calls,
                            content: visible_content,
                            reasoning,
                        },
                        prompt_tokens,
                        usage,
                    );
                }
                ModelReply::Truncated {
                    text,
                    tool_calls,
                    reasoning,
                } => {
                    let fragment = text.clone();
                    let ladder = truncation_ladder.get_or_insert_with(|| {
                        truncation::TruncationLadder::new(policy.truncation.clone())
                    });
                    let action = ladder.handle(
                        truncation::TruncatedReply {
                            text,
                            tool_calls,
                            reasoning,
                        },
                        output.prompt_tokens,
                        context_length,
                    );
                    match action {
                        truncation::TruncationAction::ContinueText { nudge } => {
                            if !fragment.trim().is_empty() {
                                request_tail.push(Message::Assistant {
                                    content: fragment,
                                    reasoning: Vec::new(),
                                });
                            }
                            request_tail.push(Message::User {
                                content: nudge.to_owned(),
                            });
                            continue;
                        }
                        truncation::TruncationAction::RetryToolCall { output_cap: cap } => {
                            output_cap = Some(cap);
                            continue;
                        }
                        truncation::TruncationAction::Finish { response } => {
                            let has_streamed = !output.response.trim().is_empty();
                            if !has_streamed && !response.is_empty() {
                                output.push(response.clone()).await?;
                            }
                            let prompt_tokens = output.prompt_tokens;
                            let usage = output.usage;
                            empty_ladder.reset();
                            truncation_ladder = None;
                            request_tail.clear();
                            output_cap = None;
                            model.set_max_output_tokens(base_output_cap);
                            break (ModelStep::Text(response, Vec::new()), prompt_tokens, usage);
                        }
                    }
                }
            }
        };
        if let Some(usage) = usage {
            let record = pricing::usage_record(model.billing_route().as_ref(), usage);
            // Durable accounting must not fail an otherwise complete model call.
            let _ = session.record_usage(&record).await;
        }
        if let Some(prompt_tokens) = prompt_tokens {
            last_prompt_tokens = Some(prompt_tokens);
        }
        // The provider's real prompt size judges whether the last compaction was effective.
        if let (Some(policy), Some(prompt_tokens)) = (&limits.compaction, prompt_tokens) {
            guard.apply_real_prompt(prompt_tokens, policy.threshold_tokens());
            persist_guard(session, &guard, &mut saved_guard).await?;
        }
        match outcome {
            ModelStep::Text(mut response, reasoning) => {
                if let Some(hooks) = hooks
                    && !response.is_empty()
                {
                    let payload = serde_json::json!({
                        "response_text": response,
                        "session_id": session.id().as_str(),
                        "model": serde_json::Value::Null,
                        "platform": "native",
                    });
                    let results = hooks.invoke_hook("transform_llm_output", payload).await;
                    if let Some(rewrite) = results.iter().find_map(|value| {
                        value
                            .as_str()
                            .filter(|text| !text.is_empty())
                            .map(str::to_owned)
                    }) {
                        response = rewrite;
                    }
                }
                // Verify-on-stop: when the model stops right after editing code without fresh
                // passing verification evidence, append the candidate answer plus a synthetic
                // user nudge to the next request and continue the turn. Bounded by the host's
                // nudge attempts and by remaining model-call budget; on the last allowed call we
                // commit the candidate instead of consuming a budget error. After verify-on-stop
                // declines, a `pre_verify` hook may keep the turn going (bounded by
                // `agent.max_verify_nudges`).
                if iteration + 1 < limits.max_model_calls {
                    let nudge = tools
                        .verification_stop_nudge(session.id().as_str(), verification_stop_nudges);
                    if let Some(nudge) = nudge {
                        verification_stop_nudges += 1;
                        request_tail.push(Message::Assistant {
                            content: response,
                            reasoning,
                        });
                        request_tail.push(Message::User { content: nudge });
                        continue;
                    }
                    let changed_paths = tools.turn_changed_paths();
                    let max_verify_nudges = tools.max_verify_nudges();
                    if pre_verify_nudges < max_verify_nudges
                        && !changed_paths.is_empty()
                        && let Some(hooks) = hooks
                    {
                        let model_name = model
                            .billing_route()
                            .map(|route| route.model)
                            .unwrap_or_default();
                        let payload = serde_json::json!({
                            "session_id": session.id().as_str(),
                            "platform": tools.hook_platform(),
                            "model": model_name,
                            "coding": tools.verify_coding_context(),
                            "attempt": pre_verify_nudges,
                            "final_response": response,
                            "changed_paths": changed_paths,
                        });
                        let results = hooks.invoke_hook("pre_verify", payload).await;
                        if let Some(nudge) =
                            crate::native_hooks::pre_verify_continue_message(&results)
                        {
                            pre_verify_nudges += 1;
                            request_tail.push(Message::Assistant {
                                content: response,
                                reasoning,
                            });
                            request_tail.push(Message::User { content: nudge });
                            continue;
                        }
                    }
                }
                let message = Message::Assistant {
                    content: response.clone(),
                    reasoning: policy.redact_reasoning(reasoning),
                };
                session
                    .append(std::slice::from_ref(&message))
                    .await
                    .map_err(adapter("commit turn"))?;
                // Upstream `finalize_turn` post-turn micro-compaction: absorb the oldest
                // uncompacted exchange into the rolling summary. Off by default (each pass
                // rewrites the prompt prefix), skipped under checkpoint_required, and bounded:
                // failures never fail the committed turn.
                if let Some(policy) = &limits.compaction
                    && policy.micro_compact
                    && !policy.checkpoint_required
                {
                    let mut view = transcript.clone();
                    view.push(message.clone());
                    let original_tokens = compaction::estimate_messages_tokens(&view);
                    let mut micro = compaction::micro::MicroCompaction::new(policy.micro_config());
                    micro.hydrate_from_guard(&guard);
                    let session_ref: &mut _ = &mut *session;
                    let model_ref: &mut _ = &mut *model;
                    let cancel_ref: &CancellationToken = &cancel;
                    let deadline_ref = deadline.as_mut();
                    let outcome = micro
                        .pass_async(&view, policy, |request| async move {
                            match summarize_on_route(
                                session_ref,
                                model_ref,
                                SummaryRoute::Configured,
                                &request.messages,
                                cancel_ref,
                                deadline_ref,
                            )
                            .await
                            {
                                Ok(Ok(text)) => Some(text),
                                _ => None,
                            }
                        })
                        .await;
                    if let Some(rewritten) =
                        compaction::micro::MicroCompaction::outcome_messages(&outcome)
                        && rewritten != view.as_slice()
                        && compaction::estimate_messages_tokens(rewritten) < original_tokens
                    {
                        let covered = stored_base + (view.len() - view_base);
                        let record = compaction::Compaction {
                            covered,
                            messages: rewritten.to_vec(),
                        };
                        // Best effort, like the fork's finalizer: keep the durable view unchanged
                        // when the store rejects the replacement.
                        if session.save_compaction(&record).await.is_ok() {
                            if let Some(hooks) = hooks {
                                let after_tokens = compaction::estimate_messages_tokens(rewritten);
                                let messages_removed = view.len().saturating_sub(rewritten.len());
                                let payload = crate::native_hooks::build_post_compaction_payload(
                                    session.id().as_str(),
                                    "",
                                    "micro_summarize",
                                    "between_turns",
                                    Some(original_tokens),
                                    Some(after_tokens),
                                    Some(messages_removed),
                                );
                                let _ = hooks.invoke_hook("post_compaction", payload).await;
                            }
                            micro.store_into_guard(&mut guard);
                            persist_guard(session, &guard, &mut saved_guard).await?;
                        }
                    } else if matches!(
                        outcome,
                        compaction::micro::MicroOutcome::SummarizeFailed { .. }
                            | compaction::micro::MicroOutcome::ExchangeSkipped { .. }
                            | compaction::micro::MicroOutcome::Cadence
                    ) {
                        micro.store_into_guard(&mut guard);
                        persist_guard(session, &guard, &mut saved_guard).await?;
                    }
                }
                return Ok(CommittedTurn {
                    session_id: session.id().clone(),
                    response,
                });
            }
            ModelStep::Tools {
                calls,
                content,
                reasoning,
            } => {
                if calls.is_empty()
                    || calls
                        .iter()
                        .any(|call| call.id.is_empty() || !call_ids.insert(call.id.clone()))
                {
                    return Err(TurnError::InvalidCall);
                }
                let intent = Message::AssistantToolCalls {
                    calls: calls.clone(),
                    content,
                    reasoning: policy.redact_reasoning(reasoning),
                };
                let calls = prepare_tools(calls, tools)?;
                session
                    .append(std::slice::from_ref(&intent))
                    .await
                    .map_err(adapter("save tool intent"))?;
                transcript.push(intent);
                execute_tools(
                    calls,
                    tools,
                    session,
                    &mut transcript,
                    &events,
                    &cancel,
                    deadline.as_mut(),
                    hooks,
                )
                .await?;
                deliver_steer(session, steer, &mut transcript).await?;
            }
        }
    }

    Err(TurnError::Budget)
}

/// Puts drained steer text back unless the durable write completed, so a failed or dropped
/// (cancelled) append never loses guidance.
struct SteerHold<'a> {
    queue: &'a SteerQueue,
    text: Option<String>,
}

impl Drop for SteerHold<'_> {
    fn drop(&mut self) {
        if let Some(text) = self.text.take() {
            self.queue.restore(text);
        }
    }
}

/// Store queued steer text as its own marker-wrapped user row after the newest tool result.
async fn deliver_steer(
    session: &mut (impl Session + ?Sized),
    steer: Option<&SteerQueue>,
    transcript: &mut Vec<Message>,
) -> Result<(), TurnError> {
    let Some(queue) = steer else { return Ok(()) };
    let Some(text) = queue.drain() else {
        return Ok(());
    };
    let message = Message::User {
        content: steer_message(&text),
    };
    let mut hold = SteerHold {
        queue,
        text: Some(text),
    };
    session
        .append(std::slice::from_ref(&message))
        .await
        .map_err(adapter("save steer input"))?;
    hold.text = None;
    transcript.push(message);
    Ok(())
}

fn pending_tools(tail: &[Message]) -> Result<Vec<ToolCall>, TurnError> {
    if matches!(tail.last(), Some(Message::Assistant { .. })) {
        return Ok(Vec::new());
    }
    let Some((index, calls)) =
        tail.iter()
            .enumerate()
            .rev()
            .find_map(|(index, message)| match message {
                Message::AssistantToolCalls { calls, .. } => Some((index, calls)),
                _ => None,
            })
    else {
        return Ok(Vec::new());
    };
    let results = &tail[index + 1..];
    let mut call_ids = HashSet::with_capacity(calls.len());
    if calls.iter().any(|call| !call_ids.insert(call.id.as_str())) || results.len() > calls.len() {
        return Err(TurnError::InvalidToolHistory);
    }
    if results.len() == calls.len() {
        let mut result_ids = HashSet::with_capacity(results.len());
        for result in results {
            let Message::Tool { tool_call_id, .. } = result else {
                return Err(TurnError::InvalidToolHistory);
            };
            if !result_ids.insert(tool_call_id.as_str()) {
                return Err(TurnError::InvalidToolHistory);
            }
        }
        if result_ids != call_ids {
            return Err(TurnError::InvalidToolHistory);
        }
        return Ok(Vec::new());
    }
    if results.iter().zip(calls).any(|(result, call)| {
        !matches!(result, Message::Tool { tool_call_id, .. } if tool_call_id == &call.id)
    }) {
        return Err(TurnError::InvalidToolHistory);
    }
    Ok(calls[results.len()..].to_vec())
}

fn prepare_tools(
    calls: Vec<ToolCall>,
    tools: &(impl ToolDispatcher + ?Sized),
) -> Result<Vec<(ToolCall, ToolPreparation)>, TurnError> {
    calls
        .into_iter()
        .map(|call| {
            let preparation = tools.prepare(&call).map_err(adapter("tool"))?;
            Ok((call, preparation))
        })
        .collect()
}

struct PreToolDirective {
    block: Option<String>,
    approve: Option<String>,
    modified_args: Option<serde_json::Value>,
}

fn parse_pre_tool_results(
    results: &[serde_json::Value],
    original_args: &serde_json::Value,
) -> PreToolDirective {
    let mut directive = PreToolDirective {
        block: None,
        approve: None,
        modified_args: None,
    };
    let mut merged = original_args.as_object().cloned();
    for result in results {
        let Some(object) = result.as_object() else {
            continue;
        };
        match object.get("action").and_then(serde_json::Value::as_str) {
            Some("modify") => {
                if let Some(partial) = object.get("args").and_then(serde_json::Value::as_object)
                    && !partial.is_empty()
                {
                    let target = merged.get_or_insert_with(serde_json::Map::new);
                    for (key, value) in partial {
                        target.insert(key.clone(), value.clone());
                    }
                    directive.modified_args = merged.clone().map(serde_json::Value::Object);
                }
            }
            Some("block") => {
                let message = object
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|message| !message.is_empty());
                if let Some(message) = message {
                    return PreToolDirective {
                        block: Some(message.to_owned()),
                        approve: None,
                        modified_args: directive.modified_args,
                    };
                }
            }
            Some("approve") if directive.approve.is_none() => {
                directive.approve = Some(
                    object
                        .get("message")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
            _ => {}
        }
    }
    directive
}

#[allow(clippy::too_many_arguments)]
async fn emit_post_tool(
    hooks: Option<&dyn TurnHooks>,
    session_id: &str,
    call: &ToolCall,
    args: &serde_json::Value,
    result: &str,
    status: &str,
    error_type: Option<&str>,
    error_message: Option<&str>,
    duration_ms: u128,
) {
    let Some(hooks) = hooks else { return };
    let payload = serde_json::json!({
        "session_id": session_id,
        "tool_call_id": call.id,
        "tool_name": call.name,
        "args": args,
        "result": result,
        "status": status,
        "error_type": error_type,
        "error_message": error_message,
        "duration_ms": duration_ms.min(u64::MAX as u128),
        "platform": "native",
    });
    let _ = hooks.invoke_hook("post_tool_call", payload).await;
}

#[allow(clippy::too_many_arguments)]
async fn record_blocked_tool_result(
    call: &ToolCall,
    reason: &str,
    status: &str,
    session: &mut (impl Session + ?Sized),
    transcript: &mut Vec<Message>,
    events: &mpsc::Sender<TurnEvent>,
    cancel: &CancellationToken,
    deadline: &mut Pin<&mut Sleep>,
    hooks: Option<&dyn TurnHooks>,
    session_id: &str,
    started_at: std::time::Instant,
) -> Result<(), TurnError> {
    let content = match serde_json::from_str::<serde_json::Value>(reason) {
        Ok(value) if value.get("error").is_some() && value.get("argument_paths").is_some() => {
            reason.to_owned()
        }
        _ => serde_json::json!({ "error": reason }).to_string(),
    };
    let result = Message::Tool {
        tool_call_id: call.id.clone(),
        content: content.clone(),
        effect_disposition: Some(EffectDisposition::None),
    };
    session
        .append(std::slice::from_ref(&result))
        .await
        .map_err(adapter("save blocked tool result"))?;
    transcript.push(result);
    let blocked = emit(
        events,
        TurnEvent::ToolBlocked {
            id: call.id.clone(),
        },
    );
    tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(TurnError::Cancelled),
        () = &mut *deadline => return Err(TurnError::Deadline),
        result = blocked => result?,
    }
    emit_post_tool(
        hooks,
        session_id,
        call,
        &call.arguments,
        &content,
        status,
        Some("plugin_block"),
        Some(reason),
        started_at.elapsed().as_millis(),
    )
    .await;
    Ok(())
}

/// Run one approval decision through the observer-only `pre_approval_request` /
/// `post_approval_response` hooks while preserving cancellation/deadline handling and the
/// decision itself untouched.
async fn approve_external_with_hooks(
    tools: &(impl ToolDispatcher + ?Sized),
    session: &SessionId,
    call: &ToolCall,
    hooks: Option<&dyn TurnHooks>,
    cancel: &CancellationToken,
    mut deadline: Pin<&mut Sleep>,
) -> Result<ApprovalDecision, TurnError> {
    let base_payload = hooks.map(|_| {
        let details = tools.approval_hook_details(call);
        crate::native_hooks::build_approval_request_payload(
            session.as_str(),
            call,
            details.as_ref(),
            &tools.approval_hook_surface(),
        )
    });
    if let (Some(hooks), Some(payload)) = (hooks, base_payload.as_ref()) {
        let _ = hooks
            .invoke_hook("pre_approval_request", payload.clone())
            .await;
    }
    let decision = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(TurnError::Cancelled),
        () = &mut deadline => return Err(TurnError::Deadline),
        decision = tools.approve_external(session, call) => decision,
    };
    if let (Some(hooks), Some(payload)) = (hooks, base_payload.as_ref()) {
        let payload = crate::native_hooks::build_approval_response_payload(
            payload,
            crate::native_hooks::approval_decision_choice(&decision),
            "native",
        );
        let _ = hooks.invoke_hook("post_approval_response", payload).await;
    }
    Ok(decision)
}

#[allow(clippy::too_many_arguments)]
async fn execute_tools(
    calls: Vec<(ToolCall, ToolPreparation)>,
    tools: &(impl ToolDispatcher + ?Sized),
    session: &mut (impl Session + ?Sized),
    transcript: &mut Vec<Message>,
    events: &mpsc::Sender<TurnEvent>,
    cancel: &CancellationToken,
    mut deadline: Pin<&mut Sleep>,
    hooks: Option<&dyn TurnHooks>,
) -> Result<(), TurnError> {
    let session_id = session.id().as_str().to_owned();
    for (mut call, preparation) in calls {
        let started_at = std::time::Instant::now();
        let mut preparation = preparation;
        if let Some(hooks) = hooks {
            // Request middleware may rewrite the effective arguments before the policy-focused
            // pre_tool_call hooks, approval and execution see them.
            let payload = serde_json::json!({
                "session_id": session_id,
                "tool_call_id": call.id,
                "tool_name": call.name,
                "args": call.arguments,
                "original_args": call.arguments,
                "platform": "native",
            });
            let updated = hooks.apply_middleware("tool_request", payload).await;
            let args_changed = updated
                .get("args")
                .is_some_and(|args| args != &call.arguments);
            if let Some(args) = updated.get("args") {
                call.arguments = args.clone();
            }
            let mut modified = args_changed;
            let pre_payload = serde_json::json!({
                "session_id": session_id,
                "tool_call_id": call.id,
                "tool_name": call.name,
                "args": call.arguments,
                "platform": "native",
            });
            let results = hooks.invoke_hook("pre_tool_call", pre_payload).await;
            let directive = parse_pre_tool_results(&results, &call.arguments);
            if let Some(modified_args) = directive.modified_args
                && modified_args != call.arguments
            {
                call.arguments = modified_args;
                modified = true;
            }
            if let Some(message) = directive.block {
                record_blocked_tool_result(
                    &call,
                    &message,
                    "blocked",
                    session,
                    transcript,
                    events,
                    cancel,
                    &mut deadline,
                    Some(hooks),
                    &session_id,
                    started_at,
                )
                .await?;
                continue;
            }
            if let Some(approve_message) = directive.approve {
                let decision = approve_external_with_hooks(
                    tools,
                    session.id(),
                    &call,
                    Some(hooks),
                    cancel,
                    deadline.as_mut(),
                )
                .await?;
                if let Some(reason) = approval_refusal(decision) {
                    let reason = if approve_message.trim().is_empty() {
                        reason.to_owned()
                    } else {
                        format!("{approve_message}: {reason}")
                    };
                    record_blocked_tool_result(
                        &call,
                        &reason,
                        "blocked",
                        session,
                        transcript,
                        events,
                        cancel,
                        &mut deadline,
                        Some(hooks),
                        &session_id,
                        started_at,
                    )
                    .await?;
                    continue;
                }
            }
            if modified {
                preparation = tools.prepare(&call).map_err(adapter("tool"))?;
            }
        }
        let authorized = match preparation {
            ToolPreparation::Ready(ToolEffect::External) => {
                let decision = approve_external_with_hooks(
                    tools,
                    session.id(),
                    &call,
                    hooks,
                    cancel,
                    deadline.as_mut(),
                )
                .await?;
                match approval_refusal(decision) {
                    Some(reason) => Err(reason.to_owned()),
                    None => Ok(ToolEffect::External),
                }
            }
            ToolPreparation::Ready(effect) => Ok(effect),
            ToolPreparation::Blocked(reason) => Err(reason),
        };
        let effect = match authorized {
            Ok(effect) => effect,
            Err(reason) => {
                record_blocked_tool_result(
                    &call,
                    &reason,
                    "blocked",
                    session,
                    transcript,
                    events,
                    cancel,
                    &mut deadline,
                    hooks,
                    &session_id,
                    started_at,
                )
                .await?;
                continue;
            }
        };
        let started = emit(
            events,
            TurnEvent::ToolStarted {
                id: call.id.clone(),
                name: call.name.clone(),
            },
        );
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(TurnError::Cancelled),
            () = &mut deadline => return Err(TurnError::Deadline),
            result = started => result?,
        }
        if matches!(effect, ToolEffect::External) {
            session
                .start_tool(&call.id)
                .await
                .map_err(adapter("save tool checkpoint"))?;
        }
        let invoked = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(TurnError::Cancelled),
            () = &mut deadline => return Err(TurnError::Deadline),
            result = tools.invoke(&call, transcript) => result,
        };
        let content = match invoked {
            Ok(result) => {
                emit_post_tool(
                    hooks,
                    &session_id,
                    &call,
                    &call.arguments,
                    &result,
                    "ok",
                    None,
                    None,
                    started_at.elapsed().as_millis(),
                )
                .await;
                if let Some(hooks) = hooks {
                    let payload = serde_json::json!({
                        "session_id": session_id,
                        "tool_call_id": call.id,
                        "tool_name": call.name,
                        "args": call.arguments,
                        "result": result,
                        "status": "ok",
                        "duration_ms": started_at.elapsed().as_millis().min(u64::MAX as u128),
                        "platform": "native",
                    });
                    let transformed = hooks.invoke_hook("transform_tool_result", payload).await;
                    transformed
                        .into_iter()
                        .find_map(|value| value.as_str().map(str::to_owned))
                        .unwrap_or(result)
                } else {
                    result
                }
            }
            Err(error) => {
                let message = error.to_string();
                emit_post_tool(
                    hooks,
                    &session_id,
                    &call,
                    &call.arguments,
                    "",
                    "error",
                    None,
                    Some(&message),
                    started_at.elapsed().as_millis(),
                )
                .await;
                return Err(adapter("tool")(error));
            }
        };
        let result = Message::Tool {
            tool_call_id: call.id.clone(),
            content,
            effect_disposition: None,
        };
        match effect {
            ToolEffect::ReplaySafe => session.append(std::slice::from_ref(&result)).await,
            ToolEffect::External => session.finish_tool(&result).await,
        }
        .map_err(adapter("save tool result"))?;
        transcript.push(result);
        let finished = emit(events, TurnEvent::ToolFinished { id: call.id });
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(TurnError::Cancelled),
            () = &mut deadline => return Err(TurnError::Deadline),
            result = finished => result?,
        }
    }
    Ok(())
}

fn approval_refusal(decision: ApprovalDecision) -> Option<&'static str> {
    decision.refusal()
}

async fn emit(events: &mpsc::Sender<TurnEvent>, event: TurnEvent) -> Result<(), TurnError> {
    events.send(event).await.map_err(|_| TurnError::Cancelled)
}

#[cfg(test)]
mod pending_tool_history_tests {
    use super::*;
    use serde_json::json;

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: "lookup".to_owned(),
            arguments: json!({"query": id}),
        }
    }

    fn result(id: &str) -> Message {
        Message::Tool {
            tool_call_id: id.to_owned(),
            content: format!("result for {id}"),
            effect_disposition: None,
        }
    }

    fn history(calls: Vec<ToolCall>, results: Vec<Message>) -> Vec<Message> {
        let mut messages = vec![Message::AssistantToolCalls {
            reasoning: Vec::new(),
            calls,
            content: Some("checking".to_owned()),
        }];
        messages.extend(results);
        messages
    }

    #[test]
    fn completed_batches_accept_any_result_order_and_do_not_remain_pending() {
        let tail = history(vec![call("a"), call("b")], vec![result("b"), result("a")]);
        assert!(pending_tools(&tail).unwrap().is_empty());
    }

    #[test]
    fn pending_batches_require_the_ordered_result_prefix() {
        let tail = history(vec![call("a"), call("b")], vec![result("a")]);
        assert_eq!(pending_tools(&tail).unwrap(), vec![call("b")]);

        let reordered = history(vec![call("a"), call("b")], vec![result("b")]);
        assert!(matches!(
            pending_tools(&reordered),
            Err(TurnError::InvalidToolHistory)
        ));
    }

    #[test]
    fn completed_batches_require_exact_unique_call_and_result_ids() {
        let missing = history(vec![call("a"), call("b")], vec![result("a"), result("c")]);
        assert!(matches!(
            pending_tools(&missing),
            Err(TurnError::InvalidToolHistory)
        ));

        let duplicate_result = history(vec![call("a"), call("b")], vec![result("a"), result("a")]);
        assert!(matches!(
            pending_tools(&duplicate_result),
            Err(TurnError::InvalidToolHistory)
        ));

        let duplicate_calls = history(vec![call("a"), call("a")], vec![result("a"), result("a")]);
        assert!(matches!(
            pending_tools(&duplicate_calls),
            Err(TurnError::InvalidToolHistory)
        ));
    }
}

#[cfg(test)]
mod steer_queue_tests {
    use super::*;

    #[test]
    fn steers_join_in_order_and_blank_text_is_refused() {
        let queue = SteerQueue::default();
        assert!(!queue.push("  \n"));
        assert!(queue.push(" one "));
        assert!(queue.push("two"));
        assert_eq!(queue.drain().as_deref(), Some("one\ntwo"));
        assert_eq!(queue.drain(), None);
        queue.restore("kept".to_owned());
        assert!(queue.push("later"));
        assert_eq!(queue.drain().as_deref(), Some("kept\nlater"));
    }

    #[test]
    fn the_marker_wraps_the_guidance() {
        let text = steer_message("go left");
        assert!(text.starts_with("[OUT-OF-BAND USER MESSAGE \u{2014} "));
        assert!(text.ends_with("\ngo left\n[/OUT-OF-BAND USER MESSAGE]"));
    }
}
