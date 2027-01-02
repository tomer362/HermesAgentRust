//! Line-oriented interactive `hermes chat` (no `-q`).
//!
//! This is not upstream's prompt_toolkit TUI: it reads one user turn per stdin
//! line until EOF or `/exit`, keeps a single session across turns, and asks for
//! tool approval with the classic CLI's plain `input()` prompt
//! (`approval/prompt.py::_ask_human`, strings from `locales/en.yaml`).

use std::collections::VecDeque;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use async_trait::async_trait;
use hermes_config::document as doc;
use hermes_contracts::{Message, SessionId, ToolCall};
use hermes_runtime::approval::{
    ApprovalPrompt, ApprovalRequest, ApprovalScope, PromptChoice, SessionApprovals,
};
use hermes_runtime::automation::{IdleWake, IdleWakeKind, poll_idle};
use hermes_runtime::clock::SystemClock;
use hermes_runtime::compaction::CompactionPolicy;
use hermes_runtime::goal::{GoalManager, SystemGateRunner, UnavailableGoalJudge};
use hermes_runtime::heartbeat::{HeartbeatManager, dispatch_heartbeat_command};
use hermes_runtime::loops::{LoopConfig, LoopManager, dispatch_loop_command};
use hermes_runtime::state_meta::StateMetaStore;
use hermes_runtime::subagent::BackgroundSubagentRegistry;
use hermes_runtime::{
    AdapterError, ApprovalDecision, Model, Session, SummaryRoute, ToolDispatcher, ToolPreparation,
};
use hermes_sqlite::{
    SessionFilters, SessionListingEntry, SessionNotFound, SessionTargetLookup,
    SqliteApprovalGrants, SqliteSession, list_sessions, lookup_session_target,
};
use tokio::sync::{Mutex, mpsc};

use hermes_providers::ChatModel;
use hermes_providers::auxiliary_client::AuxiliaryTaskClient;
use hermes_tools::{PromptIdentity, Tools};

/// Human waits do not count against the turn deadline upstream; this port has no
/// pause for them, so an interactive turn gets a deadline no approval can reach.
const TURN_TIMEOUT: Duration = Duration::from_secs(3600);

/// Lines read from stdin by a detached thread, so a prompt that times out can
/// be dropped without a blocked read swallowing the next line.
type Lines = Arc<Mutex<mpsc::UnboundedReceiver<String>>>;

fn spawn_reader() -> Lines {
    let (sender, receiver) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            let mut line = String::new();
            match input.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if sender.send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });
    Arc::new(Mutex::new(receiver))
}

struct StdinPrompt {
    lines: Lines,
}

/// Best-effort MCP `notifications/progress` printer for the line REPL. Messages arrive
/// redacted/bounded from the MCP parser; progress notifications never enter the transcript.
struct StdinProgress;

impl hermes_tools::mcp::ProgressHandler for StdinProgress {
    fn on_progress(&self, update: &hermes_tools::mcp::ProgressUpdate) {
        let label = update.message.as_deref().map(str::to_owned).or_else(|| {
            update.total.filter(|total| *total > 0.0).map(|total| {
                format!(
                    "{:.0}%",
                    (update.progress / total * 100.0).clamp(0.0, 100.0)
                )
            })
        });
        let Some(label) = label else { return };
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "  \u{2026} {label}");
        let _ = stdout.flush();
    }
}

/// The plain-REPL `clarify` surface: numbered choices, an `Other` free-text path,
/// multi-select tokens, and one line per question. EOF is a cancelled form.
struct StdinClarifyPrompt {
    lines: Lines,
}

#[async_trait]
impl hermes_tools::clarify::ClarifyPrompt for StdinClarifyPrompt {
    async fn ask(
        &self,
        questions: &[hermes_tools::clarify::ClarifyQuestion],
    ) -> hermes_tools::clarify::ClarifyReply {
        use std::collections::HashMap;
        let mut answers = HashMap::new();
        print_clarify_header();
        for question in questions {
            print_clarify_question(question);
            let Some(line) = self.lines.lock().await.recv().await else {
                return hermes_tools::clarify::ClarifyReply {
                    answers,
                    outcome: "cancelled".to_owned(),
                    notice: None,
                };
            };
            let line = line.trim().to_owned();
            if line.eq_ignore_ascii_case("cancel") || line.eq_ignore_ascii_case("/cancel") {
                return hermes_tools::clarify::ClarifyReply {
                    answers,
                    outcome: "cancelled".to_owned(),
                    notice: None,
                };
            }
            let answer = if line.is_empty() {
                None
            } else if let Some(choices) = &question.choices_offered {
                Some(parse_clarify_choice(&line, choices, question.multi_select))
            } else {
                Some(line)
            };
            answers.insert(question.qid.clone(), answer);
        }
        hermes_tools::clarify::ClarifyReply {
            answers,
            outcome: "submitted".to_owned(),
            notice: None,
        }
    }
}

fn print_clarify_header() {
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "\n  \u{2753} Clarify");
    let _ = stdout.flush();
}

fn print_clarify_question(question: &hermes_tools::clarify::ClarifyQuestion) {
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "\n  {}", question.question);
    if let Some(choices) = &question.choices {
        for (index, choice) in choices.iter().enumerate() {
            let _ = writeln!(stdout, "    {}. {}", index + 1, choice);
        }
        let _ = writeln!(
            stdout,
            "    {}. Other (type your answer)",
            choices.len() + 1
        );
        let hint = if question.multi_select {
            "  Choice [numbers/labels, comma-separated]: "
        } else {
            "  Choice [number/label, or type your answer]: "
        };
        let _ = write!(stdout, "{hint}");
    } else {
        let _ = write!(stdout, "  Answer: ");
    }
    let _ = stdout.flush();
}

/// A picked choice: a 1-based number, a label (case-insensitive, `(Recommended)` ignored),
/// or free text. Multi-select accepts comma-separated numbers/labels and returns a JSON array.
fn parse_clarify_choice(input: &str, choices: &[String], multi: bool) -> String {
    let pick = |token: &str| -> String {
        let token = token.trim();
        if let Ok(number) = token.parse::<usize>()
            && number >= 1
            && number <= choices.len()
        {
            return choices[number - 1].clone();
        }
        choices
            .iter()
            .find(|choice| {
                choice
                    .trim_end_matches(hermes_tools::clarify::RECOMMENDED_LABEL)
                    .trim()
                    .eq_ignore_ascii_case(token)
            })
            .cloned()
            .unwrap_or_else(|| token.to_owned())
    };
    if !multi {
        return pick(input);
    }
    let tokens: Vec<String> = if input.contains(',') {
        input.split(',').map(&pick).collect()
    } else if input
        .split_whitespace()
        .all(|token| token.parse::<usize>().is_ok())
    {
        input.split_whitespace().map(&pick).collect()
    } else {
        vec![pick(input)]
    };
    serde_json::to_string(&tokens).expect("string array serializes")
}

/// Upstream `_CLI_CHOICE_ALIASES` plus the once-only menu's `o,once` / `d,deny`.
fn parse_choice(input: &str, allow_session: bool, allow_permanent: bool) -> PromptChoice {
    let input = input.trim().to_lowercase();
    if !allow_session {
        return match input.as_str() {
            "o" | "once" => PromptChoice::Once,
            _ => PromptChoice::Deny,
        };
    }
    match input.as_str() {
        "o" | "once" => PromptChoice::Once,
        "s" | "session" => PromptChoice::Session,
        "a" | "always" if allow_permanent => PromptChoice::Always,
        "a" | "always" => PromptChoice::Session,
        _ => PromptChoice::Deny,
    }
}

#[async_trait]
impl ApprovalPrompt for StdinPrompt {
    async fn ask(&self, _session: &SessionId, request: &ApprovalRequest<'_>) -> PromptChoice {
        let (allow_session, allow_permanent) = match request.scope {
            ApprovalScope::Once => (false, false),
            ApprovalScope::Session(_) => (true, false),
            ApprovalScope::Permanent(_) => (true, true),
        };
        let (menu, prompt) = match (allow_session, allow_permanent) {
            (false, _) => ("      [o]nce  |  [d]eny", "      Choice [o/D]: "),
            (true, true) => (
                "      [o]nce  |  [s]ession  |  [a]lways  |  [d]eny",
                "      Choice [o/s/a/D]: ",
            ),
            (true, false) => (
                "      [o]nce  |  [s]ession  |  [d]eny",
                "      Choice [o/s/D]: ",
            ),
        };
        {
            let mut stdout = io::stdout().lock();
            let _ = write!(
                stdout,
                "\n  \u{26a0}\u{fe0f}  DANGEROUS COMMAND: {}\n\n{menu}\n\n{prompt}",
                request.description
            );
            let _ = stdout.flush();
        }
        let line = self.lines.lock().await.recv().await;
        let mut stdout = io::stdout().lock();
        let Some(line) = line else {
            // EOF: nobody can answer, which upstream reports as a cancelled prompt.
            let _ = writeln!(stdout, "\n      \u{2717} Cancelled\n");
            return PromptChoice::Unavailable;
        };
        let choice = parse_choice(&line, allow_session, allow_permanent);
        let _ = writeln!(
            stdout,
            "{}\n",
            match choice {
                PromptChoice::Once => "      \u{2713} Allowed once",
                PromptChoice::Session => "      \u{2713} Allowed for this session",
                PromptChoice::Always => "      \u{2713} Added to permanent allowlist",
                PromptChoice::TimedOut | PromptChoice::Unavailable | PromptChoice::Deny => {
                    "      \u{2717} Denied"
                }
            }
        );
        choice
    }
}

/// `format_approval_window`: 300 is "5 minutes", 90 is "90 seconds".
fn window(seconds: u64) -> String {
    let (count, unit) = if seconds != 0 && seconds.is_multiple_of(3600) {
        (seconds / 3600, "hour")
    } else if seconds != 0 && seconds.is_multiple_of(60) {
        (seconds / 60, "minute")
    } else {
        (seconds, "second")
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

fn timeout_notice(timeout: Duration) -> String {
    let seconds = timeout.as_secs();
    format!(
        "\n      \u{23f1} No answer in {} \u{2014} the command was not run. Ask again to retry, or raise the limit: hermes config set approvals.timeout {}\n",
        window(seconds),
        seconds * 3
    )
}

/// Routes approval-gated calls to the stdin prompt, as the gateway wrapper does
/// for its SSE prompt.
struct InteractiveTools {
    inner: Tools,
    approvals: SessionApprovals<'static>,
    /// `/yolo`: the live session's approval bypass (upstream `_session_yolo`).
    session_yolo: Arc<AtomicBool>,
    /// Approval prompt surface for this REPL.
    prompt: Arc<dyn ApprovalPrompt>,
    timeout: Duration,
}

#[async_trait]
impl ToolDispatcher for InteractiveTools {
    fn prepare(&self, call: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        self.inner.prepare(call)
    }

    async fn approve_external(&self, session: &SessionId, call: &ToolCall) -> ApprovalDecision {
        let decision = self.decide(session, call).await;
        if matches!(decision, ApprovalDecision::TimedOut) {
            let mut stdout = io::stdout().lock();
            let _ = writeln!(stdout, "{}", timeout_notice(self.timeout));
            let _ = stdout.flush();
        }
        decision
    }

    fn rebuild_system_prompt(&self) -> Option<String> {
        self.inner.rebuild_system_prompt()
    }

    fn set_cancel(&self, cancel: tokio_util::sync::CancellationToken) {
        self.inner.set_cancel(cancel);
    }

    fn verification_stop_nudge(&self, session_id: &str, attempts: usize) -> Option<String> {
        self.inner.verification_stop_nudge(session_id, attempts)
    }

    fn turn_hooks(&self) -> Option<&dyn hermes_runtime::TurnHooks> {
        self.inner.turn_hooks()
    }

    fn supports_memory_pre_compress_checkpoint(&self) -> bool {
        self.inner.supports_memory_pre_compress_checkpoint()
    }

    fn memory_pre_compress(
        &self,
        messages: &[serde_json::Value],
        evidence: &[serde_json::Value],
        require_checkpoint: bool,
    ) -> Result<String, String> {
        self.inner
            .memory_pre_compress(messages, evidence, require_checkpoint)
    }

    async fn invoke(&self, call: &ToolCall, history: &[Message]) -> Result<String, AdapterError> {
        self.inner.invoke(call, history).await
    }
}

impl InteractiveTools {
    async fn decide(&self, session: &SessionId, call: &ToolCall) -> ApprovalDecision {
        if self.inner.is_terminal(call) {
            let prompt = Some((&self.approvals, self.prompt.as_ref()));
            return self.inner.approve_terminal(session, call, prompt).await;
        }
        if self.inner.uses_native_write_policy(call) {
            return ApprovalDecision::Approved;
        }
        let Some(profile) = self.inner.profile_for_approval(call) else {
            // MCP/plugin/memory tools carry their own approval gate in the inner tool set.
            return self.inner.approve_external(session, call).await;
        };
        // Upstream checks yolo and `approvals.mode: off` before it prompts anyone.
        if self.session_yolo.load(Ordering::Relaxed)
            || hermes_tools::write_file::bypasses_prompt(profile).await
        {
            return ApprovalDecision::Approved;
        }
        let Some(request) = self.inner.external_request(call) else {
            return ApprovalDecision::Unavailable;
        };
        let question = ApprovalRequest {
            tool_name: &request.tool,
            description: &request.description,
            scope: ApprovalScope::Permanent(&request.rule),
        };
        self.approvals
            .decide(session, &question, Some(self.prompt.as_ref()))
            .await
    }
}

pub struct Setup {
    pub root: PathBuf,
    pub session: SqliteSession,
    pub model: ChatModel,
    pub tools: Tools,
    pub max_model_calls: usize,
    pub compaction: Option<CompactionPolicy>,
    pub json: bool,
    /// The named provider the main route uses, when known.
    pub provider: Option<String>,
    /// `--stream`, kept so a `/model` switch builds the same kind of client.
    pub stream: bool,
    /// The post-turn background review (`auxiliary.background_review`).
    pub reviewer: Option<crate::background_review::Reviewer>,
    /// Optional plugin host for plugin-registered slash commands.
    pub plugin_host: Option<Arc<hermes_tools::plugins::PluginHost>>,
    /// Prompt-cache clock/route recorder and warmer timer for this chat.
    pub prompt_cache: Option<hermes_providers::prompt_cache_lifecycle::PromptCacheHost>,
    /// External memory provider manager, when `memory.provider` selects one.
    pub memory_manager: Option<Arc<std::sync::Mutex<hermes_tools::memory_provider::MemoryManager>>>,
    /// Live background subagent registry (interactive sessions support background dispatch
    /// and `/agents` controls; one-shot sessions keep the synchronous joined default).
    pub subagents: Option<Arc<BackgroundSubagentRegistry>>,
    /// Shared MCP interactive context for server-initiated sampling/elicitation prompts.
    pub mcp_context: Option<Arc<hermes_tools::mcp::SessionInteractiveContext>>,
    /// Selection used to re-poll shared MCP connections before each turn (live refresh).
    pub mcp_selection: Option<hermes_tools::mcp::McpSelection>,
}

/// Slash command output goes to stdout like upstream's `print`, or to stderr under
/// `--json` so the event stream stays parseable.
fn say(json: bool, text: &str) {
    if json {
        eprintln!("{text}");
    } else {
        println!("{text}");
    }
}

/// The directory filesystem checkpoints target: the open workspace, else `TERMINAL_CWD`, else
/// the process cwd (matching upstream's classic CLI).
fn checkpoint_cwd(repl: &Repl) -> std::path::PathBuf {
    repl.tools
        .inner
        .workspace_root()
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("TERMINAL_CWD").map(PathBuf::from))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn session_diff_lines(
    result: &hermes_tools::checkpoints::DiffResult,
    stat_only: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    if !result.success {
        lines.push(format!(
            "  \u{274c} {}",
            result
                .error
                .clone()
                .unwrap_or_else(|| "Could not generate diff".into())
        ));
        return lines;
    }
    if result.empty == Some(true) || (result.stat.is_empty() && result.diff.is_empty()) {
        lines.push("  No session changes.".to_owned());
        return lines;
    }
    if !result.stat.is_empty() {
        lines.push(String::new());
        lines.push(result.stat.trim_end().to_owned());
    }
    if !stat_only && !result.diff.is_empty() {
        let all: Vec<&str> = result.diff.lines().collect();
        lines.push(String::new());
        if all.len() > 80 {
            lines.extend(all[..80].iter().map(|line| (*line).to_owned()));
            lines.push(format!(
                "  ... ({} more lines, showing first 80)",
                all.len() - 80
            ));
        } else {
            lines.extend(all.iter().map(|line| (*line).to_owned()));
        }
    }
    lines
}

fn summarize_paths(paths: &[String]) -> String {
    let limit = 5;
    let mut shown = paths
        .iter()
        .take(limit)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > limit {
        shown.push_str(&format!(" (+{} more)", paths.len() - limit));
    }
    shown
}

enum Flow {
    Continue,
    /// `/retry`: send this text to the model as the next user message.
    Send(String),
    Exit {
        delete: bool,
    },
}

struct Repl {
    root: PathBuf,
    session: SqliteSession,
    model: ChatModel,
    tools: InteractiveTools,
    grants: Arc<SqliteApprovalGrants>,
    timeout: Duration,
    max_model_calls: usize,
    compaction: Option<CompactionPolicy>,
    json: bool,
    started: Instant,
    pending_title: Option<String>,
    /// Upstream builds its agent on the first message; `/usage` and `/compress` say so before.
    agent_started: bool,
    provider: Option<String>,
    stream: bool,
    /// `/model --once`: what to put back after the next turn.
    restore: Option<Restore>,
    /// `/model --once --reasoning`: the effort to put back with `restore`.
    reasoning_restore: Option<Option<hermes_config::model::ReasoningConfig>>,
    /// `/reasoning`: session-scoped override reported even when the fixture model keeps none.
    reasoning_override: Option<Option<hermes_config::model::ReasoningConfig>>,
    /// `_pending_model_switch_note`, prepended to the next user message.
    pending_note: Option<String>,
    /// The post-turn background review; its main route follows `/model`.
    reviewer: Option<crate::background_review::Reviewer>,
    /// Prompt-cache clock/route recorder and warmer timer (dropped on session reset).
    prompt_cache: Option<hermes_providers::prompt_cache_lifecycle::PromptCacheHost>,
    /// `/model --once`: the reviewer's main route to put back with `restore`.
    review_restore: Option<crate::background_review::MainRoute>,
    /// MCP interactive context/selection re-polled before each turn.
    mcp_context: Option<Arc<hermes_tools::mcp::SessionInteractiveContext>>,
    mcp_selection: Option<hermes_tools::mcp::McpSelection>,
    /// Bare `/resume` arms a one-shot numbered picker over these rows.
    pending_resume: Option<Vec<SessionListingEntry>>,
    /// Bare `/model` (or `/model --refresh`) arms a one-shot line picker.
    pending_picker: Option<ModelPicker>,
    /// Completion time of the last model reply, for the adaptive `auto` 1h upgrade.
    last_reply_at: Option<std::time::SystemTime>,
    /// Optional plugin host for plugin-registered slash commands.
    plugin_host: Option<Arc<hermes_tools::plugins::PluginHost>>,
    /// Plugin auxiliary-task registrations for read-time defaults/`inherit_from` resolution.
    plugin_tasks: Vec<hermes_config::auxiliary_task::PluginAuxiliaryTask>,
    /// Turn-hook chain attached to the tool set (plugin + shell hooks); auxiliary LLM calls
    /// observe `pre_auxiliary_call` / `post_auxiliary_call` through it.
    aux_hooks: Option<Arc<dyn hermes_runtime::TurnHooks>>,
    /// External memory provider manager for session-boundary hooks and shutdown.
    memory_manager: Option<Arc<std::sync::Mutex<hermes_tools::memory_provider::MemoryManager>>>,
    /// Live background subagent registry for `/agents` and notice draining.
    subagents: Option<Arc<BackgroundSubagentRegistry>>,
    /// Drained background-subagent notices waiting to re-enter as a model turn.
    pending_subagent_notices: VecDeque<String>,
    /// Transparent filesystem checkpoint manager (when `checkpoints.enabled`).
    checkpoints: Option<Arc<hermes_tools::checkpoints::CheckpointManager>>,
}

struct PickerProvider {
    slug: String,
    label: String,
    current: bool,
    models: Vec<String>,
}

impl Clone for PickerProvider {
    fn clone(&self) -> Self {
        Self {
            slug: self.slug.clone(),
            label: self.label.clone(),
            current: self.current,
            models: self.models.clone(),
        }
    }
}

struct ModelPicker {
    providers: Vec<PickerProvider>,
    /// Model stage: `(slug, label, models)`.
    models: Option<(String, String, Vec<String>)>,
}

enum Restore {
    Model(Box<ChatModel>, Option<String>),
    Name(String),
}

/// `_split_destructive_skip`: the argument text minus the `now` / `--yes` / `-y` tokens.
fn without_skip_tokens(args: &str) -> String {
    args.split_whitespace()
        .filter(|token| !matches!(token.to_lowercase().as_str(), "now" | "--yes" | "-y"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `format_duration_compact`.
fn duration_compact(seconds: f64) -> String {
    if seconds < 60.0 {
        return format!("{seconds:.0}s");
    }
    let minutes = seconds / 60.0;
    if minutes < 60.0 {
        return format!("{minutes:.0}m");
    }
    let hours = minutes / 60.0;
    if hours < 24.0 {
        let remaining = (minutes % 60.0) as u64;
        return if remaining == 0 {
            format!("{}h", hours as u64)
        } else {
            format!("{}h {remaining}m", hours as u64)
        };
    }
    format!("{:.1}d", hours / 24.0)
}

fn preview(text: &str, limit: usize) -> (String, &'static str) {
    if text.chars().count() > limit {
        (text.chars().take(limit).collect(), "...")
    } else {
        (text.to_owned(), "")
    }
}

fn relative_time(timestamp: f64) -> String {
    if timestamp <= 0.0 || !timestamp.is_finite() || timestamp > 4_200_000_000.0 {
        return "?".to_owned();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    let delta = now - timestamp;
    if delta < 60.0 {
        "just now".to_owned()
    } else if delta < 3600.0 {
        format!("{}m ago", (delta / 60.0) as i64)
    } else if delta < 86_400.0 {
        format!("{}h ago", (delta / 3600.0) as i64)
    } else if delta < 172_800.0 {
        "yesterday".to_owned()
    } else if delta < 604_800.0 {
        format!("{}d ago", (delta / 86_400.0) as i64)
    } else {
        chrono::DateTime::from_timestamp(timestamp as i64, 0)
            .map(|stamp| {
                stamp
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d")
                    .to_string()
            })
            .unwrap_or_else(|| "?".to_owned())
    }
}

/// Match the printable and length rules used by the classic CLI's `sanitize_title`.
fn sanitize_title(raw: &str) -> Result<String, String> {
    let cleaned: String = raw
        .chars()
        .filter(|ch| {
            !matches!(*ch as u32, 0x00..=0x08 | 0x0b..=0x0c | 0x0e..=0x1f | 0x7f)
                && !matches!(*ch as u32, 0x200b..=0x200f | 0x2028..=0x202e | 0x2060..=0x2069 | 0xfeff | 0xfffc | 0xfff9..=0xfffb)
        })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return Ok(cleaned);
    }
    let length = cleaned.chars().count();
    if length > 100 {
        return Err(format!("Title too long ({length} chars, max 100)"));
    }
    Ok(cleaned)
}

/// The text of a refused or failed rewind, as upstream's `str(exc)`.
fn rewind_error(error: &AdapterError) -> String {
    match error.downcast_ref::<hermes_sqlite::RewindRefused>() {
        Some(refused) => refused.to_string(),
        None => error.to_string(),
    }
}

impl Repl {
    /// Current reasoning display settings, re-read each turn so `/reasoning
    /// show|hide|full|clamp` takes effect immediately.
    fn reasoning_display_config(&self) -> hermes_config::display::ReasoningDisplayConfig {
        crate::profiles::read_config(&self.root)
            .ok()
            .and_then(|source| hermes_config::model::ModelConfig::parse(&source).ok())
            .map(|config| config.display)
            .unwrap_or_default()
    }

    /// Upgrade an adaptive `auto` chat from the 5m start tier to 1h after its 5m entry first
    /// expires (a pause over five minutes) or when its session already upgraded.
    fn upgrade_cache_tier_if_paused(&mut self) {
        if !self.model.cache_tier_adaptive() {
            return;
        }
        let Some(mut ttl) = self.model.cache_ttl() else {
            return;
        };
        let now = std::time::SystemTime::now();
        let now_epoch = now
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64());
        let window = self.last_reply_at.and_then(|at| {
            let refreshed = at.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
            let deadline = refreshed + 300.0;
            let mut coverage = std::collections::BTreeMap::new();
            coverage.insert("5m".to_owned(), deadline);
            Some(hermes_providers::prompt_cache_lifecycle::CacheWindow {
                guaranteed_until: Some(deadline),
                estimated_until: Some(deadline),
                tier: Some("5m".to_owned()),
                confidence: "declared".to_owned(),
                reason: "anthropic_requested".to_owned(),
                refreshed_at: Some(refreshed),
                coverage,
            })
        });
        let session_id = self.session.id().to_string();
        let human = true;
        if hermes_providers::prompt_cache_lifecycle::maybe_upgrade_cache_tier(
            Some(&session_id),
            true,
            self.model.cache_ttl_auto(),
            human,
            &mut ttl,
            window.as_ref(),
            None,
            false,
            None,
            now_epoch,
        ) {
            self.model.set_cache_ttl(ttl);
        }
    }

    async fn dispatch(
        &mut self,
        def: &'static crate::slash_registry::CommandDef,
        line: &str,
    ) -> Result<Flow> {
        let args = line
            .split_once(char::is_whitespace)
            .map_or("", |(_, rest)| rest.trim());
        match def.name {
            "backup" => {
                for line in crate::backup_cmd::slash(&self.root, args) {
                    say(self.json, &line);
                }
                Ok(Flow::Continue)
            }
            "plugins" => {
                let parts: Vec<&str> = args.split_whitespace().collect();
                if matches!(parts.first(), Some(&"update") | Some(&"auto-update")) {
                    for line in crate::plugin_cadence::plugins_slash_action(&self.root, &parts) {
                        say(self.json, &line);
                    }
                } else {
                    for line in crate::plugins_cmd::slash_lines(&self.root) {
                        say(self.json, &line);
                    }
                }
                Ok(Flow::Continue)
            }
            "browser" => {
                let (word, rest) = args
                    .split_once(char::is_whitespace)
                    .map_or((args, ""), |(word, rest)| (word, rest.trim()));
                match word.to_ascii_lowercase().as_str() {
                    "" | "status" => {
                        let snapshot = hermes_tools::browser::status_snapshot(&self.root);
                        if let Some(endpoint) = snapshot["configured_url"]
                            .as_str()
                            .filter(|value| !value.is_empty())
                        {
                            say(
                                self.json,
                                &format!(
                                    "  Browser tools connected ({})",
                                    snapshot["source"].as_str().unwrap_or("unknown")
                                ),
                            );
                            say(self.json, &format!("   endpoint: {endpoint}"));
                        } else {
                            say(
                                self.json,
                                &format!(
                                    "  No CDP endpoint configured (engine: {}, cloud_provider: {})",
                                    snapshot["engine"].as_str().unwrap_or("auto"),
                                    snapshot["cloud_provider"].as_str().unwrap_or("")
                                ),
                            );
                        }
                        say(
                            self.json,
                            "   Use /browser connect [url] to attach a Chromium-family CDP endpoint, /browser disconnect to clear.",
                        );
                    }
                    "connect" => {
                        let url = if rest.is_empty() {
                            hermes_tools::browser::overrides::DEFAULT_BROWSER_CDP_URL
                        } else {
                            rest
                        };
                        match hermes_tools::browser::connect_live_endpoint(&self.root, url).await {
                            Ok(endpoint) => {
                                say(
                                    self.json,
                                    &format!("  ✓ Connected browser tools to {endpoint}"),
                                );
                                say(self.json, &format!("   endpoint: {endpoint}"));
                            }
                            Err(error) => say(self.json, &format!("  ✗ {error}")),
                        }
                    }
                    "disconnect" => {
                        hermes_tools::browser::disconnect_live_endpoint(&self.root);
                        say(
                            self.json,
                            "  ✓ Disconnected browser tools (reverted to configured/default mode)",
                        );
                    }
                    other => say(
                        self.json,
                        &format!(
                            "  Unknown /browser subcommand: {other}. Use connect, disconnect or status."
                        ),
                    ),
                }
                Ok(Flow::Continue)
            }
            "quit" => {
                let args = args.to_lowercase();
                match args.as_str() {
                    "" => Ok(Flow::Exit { delete: false }),
                    "--delete" | "-d" => Ok(Flow::Exit { delete: true }),
                    other => {
                        say(
                            self.json,
                            &format!(
                                "  \u{2717} Unknown argument: {other}. Use /exit --delete to also remove session history."
                            ),
                        );
                        Ok(Flow::Continue)
                    }
                }
            }
            "help" => {
                for line in crate::slash::help(args) {
                    say(self.json, &line);
                }
                Ok(Flow::Continue)
            }
            "title" => {
                let id = self.session.id().to_string();
                if args.is_empty() {
                    say(self.json, &format!("  Session ID: {id}"));
                    let stored = self
                        .session
                        .title()
                        .await
                        .map_err(anyhow::Error::from_boxed)?;
                    match (stored, self.pending_title.clone()) {
                        (Some(title), _) => say(self.json, &format!("  Title: {title}")),
                        (None, Some(title)) => {
                            say(self.json, &format!("  Title (pending): {title}"))
                        }
                        (None, None) => say(
                            self.json,
                            "  No title set. Usage: /title <your session title>",
                        ),
                    }
                    return Ok(Flow::Continue);
                }
                let title = match sanitize_title(args) {
                    Ok(title) => title,
                    Err(error) => {
                        say(self.json, &format!("  {error}"));
                        return Ok(Flow::Continue);
                    }
                };
                if title.is_empty() {
                    say(
                        self.json,
                        "  Title is empty after cleanup. Please use printable characters.",
                    );
                } else if let Some(existing_id) = self
                    .session
                    .title_owner(title.clone())
                    .await
                    .map_err(anyhow::Error::from_boxed)?
                {
                    say(
                        self.json,
                        &format!("  Title '{title}' is already in use by session {existing_id}"),
                    );
                } else {
                    if self
                        .session
                        .has_messages()
                        .await
                        .map_err(anyhow::Error::from_boxed)?
                    {
                        if let Some(existing_id) = self
                            .session
                            .set_title(title.clone())
                            .await
                            .map_err(anyhow::Error::from_boxed)?
                        {
                            say(
                                self.json,
                                &format!(
                                    "  Title '{title}' is already in use by session {existing_id}"
                                ),
                            );
                            return Ok(Flow::Continue);
                        }
                        self.pending_title = None;
                        say(self.json, &format!("  Session title set: {title}"));
                    } else {
                        self.pending_title = Some(title.clone());
                        say(
                            self.json,
                            &format!(
                                "  Session title queued: {title} (will be saved on first message)"
                            ),
                        );
                    }
                }
                Ok(Flow::Continue)
            }
            "save" => {
                let model = self.model.name().map(str::to_owned);
                match crate::save_transcript::save(
                    &self.session,
                    &self.root,
                    args,
                    model.as_deref(),
                    self.provider.as_deref(),
                )
                .await
                {
                    Ok(crate::save_transcript::SaveResult::Saved(path)) => {
                        let label = match args
                            .split_whitespace()
                            .next()
                            .unwrap_or("json")
                            .to_ascii_lowercase()
                            .as_str()
                        {
                            "md" | "markdown" => "Markdown",
                            "html" => "HTML",
                            _ => "JSON",
                        };
                        say(
                            self.json,
                            &format!(
                                "  (^_^)v Conversation saved to: {} ({label})",
                                path.display()
                            ),
                        );
                        say(
                            self.json,
                            &format!(
                                "       Resume the live session with: hermes --resume {}",
                                self.session.id()
                            ),
                        );
                    }
                    Ok(crate::save_transcript::SaveResult::InvalidFormat(error)) => {
                        say(self.json, &format!("  (._.) {error}"));
                        for line in crate::save_transcript::usage().lines() {
                            say(self.json, line);
                        }
                    }
                    Ok(crate::save_transcript::SaveResult::Usage) => {
                        for line in crate::save_transcript::usage().lines() {
                            say(self.json, line);
                        }
                    }
                    Ok(crate::save_transcript::SaveResult::Empty) => {
                        say(self.json, "  (;_;) No conversation to save.");
                    }
                    Err(error) => say(
                        self.json,
                        &format!("  Could not save conversation: {error}"),
                    ),
                }
                Ok(Flow::Continue)
            }
            "new" => {
                let requested = without_skip_tokens(args);
                let mut title = None;
                let mut title_warning = None;
                if !requested.is_empty() {
                    match sanitize_title(&requested) {
                        Err(error) => title_warning = Some(format!("⚠️ Title rejected: {error}")),
                        Ok(cleaned) if cleaned.is_empty() => {
                            title_warning = Some(
                                "⚠️ Title is empty after cleanup — session started untitled."
                                    .to_owned(),
                            );
                        }
                        Ok(cleaned) => {
                            if let Some(existing_id) = self
                                .session
                                .any_title_owner(cleaned.clone())
                                .await
                                .map_err(anyhow::Error::from_boxed)?
                            {
                                title_warning = Some(format!(
                                    "⚠️ Title '{cleaned}' is already in use by session {existing_id} — session started untitled."
                                ));
                            } else {
                                title = Some(cleaned);
                            }
                        }
                    }
                }
                self.new_session().await?;
                if let Some(warning) = title_warning {
                    say(self.json, &format!("  {warning}"));
                }
                if let Some(title) = title {
                    self.pending_title = Some(title.clone());
                    say(self.json, &format!("(^_^)v New session started: {title}"));
                } else {
                    say(self.json, "(^_^)v New session started!");
                }
                Ok(Flow::Continue)
            }
            "resume" => {
                self.resume_command(args).await?;
                Ok(Flow::Continue)
            }
            "clear" => {
                self.new_session().await?;
                if io::stdout().is_terminal() && !self.json {
                    print!("\u{1b}[3J\u{1b}[2J\u{1b}[H");
                }
                say(
                    self.json,
                    "  \u{2728} (\u{25d5}\u{203f}\u{25d5})\u{2728} Fresh start! Screen cleared and conversation reset.\n",
                );
                Ok(Flow::Continue)
            }
            "skills" => {
                let words: Vec<&str> = args.split_whitespace().collect();
                let review = words.first().is_some_and(|word| {
                    hermes_tools::skill_review::REVIEW_WORDS.contains(&word.to_lowercase().as_str())
                });
                if review {
                    if let Some(out) = hermes_tools::skill_review::handle(&self.root, &words) {
                        say(self.json, &out);
                    }
                } else {
                    match words.first().map(|word| word.to_lowercase()).as_deref() {
                        None | Some("list") => {
                            if let Err(error) =
                                hermes_tools::skills_list::list(&self.root, "all", false, false)
                            {
                                say(self.json, &format!("  Error: {error:#}"));
                            }
                            if let Some(notice) =
                                hermes_config::skills::project_skills_notice_for_profile(
                                    &self.root, None,
                                )
                            {
                                say(self.json, &format!("  {notice}"));
                            }
                        }
                        Some("inspect") | Some("show") => {
                            let Some(identifier) = words.get(1) else {
                                say(self.json, "  Usage: /skills inspect <name>");
                                return Ok(Flow::Continue);
                            };
                            if let Err(error) =
                                hermes_tools::skills_list::inspect(&self.root, identifier, false)
                            {
                                say(self.json, &format!("  Error: {error:#}"));
                            }
                        }
                        _ => eprintln!(
                            "/skills {} is not supported by this port yet (only pending, approve, reject, diff, approval, list, inspect).",
                            args.escape_debug()
                        ),
                    }
                }
                Ok(Flow::Continue)
            }
            "retry" => self.retry().await,
            "undo" => {
                self.undo(args).await?;
                Ok(Flow::Continue)
            }
            "diff" => {
                self.diff_command(args);
                Ok(Flow::Continue)
            }
            "rollback" => {
                self.rollback(args).await?;
                Ok(Flow::Continue)
            }
            "history" => {
                self.history().await?;
                Ok(Flow::Continue)
            }
            "usage" => {
                self.usage(args).await?;
                Ok(Flow::Continue)
            }
            "version" => {
                say(self.json, &crate::slash::version_info());
                Ok(Flow::Continue)
            }
            "context" | "ctx" => {
                self.context(args).await?;
                Ok(Flow::Continue)
            }
            "compress" => {
                self.compress(args).await?;
                Ok(Flow::Continue)
            }
            "model" => {
                self.model_command(args).await;
                Ok(Flow::Continue)
            }
            "status" => {
                self.status().await?;
                Ok(Flow::Continue)
            }
            "approvals" => {
                self.approvals(args)?;
                Ok(Flow::Continue)
            }
            "yolo" => {
                self.yolo();
                Ok(Flow::Continue)
            }
            "memory" => {
                self.memory(args);
                Ok(Flow::Continue)
            }
            "branch" => {
                self.branch_command(args).await?;
                Ok(Flow::Continue)
            }
            "rewind" => {
                self.rewind_command(args).await?;
                Ok(Flow::Continue)
            }
            "reasoning" => {
                self.reasoning(args);
                Ok(Flow::Continue)
            }
            "profile" => {
                self.profile();
                Ok(Flow::Continue)
            }
            "config" => {
                self.config_command(args);
                Ok(Flow::Continue)
            }
            "tools" => {
                self.tools_command(args).await;
                Ok(Flow::Continue)
            }
            "toolsets" => {
                self.toolsets_command();
                Ok(Flow::Continue)
            }
            "goal" => {
                self.goal_command(args).await?;
                Ok(Flow::Continue)
            }
            "loop" => {
                self.loop_command(args);
                Ok(Flow::Continue)
            }
            "heartbeat" => {
                self.heartbeat_command(args);
                Ok(Flow::Continue)
            }
            "cron" => {
                self.cron_command(args).await?;
                Ok(Flow::Continue)
            }
            "agents" => {
                self.agents_command(args);
                Ok(Flow::Continue)
            }
            "stop" => {
                let stopped = self
                    .subagents
                    .as_ref()
                    .map(|registry| registry.stop_all_for_session(self.session.id().as_str()))
                    .unwrap_or(0);
                if stopped > 0 {
                    say(
                        self.json,
                        &format!("  Interrupted {stopped} live background subagent(s)."),
                    );
                } else {
                    say(self.json, "  No live background subagents to stop.");
                }
                Ok(Flow::Continue)
            }
            _ => {
                eprintln!("/{} is not supported by this port yet.", def.name);
                Ok(Flow::Continue)
            }
        }
    }

    fn drain_subagent_notices(&mut self) {
        let Some(registry) = self.subagents.clone() else {
            return;
        };
        let owner = self.session.id().to_string();
        for (_event, text) in registry.drain_session_notices(&owner) {
            say(self.json, &text);
            self.pending_subagent_notices.push_back(text);
        }
    }

    /// Drain a background-subagent completion notice for the model's next turn.
    fn take_subagent_notice_turn(&mut self) -> Option<String> {
        if self.pending_subagent_notices.is_empty() {
            None
        } else {
            Some(
                self.pending_subagent_notices
                    .drain(..)
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            )
        }
    }

    /// Drain process completion/watch/heartbeat notices for the model's next turn.
    fn take_process_turn_notice(&self) -> Option<String> {
        let notices = self.tools.inner.drain_process_notifications(None, true);
        if notices.is_empty() {
            None
        } else {
            Some(
                notices
                    .into_iter()
                    .map(|(_, text)| text)
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            )
        }
    }

    fn state_store(&self) -> Arc<dyn StateMetaStore> {
        Arc::new(hermes_sqlite::SqliteStateMeta::new(self.root.clone()))
    }

    fn loops_config(&self) -> LoopConfig {
        let raw = crate::profiles::read_config(&self.root).unwrap_or_default();
        let parsed = hermes_config::automation::parse_loops_config(&raw);
        LoopConfig {
            min_interval_seconds: parsed.min_interval_seconds,
            max_ticks: parsed.max_ticks,
            self_paced_floor_seconds: parsed.self_paced_floor_seconds,
            self_paced_ceiling_seconds: parsed.self_paced_ceiling_seconds,
        }
    }

    fn goals_max_turns(&self) -> usize {
        let raw = crate::profiles::read_config(&self.root).unwrap_or_default();
        hermes_config::automation::parse_goals_max_turns(&raw)
    }

    fn goal_manager(&self) -> GoalManager {
        GoalManager::new(
            self.session.id().as_str().to_owned(),
            self.state_store(),
            Arc::new(SystemClock),
            Arc::new(hermes_runtime::goal::SystemProbes),
        )
        .with_default_max_turns(self.goals_max_turns())
    }

    fn loop_manager(&self) -> LoopManager {
        LoopManager::with_config(
            self.session.id().as_str().to_owned(),
            self.state_store(),
            Arc::new(SystemClock),
            self.loops_config(),
        )
    }

    fn heartbeat_manager(&self) -> HeartbeatManager {
        HeartbeatManager::new(
            self.session.id().as_str().to_owned(),
            self.state_store(),
            Arc::new(SystemClock),
        )
    }

    fn auxiliary_task_client(&self, task: &str) -> AuxiliaryTaskClient {
        let client = AuxiliaryTaskClient::new(
            self.root.clone(),
            Some(self.session.id().as_str().to_owned()),
            task,
        )
        .with_plugin_tasks(self.plugin_tasks.clone());
        match &self.aux_hooks {
            Some(hooks) => client.with_aux_hooks(Arc::new(
                hermes_runtime::auxiliary_hooks::TurnHooksAuxiliaryObserver::new(Arc::clone(hooks)),
            )),
            None => client,
        }
    }

    fn next_idle_wakeup(&self) -> Option<IdleWake> {
        poll_idle(
            self.session.id().as_str(),
            self.state_store(),
            Arc::new(SystemClock),
            Arc::new(hermes_runtime::goal::SystemProbes),
            self.loops_config(),
        )
    }

    fn pause_on_interrupt(&mut self) {
        let mut goal = self.goal_manager();
        if goal.is_active() {
            goal.pause("user-interrupted (Ctrl+C)");
            say(
                self.json,
                "  ⏸ Goal paused — turn was interrupted. Use /goal resume to continue, or /goal clear to stop.",
            );
        }
        let mut loops = self.loop_manager();
        if loops.state().is_some_and(|state| state.awaiting_response) {
            loops.pause("user-interrupted (Ctrl+C)");
            say(
                self.json,
                "  ⏸ Loop paused — wakeup turn was interrupted. Use /loop resume to continue, or /loop stop to end it.",
            );
        }
    }

    /// Run one user/model turn then drive any goal continuations or loop tick completion.
    async fn execute_turn(&mut self, text: &str) -> Result<()> {
        let mut next = text.to_owned();
        for _ in 0..128 {
            let Some(response) = self.execute_single_turn(&next).await? else {
                break;
            };
            match self.post_turn_automation(&response).await? {
                Some(continuation) => next = continuation,
                None => break,
            }
        }
        Ok(())
    }

    /// Evaluate the goal judge/gates and finish a `/loop` wakeup after a committed turn.
    async fn post_turn_automation(&mut self, response: &str) -> Result<Option<String>> {
        let session_id = self.session.id().as_str().to_owned();
        let judge = self.auxiliary_task_client("goal_judge");
        let active_delegations = self
            .subagents
            .as_ref()
            .map(|registry| registry.active_count_for(&session_id))
            .unwrap_or(0);
        let mut goal = self.goal_manager();
        let mut continuation = None;
        if goal.is_active() && !response.trim().is_empty() {
            let decision = goal
                .evaluate_after_turn_async(
                    &judge,
                    &SystemGateRunner,
                    response,
                    &[],
                    active_delegations,
                )
                .await;
            if !decision.message.is_empty() {
                say(self.json, &format!("  {}", decision.message));
            }
            if decision.should_continue {
                continuation = decision.continuation_prompt;
            }
        }
        let mut loops = self.loop_manager();
        if loops.state().is_some_and(|state| state.awaiting_response) {
            let decision = loops.complete_tick_async(response, &judge).await;
            if !decision.message.is_empty() {
                say(self.json, &format!("  {}", decision.message));
            } else if decision.status.as_deref() == Some("active")
                && let Some(state) = loops.state()
                && !state.prompt.trim_start().starts_with('/')
            {
                say(
                    self.json,
                    &format!("  ↻ Loop: {}.", state.remaining_label(now_epoch())),
                );
            }
        }
        Ok(continuation)
    }

    async fn dispatch_loop_slash_wakeup(&mut self, prompt: &str) -> Result<()> {
        match crate::slash::route(prompt) {
            crate::slash::Resolution::Run(def, line) if crate::slash::is_ported(def) => {
                match self.dispatch(def, &line).await {
                    Ok(Flow::Continue) => {}
                    Ok(Flow::Send(message)) => {
                        let _ = self.execute_turn(&message).await;
                    }
                    Ok(Flow::Exit { .. }) => {}
                    Err(error) => eprintln!("Error: {error:#}"),
                }
            }
            crate::slash::Resolution::Run(_, _) => {
                eprintln!(
                    "{} is not supported by this port yet.",
                    prompt.escape_debug()
                );
            }
            crate::slash::Resolution::Notice(lines) => {
                for line in lines {
                    say(self.json, &line);
                }
            }
        }
        let mut manager = self.loop_manager();
        if manager.state().is_some_and(|state| state.awaiting_response) {
            let decision = manager.complete_tick("", &UnavailableGoalJudge);
            if !decision.message.is_empty() {
                say(self.json, &format!("  {}", decision.message));
            }
        }
        Ok(())
    }

    async fn handle_idle_wake(&mut self, wake: IdleWake) -> Result<()> {
        match wake.kind {
            IdleWakeKind::GoalBarrierLifted => {
                say(self.json, "  ▶ Goal barrier lifted — resuming.");
                self.execute_turn(&wake.prompt).await
            }
            IdleWakeKind::Loop => {
                let count = wake.count.unwrap_or(0);
                say(self.json, &format!("  ↻ /loop wakeup #{count} firing…"));
                if wake.prompt.trim_start().starts_with('/') {
                    self.dispatch_loop_slash_wakeup(&wake.prompt).await
                } else {
                    self.execute_turn(&wake.prompt).await
                }
            }
            IdleWakeKind::Heartbeat => {
                let count = wake.count.unwrap_or(0);
                say(self.json, &format!("  ♥ heartbeat #{count} firing…"));
                self.execute_turn(&wake.prompt).await
            }
        }
    }

    /// Re-poll shared MCP connections before a turn so `notifications/tools/list_changed`
    /// refreshes and slow-starting servers join the next model request without a restart.
    async fn refresh_mcp_tools(&mut self) -> Result<()> {
        let Some(selection) = self.mcp_selection.clone() else {
            return Ok(());
        };
        let mcp = hermes_tools::mcp::session_tools_with_context(
            &self.root,
            &selection,
            self.mcp_context.clone(),
        )
        .await;
        for problem in &mcp.problems {
            eprintln!("warning: {problem}");
        }
        if self.tools.inner.replace_mcp_tools(mcp.tools) {
            self.model
                .set_tool_definitions(self.tools.inner.definitions()?);
        }
        Ok(())
    }

    /// Run one model turn for `text` and apply post-turn state (cache clock, review, title).
    async fn execute_single_turn(&mut self, text: &str) -> Result<Option<String>> {
        if let Err(error) = self.refresh_prompt_if_requested().await {
            eprintln!("Error: {error:#}");
        }
        if let Err(error) = self.refresh_mcp_tools().await {
            eprintln!("Error: {error:#}");
        }
        self.model.set_api_note(self.pending_note.take());
        self.agent_started = true;
        self.upgrade_cache_tier_if_paused();
        let display = self.reasoning_display_config();
        self.tools.inner.begin_turn();
        let result = {
            let mut tracked =
                hermes_providers::prompt_cache_lifecycle::PromptCacheTrackingSession::new(
                    &mut self.session,
                    self.prompt_cache.as_ref(),
                );
            crate::run_one_turn(
                &self.root,
                &mut tracked,
                &mut self.model,
                &self.tools,
                hermes_runtime::TurnInput::New(text.to_owned()),
                self.max_model_calls,
                TURN_TIMEOUT,
                self.compaction.clone(),
                self.json,
                display.show_for_platform(Some("cli")),
            )
            .await
        };
        if let Some(host) = &self.prompt_cache
            && let Some(event) = host.clock_event()
        {
            let raw = hermes_providers::prompt_cache_lifecycle::clock::event_to_json(&event);
            let _ = self.session.set_prompt_cache_clock(Some(&raw)).await;
        }
        let response = match result {
            Ok(response) => {
                self.last_reply_at = Some(std::time::SystemTime::now());
                if let Some(reviewer) = self.reviewer.as_mut()
                    && let Ok(messages) = self.session.load().await
                {
                    reviewer.after_turn(
                        &messages,
                        self.model.system_prompt().map(str::to_owned),
                        self.session.id(),
                    );
                }
                Some(response)
            }
            Err(error) => {
                let cancelled = error.to_string().contains("turn cancelled")
                    || error
                        .chain()
                        .any(|cause| cause.to_string().contains("turn cancelled"));
                if cancelled {
                    self.pause_on_interrupt();
                } else {
                    eprintln!("Error: {error:#}");
                }
                None
            }
        };
        self.model.set_api_note(None);
        self.restore_once();
        if let Some(title) = self.pending_title.clone()
            && self
                .session
                .has_messages()
                .await
                .map_err(anyhow::Error::from_boxed)?
        {
            match self.session.set_title(title.clone()).await {
                Ok(None) => {
                    self.pending_title = None;
                    say(self.json, &format!("  Session title applied: {title}"));
                }
                Ok(Some(existing_id)) => {
                    say(
                        self.json,
                        &format!("  Title '{title}' is already in use by session {existing_id}"),
                    );
                    self.pending_title = None;
                }
                Err(error) => eprintln!("Could not apply queued session title: {error}"),
            }
        }
        self.drain_subagent_notices();
        Ok(response)
    }

    /// `/agents [list|tail <id>|steer <id> <text>|stop <id>|continue <id> <text>]`.
    fn agents_command(&self, args: &str) {
        let Some(registry) = &self.subagents else {
            say(
                self.json,
                "  Background subagents are not enabled in this session.",
            );
            return;
        };
        let owner = self.session.id().to_string();
        let tokens = split_shell_words(args);
        let subcommand = tokens
            .first()
            .map(|word| word.to_ascii_lowercase())
            .unwrap_or_default();
        let registry = Arc::clone(registry);
        match subcommand.as_str() {
            "" | "list" | "status" => {
                let payload = registry.list(Some(owner.as_str()));
                let entries = payload
                    .get("subagents")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if entries.is_empty() {
                    say(
                        self.json,
                        "  No live subagents. Use delegate_task(background=true) to dispatch one, or `/agents tail <id>` for a retained transcript.",
                    );
                    return;
                }
                for entry in entries {
                    let id = entry["subagent_id"].as_str().unwrap_or("?");
                    let status = entry["status"].as_str().unwrap_or("?");
                    let goal = entry["goal"].as_str().unwrap_or("");
                    let elapsed = entry["running_seconds"].as_f64().unwrap_or(0.0);
                    let transcript = entry["live_transcript"].as_str().unwrap_or("");
                    say(
                        self.json,
                        &format!("  {id}  [{status}]  {elapsed:.1}s  {goal}"),
                    );
                    if !transcript.is_empty() {
                        say(self.json, &format!("    transcript: {transcript}"));
                    }
                }
            }
            "tail" => {
                let Some(id) = tokens.get(1) else {
                    say(self.json, "  Usage: /agents tail <subagent_id>");
                    return;
                };
                let result = registry.tail(Some(owner.as_str()), id, 16_384);
                if result["available"] == serde_json::json!(true) {
                    say(self.json, result["text"].as_str().unwrap_or(""));
                } else {
                    say(
                        self.json,
                        &format!("  No live transcript available for {id}."),
                    );
                }
            }
            "steer" => {
                let Some(id) = tokens.get(1) else {
                    say(self.json, "  Usage: /agents steer <subagent_id> <message>");
                    return;
                };
                let message = tokens[2..].join(" ");
                match registry.steer(Some(owner.as_str()), id, &message) {
                    Ok(value) => say(self.json, &value.to_string()),
                    Err(error) => say(self.json, &format!("  Error: {error}")),
                }
            }
            "stop" | "interrupt" => {
                let Some(id) = tokens.get(1) else {
                    say(self.json, "  Usage: /agents stop <subagent_id>");
                    return;
                };
                match registry.stop(Some(owner.as_str()), id) {
                    Ok(value) => say(self.json, &value.to_string()),
                    Err(error) => say(self.json, &format!("  Error: {error}")),
                }
            }
            "continue" => {
                let Some(id) = tokens.get(1) else {
                    say(
                        self.json,
                        "  Usage: /agents continue <subagent_id> <message>",
                    );
                    return;
                };
                let message = tokens[2..].join(" ");
                match registry.continue_subagent(
                    Some(owner.as_str()),
                    id,
                    &message,
                    hermes_runtime::subagent::BackgroundDispatchOptions::default(),
                ) {
                    Ok(value) => say(self.json, &value.to_string()),
                    Err(error) => say(self.json, &format!("  Error: {error}")),
                }
            }
            other => {
                say(
                    self.json,
                    &format!(
                        "  Unknown /agents subcommand '{other}'. Use list, tail <id>, steer <id> <text>, stop <id>, or continue <id> <text>."
                    ),
                );
            }
        }
    }

    async fn user_prompts(&self) -> Result<Vec<(usize, String)>> {
        let messages = self.view().await?;
        Ok(messages
            .iter()
            .enumerate()
            .filter_map(|(index, message)| match message {
                Message::User { content } if !content.trim().is_empty() => {
                    Some((index, content.clone()))
                }
                _ => None,
            })
            .collect())
    }

    async fn branch_command(&mut self, args: &str) -> Result<()> {
        let trimmed = args.trim();
        let requested = if let Some(rest) = trimmed.strip_prefix("--here") {
            if rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace) {
                rest.trim()
            } else {
                trimmed
            }
        } else {
            trimmed
        };
        let messages = self.view().await?;
        if !messages.iter().any(
            |message| matches!(message, Message::User { content } if !content.trim().is_empty()),
        ) {
            say(
                self.json,
                "  No conversation to branch \u{2014} send a message first.",
            );
            return Ok(());
        }
        let title = (!requested.is_empty()).then(|| requested.to_owned());
        let _ = self.branch_with_messages(messages, title).await?;
        Ok(())
    }

    async fn branch_with_messages(
        &mut self,
        messages: Vec<Message>,
        requested_title: Option<String>,
    ) -> Result<Option<String>> {
        let parent_id = self.session.id().clone();
        let parent_text = parent_id.to_string();
        let parent_title = self
            .session
            .title()
            .await
            .map_err(anyhow::Error::from_boxed)?
            .unwrap_or_default();
        let title = match requested_title {
            Some(raw) => match sanitize_title(&raw) {
                Ok(title) if !title.is_empty() => title,
                Ok(_) => {
                    say(
                        self.json,
                        "  Title is empty after cleanup. Please use printable characters.",
                    );
                    return Ok(None);
                }
                Err(error) => {
                    say(self.json, &format!("  {error}"));
                    return Ok(None);
                }
            },
            None => {
                if parent_title.trim().is_empty() {
                    "branch".to_owned()
                } else {
                    format!("{} (branch)", parent_title.trim())
                }
            }
        };
        let new_id = SessionId::new_interactive();
        let system_prompt = match self.model.system_prompt() {
            Some(prompt) => Some(prompt.to_owned()),
            None => hermes_sqlite::stored_system_prompt(self.root.clone(), parent_id.clone())
                .await
                .map_err(anyhow::Error::from_boxed)
                .ok()
                .flatten(),
        };
        let cwd = std::env::current_dir()
            .ok()
            .map(|path| path.to_string_lossy().into_owned());
        let model = self.model.name().map(str::to_owned);
        let message_count = messages
            .iter()
            .filter(|message| matches!(message, Message::User { .. }))
            .count();
        let final_title = match hermes_sqlite::seed_session(
            self.root.clone(),
            hermes_sqlite::SeedSession {
                id: new_id.clone(),
                source: "cli".to_owned(),
                cwd,
                title: Some(title.clone()),
                model,
                provider: self.provider.clone(),
                parent_session_id: Some(parent_text.clone()),
                system_prompt,
                messages,
                origin_json: None,
                profile_name: None,
            },
        )
        .await
        {
            Ok(final_title) => final_title.unwrap_or(title),
            Err(error) => {
                say(self.json, &format!("  Failed to create branch: {error}"));
                return Ok(None);
            }
        };
        let opened = match SqliteSession::open(self.root.clone(), new_id.clone(), true).await {
            Ok(session) => session,
            Err(error) => {
                say(self.json, &format!("  Failed to open branch: {error}"));
                return Ok(None);
            }
        };
        let old = std::mem::replace(&mut self.session, opened);
        drop(old);
        self.pending_title = None;
        self.reasoning_override = None;
        self.started = Instant::now();
        self.agent_started = true;
        self.restore = None;
        self.reasoning_restore = None;
        self.review_restore = None;
        let copied = if message_count == 1 {
            "message copied"
        } else {
            "messages copied"
        };
        say(
            self.json,
            &format!("  \u{2442} Branched to {final_title} ({message_count} {copied})"),
        );
        say(self.json, &format!("  Original: {parent_id}"));
        say(self.json, &format!("  Branch: {new_id}"));
        say(self.json, "  Use /resume to switch back to the original.");
        Ok(Some(new_id.to_string()))
    }

    async fn rewind_command(&mut self, args: &str) -> Result<()> {
        let tokens: Vec<&str> = args.split_whitespace().collect();
        let fork = tokens
            .first()
            .is_some_and(|token| token.eq_ignore_ascii_case("fork"));
        let rest = if fork { &tokens[1..] } else { &tokens[..] };
        let prompts = self.user_prompts().await?;
        if !fork && rest.is_empty() {
            if prompts.is_empty() {
                say(self.json, "  (._.) No earlier prompts to rewind to.");
                return Ok(());
            }
            say(
                self.json,
                "  \u{21ba} Transcript \u{2014} pick a prompt to edit",
            );
            for (index, (_, prompt)) in prompts.iter().enumerate() {
                let (text, suffix) = preview(prompt, 80);
                say(self.json, &format!("  {}. {text}{suffix}", index + 1));
            }
            say(self.json, "  Usage: /rewind [N | fork N]");
            return Ok(());
        }
        if rest.len() != 1 || rest[0].parse::<usize>().is_err() || rest[0].parse::<usize>() == Ok(0)
        {
            say(self.json, "  Usage: /rewind [N | fork N]");
            return Ok(());
        }
        let number = rest[0].parse::<usize>().unwrap_or(0);
        if prompts.is_empty() {
            say(self.json, "  (._.) No earlier prompts to rewind to.");
            return Ok(());
        }
        if number == 0 || number > prompts.len() {
            say(
                self.json,
                &format!(
                    "  (._.) No prompt {number} \u{2014} pick 1 to {}.",
                    prompts.len()
                ),
            );
            return Ok(());
        }
        let (message_index, prompt_text) = prompts[number - 1].clone();
        if fork {
            let messages = self.view().await?;
            if message_index == 0 {
                say(
                    self.json,
                    "  Cannot fork before the first prompt: the branch would be empty.",
                );
                return Ok(());
            }
            let parent = self.session.id().to_string();
            let truncated = messages[..message_index].to_vec();
            if self.branch_with_messages(truncated, None).await?.is_some() {
                say(
                    self.json,
                    &format!(
                        "  \u{2442} Forked before prompt {number}; the original session {parent} is unchanged. Edit the prompt below and press Enter to send."
                    ),
                );
                say(self.json, &format!("  Prompt: {prompt_text}"));
            }
            return Ok(());
        }
        let turns = prompts.len() - number + 1;
        let rewound = match self.session.rewind_user_turns(turns).await {
            Ok(rewound) => rewound,
            Err(error) => {
                say(
                    self.json,
                    &format!(
                        "  (x_x) Rewind failed; history was not changed: {}",
                        rewind_error(&error)
                    ),
                );
                return Ok(());
            }
        };
        say(
            self.json,
            &format!(
                "  \u{21ba} Rewound to prompt {number} ({} message(s) archived). Edit and resubmit, or send a new message.",
                rewound.removed.len()
            ),
        );
        say(self.json, &format!("  Prompt: {prompt_text}"));
        Ok(())
    }

    fn reasoning(&mut self, args: &str) {
        let mut tokens: Vec<&str> = args.split_whitespace().collect();
        let global = tokens.contains(&"--global");
        tokens.retain(|token| *token != "--global");
        let raw = tokens.join(" ");
        let arg = raw.trim().to_ascii_lowercase();
        if arg.is_empty() {
            let parsed = crate::profiles::read_config(&self.root)
                .ok()
                .and_then(|source| {
                    hermes_config::model::ModelConfig::parse_for_profile(&self.root, &source).ok()
                });
            let current = self
                .model
                .reasoning()
                .cloned()
                .or_else(|| self.reasoning_override.clone().flatten())
                .or_else(|| {
                    let config = parsed.as_ref()?;
                    let name = self
                        .model
                        .name()
                        .map(str::to_owned)
                        .or_else(|| config.model.clone())?;
                    config.reasoning_for_model(&name)
                });
            let level = match current {
                None => "medium (default)".to_owned(),
                Some(hermes_config::model::ReasoningConfig::Disabled) => {
                    "none (disabled)".to_owned()
                }
                Some(hermes_config::model::ReasoningConfig::Effort(effort)) => effort,
            };
            let document = crate::profiles::read_config(&self.root)
                .ok()
                .and_then(|source| doc::parse_document(&source).ok());
            let display = |key: &str, default: bool| {
                document
                    .as_ref()
                    .and_then(|value| doc::get_path(value, key).ok().flatten())
                    .and_then(|value| value.as_bool())
                    .unwrap_or(default)
            };
            let show = display(
                "display.platforms.cli.show_reasoning",
                display("display.show_reasoning", true),
            );
            let full = display("display.reasoning_full", false);
            say(self.json, &format!("  \u{1f9e0} Reasoning effort: {level}"));
            say(
                self.json,
                &format!(
                    "  Reasoning display: {} ({})",
                    if show { "on" } else { "off" },
                    if full { "full" } else { "clamped" }
                ),
            );
            say(
                self.json,
                "  Usage: /reasoning <none|minimal|low|medium|high|xhigh|max|ultra|reset|show|hide|full|clamp> [--global]",
            );
            return;
        }
        if raw.eq_ignore_ascii_case("reset") {
            if global {
                say(
                    self.json,
                    "  \u{26a0}\u{fe0f} `/reasoning reset --global` is not supported. Use `/reasoning <level> --global` to change the global default.",
                );
                return;
            }
            self.model.set_reasoning(None);
            self.reasoning_override = Some(None);
            say(
                self.json,
                "  \u{1f9e0} \u{2713} Session reasoning override cleared; falling back to global config.",
            );
            return;
        }
        let toggle = match arg.as_str() {
            "show" | "on" => Some(("display.platforms.cli.show_reasoning", true, "display_on")),
            "hide" | "off" => Some(("display.platforms.cli.show_reasoning", false, "display_off")),
            "full" | "all" => Some(("display.reasoning_full", true, "detail_full")),
            "clamp" | "collapse" | "short" => {
                Some(("display.reasoning_full", false, "detail_clamped"))
            }
            _ => None,
        };
        if let Some((key, value, label)) = toggle {
            match set_nested_config(&self.root, key, &serde_json::Value::Bool(value)) {
                Ok(()) => {
                    let text = match label {
                        "display_on" => "Reasoning display: ON (saved to config)",
                        "display_off" => "Reasoning display: OFF (saved to config)",
                        "detail_full" => "Reasoning detail: full (saved to config)",
                        _ => "Reasoning detail: clamped (saved to config)",
                    };
                    say(self.json, &format!("  \u{1f9e0} \u{2713} {text}"));
                }
                Err(error) => say(
                    self.json,
                    &format!("  Reasoning display: {label} (not saved: {error:#})"),
                ),
            }
            return;
        }
        let Some(parsed) = hermes_config::model::parse_reasoning_effort_value(&arg) else {
            say(
                self.json,
                &format!("  \u{26a0}\u{fe0f} Unknown argument: `{raw}`"),
            );
            say(
                self.json,
                "  Valid levels: none, minimal, low, medium, high, xhigh, max, ultra, reset",
            );
            say(self.json, "  Display: show, hide, full, clamp");
            say(
                self.json,
                "  Persist: add `--global` to save beyond this session",
            );
            return;
        };
        self.reasoning_override = Some(Some(parsed.clone()));
        self.model.set_reasoning(Some(parsed));
        let label = match arg.as_str() {
            "none" | "false" | "off" | "disabled" => "none".to_owned(),
            other => other.to_owned(),
        };
        if global {
            match crate::profiles::set_config_value(&self.root, "agent", "reasoning_effort", &label)
            {
                Ok(()) => say(
                    self.json,
                    &format!(
                        "  \u{1f9e0} \u{2713} Reasoning effort set to `{label}` (saved to config)"
                    ),
                ),
                Err(error) => say(
                    self.json,
                    &format!(
                        "  \u{1f9e0} \u{2713} Reasoning effort set to `{label}` (session only \u{2014} config save failed: {error:#})"
                    ),
                ),
            }
        } else {
            say(
                self.json,
                &format!(
                    "  \u{1f9e0} \u{2713} Reasoning effort set to `{label}` (session only \u{2014} add `--global` to persist)"
                ),
            );
        }
    }

    fn profile(&self) {
        let name = self
            .root
            .parent()
            .filter(|parent| parent.file_name().is_some_and(|name| name == "profiles"))
            .and_then(|_| self.root.file_name())
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("default")
            .to_owned();
        let root_home = self.root.display().to_string();
        let home = match std::env::var("HOME") {
            Ok(home)
                if !home.is_empty()
                    && (root_home == home
                        || root_home.starts_with(&format!("{home}/"))
                        || root_home.starts_with(&format!("{home}\\"))) =>
            {
                format!("~{}", &root_home[home.len()..])
            }
            _ => root_home,
        };
        say(self.json, &format!("  Profile: {name}"));
        say(self.json, &format!("  Home:    {home}"));
    }

    fn config_command(&self, args: &str) {
        let words: Vec<&str> = args.split_whitespace().collect();
        let action = match words.as_slice() {
            [] | ["show"] => crate::config_cmd::ConfigAction::Show,
            ["path"] => crate::config_cmd::ConfigAction::Path,
            ["env-path"] => crate::config_cmd::ConfigAction::EnvPath,
            ["get", key, ..] => crate::config_cmd::ConfigAction::Get {
                key: Some((*key).to_owned()),
                json: false,
                raw: false,
            },
            ["set", key, _, ..] => crate::config_cmd::ConfigAction::Set {
                key: Some((*key).to_owned()),
                value: Some(words[2..].join(" ")),
                force: false,
            },
            ["unset", key, ..] => crate::config_cmd::ConfigAction::Unset {
                key: Some((*key).to_owned()),
            },
            _ => {
                say(
                    self.json,
                    "  Usage: /config [show|get <key>|set <key> <value>|unset <key>|path|env-path]",
                );
                return;
            }
        };
        if let Err(error) = crate::config_cmd::run(&self.root, action) {
            say(self.json, &format!("  Error: {error:#}"));
        }
    }

    async fn tools_command(&mut self, args: &str) {
        let words: Vec<&str> = args.split_whitespace().collect();
        let sub = words
            .first()
            .copied()
            .unwrap_or("list")
            .to_ascii_lowercase();
        let action = match sub.as_str() {
            "list" => crate::tools_cmd::ToolsAction::List {
                platform: "cli".to_owned(),
            },
            "summary" => {
                if let Err(error) = crate::tools_cmd::run(&self.root, None, false) {
                    say(self.json, &format!("  Error: {error:#}"));
                }
                return;
            }
            "enable" | "disable" => {
                let names: Vec<String> = words[1..].iter().map(|name| (*name).to_owned()).collect();
                if names.is_empty() {
                    say(self.json, &format!("  Usage: /tools {sub} <name...>"));
                    return;
                }
                if sub == "enable" {
                    crate::tools_cmd::ToolsAction::Enable {
                        names,
                        platform: "cli".to_owned(),
                    }
                } else {
                    crate::tools_cmd::ToolsAction::Disable {
                        names,
                        platform: "cli".to_owned(),
                    }
                }
            }
            _ => {
                say(
                    self.json,
                    "  Usage: /tools [list|summary|disable|enable] [name...]",
                );
                return;
            }
        };
        let changed = matches!(sub.as_str(), "enable" | "disable");
        match crate::tools_cmd::run(&self.root, Some(action), false) {
            Ok(()) if changed => say(
                self.json,
                "  Toolset selection saved to config.yaml; start a new chat session to apply it.",
            ),
            Ok(()) => {}
            Err(error) => say(self.json, &format!("  Error: {error:#}")),
        }
    }

    fn toolsets_command(&self) {
        match crate::tools_cmd::run(
            &self.root,
            Some(crate::tools_cmd::ToolsAction::List {
                platform: "cli".to_owned(),
            }),
            false,
        ) {
            Ok(()) => {}
            Err(error) => say(self.json, &format!("  Error: {error:#}")),
        }
    }

    async fn load_goal_state(&self) -> Option<serde_json::Value> {
        let root = self.root.clone();
        let key = format!("goal:{}", self.session.id());
        tokio::task::spawn_blocking(move || hermes_sqlite::state_meta_get(&root, &key))
            .await
            .ok()
            .and_then(|result| result.ok().flatten())
            .and_then(|raw| serde_json::from_str(&raw).ok())
    }

    async fn save_goal_state(&self, state: &serde_json::Value) -> Result<()> {
        let value = serde_json::to_string(state)?;
        hermes_sqlite::state_meta_set(
            self.root.clone(),
            format!("goal:{}", self.session.id()),
            value,
        )
        .await
        .map_err(anyhow::Error::from_boxed)
        .context("save goal state")
    }

    fn loop_command(&mut self, args: &str) {
        let mut manager = self.loop_manager();
        let mut heartbeat = self.heartbeat_manager();
        let result = dispatch_loop_command(&mut manager, args, None, Some(&mut heartbeat));
        for line in result.output.lines() {
            say(self.json, &format!("  {line}"));
        }
        if result.created {
            let mut goal = self.goal_manager();
            if goal.is_active() && goal.blocks_idle_wakeup() {
                say(
                    self.json,
                    "  Note: an active /goal is driving this session — loop wakeups defer until the goal finishes, pauses, or parks.",
                );
            }
        }
    }

    fn heartbeat_command(&mut self, args: &str) {
        let mut manager = self.heartbeat_manager();
        let output = dispatch_heartbeat_command(&mut manager, args);
        for line in output.lines() {
            say(self.json, &format!("  {line}"));
        }
    }

    async fn goal_command(&mut self, args: &str) -> Result<()> {
        let trimmed = args.trim();
        let words: Vec<&str> = trimmed.split_whitespace().collect();
        let loaded = self.load_goal_state().await;
        let has_goal = |state: &Option<serde_json::Value>| {
            state.as_ref().is_some_and(|value| {
                matches!(
                    value.get("status").and_then(serde_json::Value::as_str),
                    Some("active" | "paused")
                )
            })
        };
        let verb = words.first().copied().unwrap_or("").to_ascii_lowercase();
        match verb.as_str() {
            "" | "status" => {
                let line = loaded
                    .as_ref()
                    .map(goal_status_line)
                    .unwrap_or_else(|| "No active goal. Set one with /goal <text>.".to_owned());
                say(self.json, &format!("  {line}"));
            }
            "show" => {
                if has_goal(&loaded) {
                    let state = loaded.as_ref().expect("checked");
                    let subgoals = goal_subgoals_text(state);
                    say(self.json, &format!("  {}", goal_status_line(state)));
                    say(self.json, &format!("  {subgoals}"));
                    if let Ok(contract) = serde_json::from_value::<hermes_runtime::goal::GoalContract>(
                        state.get("contract").cloned().unwrap_or_default(),
                    ) && !contract.is_empty()
                    {
                        say(self.json, "  Completion contract:");
                        for line in contract.render_block().lines() {
                            say(self.json, &format!("  {line}"));
                        }
                    }
                    if goal_gates_text(state).starts_with("- ") {
                        say(self.json, &format!("  {}", goal_gates_text(state)));
                    }
                } else {
                    say(self.json, "  No active goal. Set one with /goal <text>.");
                }
            }
            "pause" => {
                if let Some(mut state) = loaded.filter(|value| {
                    matches!(
                        value.get("status").and_then(serde_json::Value::as_str),
                        Some("active" | "paused")
                    )
                }) {
                    state["status"] = serde_json::json!("paused");
                    state["paused_reason"] = serde_json::json!("user-paused");
                    clear_goal_wait(&mut state);
                    self.save_goal_state(&state).await?;
                    say(
                        self.json,
                        &format!(
                            "  \u{23f8} Goal paused: {}",
                            state
                                .get("goal")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("")
                        ),
                    );
                } else {
                    say(self.json, "  No goal set.");
                }
            }
            "resume" | "continue" | "unpause" => {
                if let Some(mut state) = loaded.filter(|value| {
                    matches!(
                        value.get("status").and_then(serde_json::Value::as_str),
                        Some("active" | "paused")
                    )
                }) {
                    state["status"] = serde_json::json!("active");
                    state["paused_reason"] = serde_json::Value::Null;
                    state["turns_used"] = serde_json::json!(0);
                    clear_goal_wait(&mut state);
                    self.save_goal_state(&state).await?;
                    say(
                        self.json,
                        &format!(
                            "  \u{25b6} Goal resumed: {}",
                            state
                                .get("goal")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("")
                        ),
                    );
                } else {
                    say(self.json, "  No goal to resume.");
                }
            }
            "clear" | "stop" | "done" => {
                if !has_goal(&loaded) {
                    if let Some(mut state) = loaded {
                        state["status"] = serde_json::json!("cleared");
                        self.save_goal_state(&state).await?;
                    }
                    say(self.json, "  No active goal.");
                } else {
                    let mut state = loaded.expect("checked");
                    state["status"] = serde_json::json!("cleared");
                    self.save_goal_state(&state).await?;
                    say(self.json, "  \u{2713} Goal cleared.");
                }
            }
            "add" => {
                if !has_goal(&loaded) {
                    say(self.json, "  No active goal. Set one with /goal <text>.");
                } else {
                    let text = trimmed
                        .split_once(char::is_whitespace)
                        .map(|(_, rest)| rest.trim())
                        .filter(|text| !text.is_empty());
                    if let Some(text) = text {
                        let mut state = loaded.expect("checked");
                        let length = if let Some(subgoals) = state
                            .get_mut("subgoals")
                            .and_then(serde_json::Value::as_array_mut)
                        {
                            subgoals.push(serde_json::json!(text));
                            subgoals.len()
                        } else {
                            state["subgoals"] = serde_json::json!([text]);
                            1
                        };
                        self.save_goal_state(&state).await?;
                        say(
                            self.json,
                            &format!("  \u{2713} Added subgoal {length}: {text}"),
                        );
                    } else {
                        say(
                            self.json,
                            "  Usage: /goal add <criterion> (use /goal -- <text> for a goal that starts with 'add')",
                        );
                    }
                }
            }
            "remove" => {
                if !has_goal(&loaded) {
                    say(self.json, "  No active goal. Set one with /goal <text>.");
                } else {
                    let target = words.get(1).copied().unwrap_or("");
                    let mut state = loaded.expect("checked");
                    let mut subgoals = state
                        .get("subgoals")
                        .and_then(serde_json::Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if target.eq_ignore_ascii_case("all") {
                        let count = subgoals.len();
                        state["subgoals"] = serde_json::json!([]);
                        self.save_goal_state(&state).await?;
                        if count == 0 {
                            say(self.json, "  No subgoals to clear.");
                        } else if count == 1 {
                            say(self.json, "  \u{2713} Cleared 1 subgoal.");
                        } else {
                            say(self.json, &format!("  \u{2713} Cleared {count} subgoals."));
                        }
                    } else if let Some(index) =
                        target.parse::<usize>().ok().filter(|index| *index > 0)
                    {
                        if index > subgoals.len() {
                            say(
                                self.json,
                                &format!("  index out of range (1..{})", subgoals.len()),
                            );
                        } else {
                            let removed = subgoals.remove(index - 1);
                            state["subgoals"] = serde_json::Value::Array(subgoals);
                            self.save_goal_state(&state).await?;
                            say(
                                self.json,
                                &format!(
                                    "  \u{2713} Removed subgoal {index}: {}",
                                    removed.as_str().unwrap_or("")
                                ),
                            );
                        }
                    } else {
                        say(
                            self.json,
                            "  Usage: /goal remove <N|all> (N is the 1-based subgoal number from /goal subgoals; use /goal -- <text> for a goal that starts with 'remove')",
                        );
                    }
                }
            }
            "subgoals" => {
                if !has_goal(&loaded) {
                    say(self.json, "  No active goal. Set one with /goal <text>.");
                } else if let Some(state) = loaded.as_ref() {
                    say(self.json, &format!("  {}", goal_status_line(state)));
                    say(self.json, &format!("  {}", goal_subgoals_text(state)));
                }
            }
            "wait" => {
                let rest = trimmed
                    .split_once(char::is_whitespace)
                    .map(|(_, rest)| rest.trim())
                    .unwrap_or("");
                let mut tokens = rest.splitn(2, char::is_whitespace);
                let pid_token = tokens.next().unwrap_or("").trim();
                if pid_token.is_empty() {
                    say(self.json, "  Usage: /goal wait <pid> [reason]");
                    return Ok(());
                }
                let Ok(pid) = pid_token.parse::<u32>() else {
                    say(
                        self.json,
                        "  /goal wait: <pid> must be an integer process id.",
                    );
                    return Ok(());
                };
                let reason = tokens.next().unwrap_or("").trim().to_owned();
                let Some(mut state) = loaded.filter(|value| {
                    value.get("status").and_then(serde_json::Value::as_str) == Some("active")
                }) else {
                    say(self.json, "  /goal wait: no active goal to park");
                    return Ok(());
                };
                if pid == 0
                    || !hermes_runtime::goal::GoalProbes::pid_alive(
                        &hermes_runtime::goal::SystemProbes,
                        pid,
                    )
                {
                    say(self.json, "  /goal wait: pid is not alive on this host");
                    return Ok(());
                }
                state["waiting_on_pid"] = serde_json::json!(pid);
                state["waiting_reason"] = if reason.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::json!(reason)
                };
                state["waiting_since"] = serde_json::json!(now_epoch());
                state["waiting_until"] = serde_json::json!(0.0);
                state["waiting_on_session"] = serde_json::Value::Null;
                state["waiting_on_delegations"] = serde_json::json!(0);
                self.save_goal_state(&state).await?;
                let suffix = if reason.is_empty() {
                    String::new()
                } else {
                    format!(" ({reason})")
                };
                say(
                    self.json,
                    &format!(
                        "  \u{23f3} Goal parked on pid {pid}{suffix}. Loop pauses until it exits."
                    ),
                );
            }
            "unwait" => match loaded {
                Some(mut state) if goal_has_wait(&state) => {
                    clear_goal_wait(&mut state);
                    self.save_goal_state(&state).await?;
                    say(
                        self.json,
                        "  \u{25b6} Wait barrier cleared \u{2014} goal loop resumes.",
                    );
                }
                _ => say(self.json, "  No wait barrier set."),
            },
            "gate" => {
                let rest = trimmed
                    .split_once(char::is_whitespace)
                    .map(|(_, rest)| rest.trim())
                    .unwrap_or("");
                let (sub, arg) = match rest.split_once(char::is_whitespace) {
                    Some((sub, arg)) => (sub.to_ascii_lowercase(), arg.trim()),
                    None => (rest.to_ascii_lowercase(), ""),
                };
                if sub.is_empty() || sub == "list" {
                    let text = loaded
                        .as_ref()
                        .map(goal_gates_text)
                        .unwrap_or_else(|| "(no active goal)".to_owned());
                    for line in text.lines() {
                        say(self.json, &format!("  {line}"));
                    }
                } else if sub == "add" {
                    if arg.is_empty() {
                        say(
                            self.json,
                            "  Usage: /goal gate [list | add <command> | remove <N> | clear]",
                        );
                    } else if let Some(mut state) =
                        loaded.filter(|value| has_goal(&Some(value.clone())))
                    {
                        let gates = state
                            .get_mut("gates")
                            .and_then(serde_json::Value::as_array_mut);
                        let gate = serde_json::json!({
                            "command": arg,
                            "timeout_seconds": 300,
                            "max_retries": 3,
                            "attempts": 0,
                            "last_exit_code": null,
                            "last_output_tail": "",
                        });
                        if let Some(gates) = gates {
                            gates.push(gate);
                        } else {
                            state["gates"] = serde_json::json!([gate]);
                        }
                        self.save_goal_state(&state).await?;
                        say(
                            self.json,
                            &format!(
                                "  \u{26bf} Gate added: $ {arg} (3 retries, 300s timeout). It must pass before the goal can complete."
                            ),
                        );
                    } else {
                        say(self.json, "  /goal gate add: no active goal");
                    }
                } else if matches!(sub.as_str(), "remove" | "rm") {
                    let index = arg.parse::<usize>().ok().filter(|index| *index > 0);
                    if let Some(mut state) = loaded.filter(|value| has_goal(&Some(value.clone()))) {
                        let mut gates = state
                            .get("gates")
                            .and_then(serde_json::Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        match index {
                            Some(index) if index <= gates.len() => {
                                let removed = gates.remove(index - 1);
                                state["gates"] = serde_json::Value::Array(gates);
                                self.save_goal_state(&state).await?;
                                say(
                                    self.json,
                                    &format!(
                                        "  \u{2713} Gate removed: $ {}",
                                        removed
                                            .get("command")
                                            .and_then(serde_json::Value::as_str)
                                            .unwrap_or("")
                                    ),
                                );
                            }
                            Some(_) => say(
                                self.json,
                                &format!(
                                    "  /goal gate remove: index out of range (1..{})",
                                    gates.len()
                                ),
                            ),
                            None => say(
                                self.json,
                                "  Usage: /goal gate [list | add <command> | remove <N> | clear]",
                            ),
                        }
                    } else {
                        say(self.json, "  /goal gate remove: no active goal");
                    }
                } else if sub == "clear" {
                    if let Some(mut state) = loaded.filter(|value| has_goal(&Some(value.clone()))) {
                        let count = state
                            .get("gates")
                            .and_then(serde_json::Value::as_array)
                            .map_or(0, Vec::len);
                        state["gates"] = serde_json::json!([]);
                        self.save_goal_state(&state).await?;
                        say(
                            self.json,
                            &format!(
                                "  \u{2713} Cleared {count} gate{}.",
                                if count == 1 { "" } else { "s" }
                            ),
                        );
                    } else {
                        say(self.json, "  /goal gate clear: no active goal");
                    }
                } else {
                    say(
                        self.json,
                        "  Usage: /goal gate [list | add <command> | remove <N> | clear]",
                    );
                }
            }
            other => {
                let text = if other == "--" {
                    trimmed.strip_prefix("--").unwrap_or("").trim().to_owned()
                } else if other == "draft" {
                    trimmed
                        .split_once(char::is_whitespace)
                        .map(|(_, rest)| rest.trim())
                        .unwrap_or("")
                        .to_owned()
                } else {
                    trimmed.to_owned()
                };
                if text.is_empty() {
                    say(
                        self.json,
                        "  Usage: /goal draft <objective in plain language>",
                    );
                    return Ok(());
                }
                let max_turns = self.goals_max_turns();
                let previous = loaded
                    .as_ref()
                    .filter(|state| has_goal(&Some((*state).clone())))
                    .and_then(|state| state.get("goal").and_then(serde_json::Value::as_str))
                    .map(str::to_owned);
                let (headline, contract) = if other == "draft" {
                    let client = self.auxiliary_task_client("goal_judge");
                    let contract = match client
                        .complete(
                            Some(hermes_runtime::goal::DRAFT_CONTRACT_SYSTEM_PROMPT),
                            &hermes_runtime::goal::draft_contract_prompt(&text),
                        )
                        .await
                    {
                        Ok(raw) => {
                            hermes_runtime::goal::parse_drafted_contract(&raw).unwrap_or_default()
                        }
                        Err(_) => hermes_runtime::goal::GoalContract::default(),
                    };
                    (text.clone(), contract)
                } else {
                    hermes_runtime::goal::parse_contract(&text)
                };
                let goal_text = if headline.trim().is_empty() {
                    text.clone()
                } else {
                    headline
                };
                let state = serde_json::json!({
                    "goal": goal_text,
                    "status": "active",
                    "turns_used": 0,
                    "max_turns": max_turns,
                    "created_at": now_epoch(),
                    "last_turn_at": 0.0,
                    "subgoals": [],
                    "gates": [],
                    "contract": if contract.is_empty() { serde_json::json!({}) } else { contract.to_value() },
                });
                self.save_goal_state(&state).await?;
                let mut output =
                    format!("  \u{2299} Goal set ({max_turns}-turn budget): {goal_text}");
                if let Some(previous) =
                    previous.filter(|previous| previous.as_str() != goal_text.as_str())
                {
                    output.push_str(&format!(
                        "\n  (replaced the previous goal)\n    was: {previous}"
                    ));
                }
                if !contract.is_empty() {
                    let label = if other == "draft" {
                        "Drafted completion contract:"
                    } else {
                        "Completion contract:"
                    };
                    output.push_str(&format!("\n  {label}"));
                    for line in contract.render_block().lines() {
                        output.push_str(&format!("\n  {line}"));
                    }
                }
                if other == "draft" {
                    if contract.is_empty() {
                        output.push_str(
                            "\n  Couldn't draft a contract (aux model unavailable) — running as a free-form goal. The per-turn judge still applies.",
                        );
                    } else {
                        output.push_str(
                            "\n  Tighten any field by re-setting the goal with inline lines (e.g. verify: <command>), then /goal resume. Use /goal show to review.",
                        );
                    }
                } else {
                    let against = if contract.is_empty() {
                        ""
                    } else {
                        " against the contract above"
                    };
                    output.push_str(&format!(
                        "\n  After each turn, a judge model checks if the goal is done{against}. Hermes keeps working until it is, you pause/clear it, or the budget is exhausted. Use /goal status, /goal show, /goal pause, /goal resume, /goal clear."
                    ));
                }
                for line in output.lines() {
                    say(self.json, line);
                }
            }
        }
        Ok(())
    }

    async fn cron_list_lines(&self, include_all: bool) -> Result<()> {
        let jobs = crate::cron_list::read_jobs(&self.root)?;
        let jobs: Vec<serde_json::Value> = jobs
            .into_iter()
            .filter(|job| {
                include_all
                    || job.get("enabled").and_then(serde_json::Value::as_bool) == Some(true)
                    || job.get("state").and_then(serde_json::Value::as_str) == Some("paused")
            })
            .collect();
        if jobs.is_empty() {
            say(self.json, "  (._.) No scheduled jobs.");
            return Ok(());
        }
        say(self.json, "  Scheduled Jobs:");
        say(self.json, &format!("  {}", "-".repeat(80)));
        for job in jobs {
            let text = |key: &str| {
                job.get(key)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            say(self.json, &format!("  ID: {}", text("id")));
            say(self.json, &format!("  Name: {}", text("name")));
            say(
                self.json,
                &format!(
                    "  State: {}",
                    job.get("state")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(
                            if job.get("enabled").and_then(serde_json::Value::as_bool) == Some(true)
                            {
                                "scheduled"
                            } else {
                                "disabled"
                            }
                        )
                ),
            );
            let schedule = job
                .get("schedule_display")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    job.get("schedule").map(|value| match value {
                        serde_json::Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                })
                .unwrap_or_default();
            say(self.json, &format!("  Schedule: {schedule}"));
            if let Some(next) = job.get("next_run_at").and_then(serde_json::Value::as_str) {
                say(self.json, &format!("  Next run: {next}"));
            }
            let prompt = text("prompt");
            let prompt: String = prompt.chars().take(200).collect();
            say(self.json, &format!("  Prompt: {prompt}"));
            say(self.json, "");
        }
        Ok(())
    }

    async fn cron_command(&mut self, args: &str) -> Result<()> {
        let tokens = split_shell_words(args);
        let Some(first) = tokens.first() else {
            say(self.json, "  (^_^) Scheduled Tasks");
            say(
                self.json,
                "  Commands: /cron list | add <schedule> <prompt> | edit <id> ... | pause <id> | resume <id> | remove <id>",
            );
            if crate::cron_list::read_jobs(&self.root)
                .unwrap_or_default()
                .is_empty()
            {
                say(
                    self.json,
                    "  No scheduled jobs. Use '/cron add' to create one.",
                );
            } else {
                self.cron_list_lines(false).await?;
            }
            return Ok(());
        };
        let sub = first.to_lowercase();
        let rest = &tokens[1..];
        match sub.as_str() {
            "list" | "ls" => {
                let include_all = rest.iter().any(|token| token == "--all" || token == "-a");
                self.cron_list_lines(include_all).await?;
            }
            "add" | "create" => {
                let parsed = parse_cron_flags(rest);
                let Some(parsed) = parsed else {
                    say(self.json, "  (._.) --repeat must be an integer");
                    return Ok(());
                };
                let schedule = parsed
                    .schedule
                    .or_else(|| parsed.positionals.first().cloned())
                    .unwrap_or_default();
                let prompt = parsed.prompt.or_else(|| {
                    let parts: Vec<String> = parsed.positionals.iter().skip(1).cloned().collect();
                    (!parts.is_empty()).then(|| parts.join(" "))
                });
                if schedule.trim().is_empty() {
                    say(self.json, "  (._.) Usage: /cron add <schedule> <prompt>");
                    return Ok(());
                }
                if prompt
                    .as_deref()
                    .is_none_or(|prompt| prompt.trim().is_empty())
                {
                    say(
                        self.json,
                        "  (._.) Please provide a prompt or at least one skill",
                    );
                    return Ok(());
                }
                let request = crate::cron_edit::CreateRequest {
                    schedule,
                    prompt,
                    name: parsed.name,
                    deliver: parsed.deliver,
                    repeat: parsed.repeat,
                    paused: false,
                    paused_reason: None,
                    timezone: None,
                    grace_minutes: None,
                    catch_up: None,
                    wrap_response: None,
                    model: None,
                    provider: None,
                    pinned: false,
                    skills: parsed.skills,
                    script: None,
                    no_agent: false,
                    monitor_script: None,
                    monitor_url: None,
                    workdir: None,
                    interpreter: None,
                    continuity: false,
                    failure_deliver: None,
                    reasoning_effort: None,
                };
                match crate::cron_edit::create(&self.root, request) {
                    Ok(()) => {}
                    Err(error) => say(
                        self.json,
                        &format!("  (x_x) Failed to create job: {error:#}"),
                    ),
                }
            }
            "edit" => {
                let parsed = parse_cron_flags(rest);
                let Some(parsed) = parsed else {
                    say(self.json, "  (._.) --repeat must be an integer");
                    return Ok(());
                };
                let Some(job) = parsed.positionals.first().cloned() else {
                    say(
                        self.json,
                        "  (._.) Usage: /cron edit <job_id> [--schedule ...] [--prompt ...]",
                    );
                    return Ok(());
                };
                let request = crate::cron_edit::EditRequest {
                    job,
                    schedule: parsed.schedule,
                    prompt: parsed.prompt,
                    name: parsed.name,
                    deliver: parsed.deliver,
                    repeat: parsed.repeat,
                    timezone: None,
                    grace_minutes: None,
                    catch_up: None,
                    wrap_response: None,
                    model: None,
                    provider: None,
                    pinned: None,
                    skills: (!parsed.skills.is_empty()).then_some(parsed.skills),
                    add_skills: Vec::new(),
                    remove_skills: Vec::new(),
                    clear_skills: parsed.clear_skills,
                    script: None,
                    no_agent: None,
                    monitor_script: None,
                    monitor_url: None,
                    workdir: None,
                    interpreter: None,
                    continuity: None,
                    failure_deliver: None,
                    reasoning_effort: None,
                };
                match crate::cron_edit::edit(&self.root, request) {
                    Ok(()) => {}
                    Err(error) => say(
                        self.json,
                        &format!("  (x_x) Failed to update job: {error:#}"),
                    ),
                }
            }
            "pause" | "resume" | "remove" | "rm" | "delete" => {
                let Some(job) = rest.first() else {
                    say(self.json, &format!("  (._.) Usage: /cron {sub} <job_id>"));
                    return Ok(());
                };
                let result = match sub.as_str() {
                    "pause" => crate::cron_edit::pause(&self.root, job),
                    "resume" => crate::cron_edit::resume(&self.root, job, None, false),
                    _ => crate::cron_edit::remove(&self.root, job),
                };
                if let Err(error) = result {
                    say(
                        self.json,
                        &format!("  (x_x) Failed to {sub} job: {error:#}"),
                    );
                }
            }
            "run" => {
                say(
                    self.json,
                    "  (._.) /cron run is not supported in interactive chat yet; use `hermes cron run <job_id>` from a terminal.",
                );
            }
            other => {
                say(self.json, &format!("  (._.) Unknown cron command: {other}"));
                say(
                    self.json,
                    "  Available: list, add, edit, pause, resume, remove",
                );
            }
        }
        Ok(())
    }

    /// `new_session`: a fresh session ID with empty history, per-session approval grants
    /// and a system prompt rebuilt from the current memory and persona.
    async fn new_session(&mut self) -> Result<()> {
        if let Some(registry) = &self.subagents {
            registry.stop_all_for_session(self.session.id().as_str());
        }
        let id = SessionId::new_interactive();
        let new_session_id = id.to_string();
        let session = SqliteSession::open(self.root.clone(), id.clone(), false)
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("open session")?;
        let identity = self.prompt_identity();
        self.tools.inner.clear_frozen_memory();
        let soul = crate::profiles::read_soul(&self.root)?;
        let fresh = crate::session_prompt::resolve_with_identity(
            &self.root,
            &id,
            &mut self.tools.inner,
            soul,
            &identity,
        )
        .await?;
        let previous = self.model.system_prompt().map(str::to_owned);
        match fresh {
            Some(fresh) => match previous {
                Some(previous) if previous != fresh => {
                    self.model.replace_system_prompt(&previous, &fresh);
                }
                Some(_) => {}
                None => self.model.set_system_prompt(Some(fresh)),
            },
            None => {
                if previous.is_some() {
                    self.model.set_system_prompt(None);
                }
            }
        }
        self.model
            .set_tool_definitions(self.tools.inner.definitions()?);
        self.tools.session_yolo.store(false, Ordering::Relaxed);
        self.tools.approvals =
            SessionApprovals::with_shared_grants(id, self.timeout, Arc::clone(&self.grants) as _);
        self.session = session;
        if let Some(manager) = &self.checkpoints {
            manager.set_session_id(self.session.id().as_str());
        }
        if let Some(manager) = &self.memory_manager {
            hermes_tools::memory_provider::with_manager(manager, |manager| {
                manager.on_session_switch(&new_session_id, "", true, false);
            });
        }
        self.prompt_cache = None;
        self.model.set_request_trace(None);
        self.pending_title = None;
        self.reasoning_override = None;
        self.started = Instant::now();
        self.agent_started = false;
        self.last_reply_at = None;
        if self.model.cache_tier_adaptive() {
            self.model
                .set_cache_ttl(hermes_config::model::CacheTtl::FiveMinutes);
        }
        Ok(())
    }

    /// `_list_recent_sessions`: recent human CLI sessions, current excluded, ten at most.
    fn recent_sessions(&self) -> Vec<SessionListingEntry> {
        let root = self.root.clone();
        let current = self.session.id().to_string();
        let rows = std::thread::spawn(move || {
            let filters = SessionFilters {
                limit: 11,
                show_all: false,
                source: Some("cli".to_owned()),
                include_archived: false,
                ..SessionFilters::default()
            };
            list_sessions(&root, &filters).unwrap_or_default()
        })
        .join()
        .unwrap_or_default();
        rows.into_iter()
            .filter(|entry| entry.session_id != current && entry.message_count > 0)
            .take(10)
            .collect()
    }

    /// `_show_recent_sessions`: inline numbered recent-session table.
    fn show_recent_sessions(&self, sessions: &[SessionListingEntry]) -> bool {
        if sessions.is_empty() {
            return false;
        }
        say(self.json, "");
        say(self.json, "  Recent sessions:");
        say(self.json, "");
        say(
            self.json,
            &format!(
                "  {:<3} {:<32} {:<40} {:<13} {}",
                "#", "Title", "Preview", "Last Active", "ID"
            ),
        );
        say(
            self.json,
            &format!(
                "  {} {} {} {} {}",
                "─".repeat(3),
                "─".repeat(32),
                "─".repeat(40),
                "─".repeat(13),
                "─".repeat(24)
            ),
        );
        for (index, entry) in sessions.iter().enumerate() {
            let title = entry.title.clone().unwrap_or_else(|| "—".to_owned());
            let preview: String = entry
                .preview
                .clone()
                .unwrap_or_default()
                .chars()
                .take(38)
                .collect();
            let last_active = relative_time(entry.last_active);
            say(
                self.json,
                &format!(
                    "  {:<3} {:<32} {:<40} {:<13} {}",
                    index + 1,
                    title,
                    preview,
                    last_active,
                    entry.session_id
                ),
            );
        }
        say(self.json, "");
        say(
            self.json,
            "  Use /resume <number>, /resume <session id>, or /resume <session title> to continue.",
        );
        say(self.json, "  Example: /resume 2");
        say(self.json, "");
        true
    }

    /// `_handle_resume_command`: numbered/text resume and the bare-`/resume` picker.
    async fn resume_command(&mut self, args: &str) -> Result<()> {
        let target = args.trim();
        self.pending_resume = None;
        if target.is_empty() {
            say(self.json, "  Usage: /resume <number|session_id_or_title>");
            let sessions = self.recent_sessions();
            if self.show_recent_sessions(&sessions) {
                self.pending_resume = Some(sessions);
            } else {
                say(
                    self.json,
                    "  Tip:   Use /history or `hermes sessions list` to find sessions.",
                );
            }
            return Ok(());
        }
        if target.chars().all(|ch| ch.is_ascii_digit()) {
            let index = target.parse::<usize>().unwrap_or(usize::MAX);
            let sessions = self.recent_sessions();
            if index == 0 || index > sessions.len() {
                say(
                    self.json,
                    &format!("  Resume index {target} is out of range."),
                );
                say(
                    self.json,
                    "  Use /resume with no arguments to see available sessions.",
                );
                return Ok(());
            }
            let id = sessions[index - 1].session_id.clone();
            self.resume_session(&id).await?;
            return Ok(());
        }
        self.resume_session(target).await
    }

    /// `_consume_pending_resume_selection`: one-shot bare-number selection after `/resume`.
    async fn consume_pending_resume(&mut self, text: &str) -> Result<()> {
        let Some(sessions) = self.pending_resume.take() else {
            return Ok(());
        };
        let trimmed = text.trim();
        let index = trimmed.parse::<usize>().unwrap_or(usize::MAX);
        if index == 0 || index > sessions.len() {
            say(
                self.json,
                &format!("  Resume index {} is out of range.", trimmed),
            );
            say(
                self.json,
                "  Use /resume with no arguments to see available sessions.",
            );
            return Ok(());
        }
        let id = sessions[index - 1].session_id.clone();
        self.resume_session(&id).await
    }

    /// Switch to an existing session by exact ID, title, or unique ID prefix. The new lease and its prompt are prepared
    /// before replacing any live REPL state, so missing, locked, or unreadable targets leave
    /// the current session usable.
    async fn resume_session(&mut self, raw_target: &str) -> Result<()> {
        let raw_target = raw_target.trim();
        let target = if raw_target.len() >= 2 {
            let first = raw_target.as_bytes()[0] as char;
            let last = raw_target.as_bytes()[raw_target.len() - 1] as char;
            if matches!(
                (first, last),
                ('<', '>') | ('[', ']') | ('"', '"') | ('\'', '\'')
            ) {
                raw_target[1..raw_target.len() - 1].trim()
            } else {
                raw_target
            }
        } else {
            raw_target
        };
        if target.is_empty() {
            say(self.json, "  Usage: /resume <exact-session-id>");
            return Ok(());
        }
        let root = self.root.clone();
        let lookup_target = target.to_owned();
        let lookup =
            tokio::task::spawn_blocking(move || lookup_session_target(&root, &lookup_target))
                .await
                .context("lookup session target")?;
        let resolved_target = match lookup {
            Ok(SessionTargetLookup::Resolved(id)) => id,
            Ok(SessionTargetLookup::AmbiguousPrefix) => {
                say(
                    self.json,
                    &format!(
                        "  Session ID prefix '{}' is ambiguous.",
                        target.escape_debug()
                    ),
                );
                return Ok(());
            }
            Ok(SessionTargetLookup::NotFound) => target.to_owned(),
            Err(error) => {
                say(
                    self.json,
                    &format!(
                        "  Could not look up session '{}': {error}",
                        target.escape_debug()
                    ),
                );
                return Ok(());
            }
        };
        let id = match resolved_target.parse::<SessionId>() {
            Ok(id) => id,
            Err(_) => {
                say(
                    self.json,
                    "  Session ID must be nonempty and contain no NUL bytes.",
                );
                return Ok(());
            }
        };
        if &id == self.session.id() {
            say(
                self.json,
                &format!("  Already on session {}.", id.as_str().escape_debug()),
            );
            return Ok(());
        }
        let session = match SqliteSession::open(self.root.clone(), id.clone(), true).await {
            Ok(session) => session,
            Err(error) => {
                if error.downcast_ref::<SessionNotFound>().is_some() {
                    say(
                        self.json,
                        &format!("  No session '{}'.", id.as_str().escape_debug()),
                    );
                } else {
                    say(
                        self.json,
                        &format!(
                            "  Could not resume session '{}': {error}",
                            id.as_str().escape_debug()
                        ),
                    );
                }
                return Ok(());
            }
        };

        // The prompt resolver may pin a legacy memory snapshot on Tools. Temporarily clear the
        // current session's snapshot and restore it if target preparation fails.
        let soul = match crate::profiles::read_soul(&self.root) {
            Ok(soul) => soul,
            Err(error) => {
                say(
                    self.json,
                    &format!("  Could not read profile prompt files: {error:#}"),
                );
                return Ok(());
            }
        };
        let previous_memory = self.tools.inner.frozen_memory_snapshot();
        let target_static = self.tools.inner.static_system_prefix(soul.as_deref());
        self.tools.inner.clear_frozen_memory();
        let identity = self.prompt_identity();
        let target_prompt = match crate::session_prompt::resolve_with_identity(
            &self.root,
            &id,
            &mut self.tools.inner,
            soul,
            &identity,
        )
        .await
        {
            Ok(prompt) => prompt,
            Err(error) => {
                self.tools.inner.clear_frozen_memory();
                if let Some(snapshot) = previous_memory {
                    self.tools.inner.pin_memory_snapshot(snapshot);
                }
                say(
                    self.json,
                    &format!(
                        "  Could not prepare session '{}': {error:#}",
                        id.as_str().escape_debug()
                    ),
                );
                return Ok(());
            }
        };
        let target_memory = self.tools.inner.frozen_memory_snapshot();
        if let Err(error) = self.tools.inner.reset_session_state() {
            self.tools.inner.clear_frozen_memory();
            if let Some(snapshot) = previous_memory {
                self.tools.inner.pin_memory_snapshot(snapshot);
            }
            say(
                self.json,
                &format!("  Could not reset session tool state: {error}"),
            );
            return Ok(());
        }
        if let Some(snapshot) = target_memory {
            self.tools.inner.pin_memory_snapshot(snapshot);
        }
        self.tools.inner.scope_process_registry(&id);

        self.model.set_system_prompt(target_prompt.clone());
        self.model
            .set_cache_boundaries(target_static, target_prompt);
        self.model
            .set_tool_definitions(self.tools.inner.definitions()?);
        if self.model.cache_tier_adaptive() {
            self.model
                .set_cache_ttl(hermes_config::model::CacheTtl::FiveMinutes);
        }
        self.tools.session_yolo.store(false, Ordering::Relaxed);
        self.tools.approvals = SessionApprovals::with_shared_grants(
            id.clone(),
            self.timeout,
            Arc::clone(&self.grants) as _,
        );
        let previous_session_id = self.session.id().to_string();
        self.session = session;
        if let Some(manager) = &self.checkpoints {
            manager.set_session_id(self.session.id().as_str());
        }
        if let Some(manager) = &self.memory_manager {
            hermes_tools::memory_provider::with_manager(manager, |manager| {
                manager.on_session_switch(id.as_str(), &previous_session_id, false, false);
            });
        }
        self.prompt_cache = None;
        self.model.set_request_trace(None);
        self.pending_title = None;
        self.reasoning_override = None;
        self.started = Instant::now();
        self.agent_started = false;
        self.last_reply_at = None;
        say(
            self.json,
            &format!("  Resumed session {}.", id.as_str().escape_debug()),
        );
        Ok(())
    }

    /// The model-visible history: stored rows under the persisted compaction.
    async fn view(&self) -> Result<Vec<Message>> {
        let rows = self
            .session
            .load()
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("load session")?;
        let compaction = self
            .session
            .compaction()
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("load compaction")?;
        Ok(hermes_runtime::compaction::apply(rows, compaction.as_ref()))
    }

    /// `retry_last`: rewind the last user turn durably and return its text to re-send.
    async fn retry(&mut self) -> Result<Flow> {
        let messages = self.view().await?;
        if messages.is_empty() {
            say(self.json, "(._.) No messages to retry.");
            return Ok(Flow::Continue);
        }
        if !messages
            .iter()
            .any(|message| matches!(message, Message::User { .. }))
        {
            say(self.json, "(._.) No user message found to retry.");
            return Ok(Flow::Continue);
        }
        match self.session.rewind_user_turns(1).await {
            Ok(rewound) => {
                if let Some(manager) = &self.memory_manager {
                    let session_id = self.session.id().to_string();
                    hermes_tools::memory_provider::with_manager(manager, |manager| {
                        manager.on_session_switch(&session_id, "", false, true);
                    });
                }
                let Some(Message::User { content }) = rewound.removed.first() else {
                    return Ok(Flow::Continue);
                };
                let (text, suffix) = preview(content, 60);
                say(self.json, &format!("(^_^)b Retrying: \"{text}{suffix}\""));
                Ok(Flow::Send(content.clone()))
            }
            Err(error) => {
                say(
                    self.json,
                    &format!(
                        "(x_x) Retry rewind failed; history was not changed: {}",
                        rewind_error(&error)
                    ),
                );
                Ok(Flow::Continue)
            }
        }
    }

    /// `undo_last`: back up N user turns, soft-deleting them on disk. The line REPL has no
    /// input buffer to prefill, so the backed-up text is only shown.
    async fn undo(&mut self, args: &str) -> Result<()> {
        let mut turns = 1usize;
        if let Some(raw) = args.split_whitespace().next() {
            match raw.parse::<i128>() {
                Ok(value) => turns = usize::try_from(value.max(1)).unwrap_or(usize::MAX),
                Err(_) => {
                    say(
                        self.json,
                        &format!("Invalid count \"{raw}\" \u{2014} use /undo or /undo N."),
                    );
                    return Ok(());
                }
            }
        }
        let messages = self.view().await?;
        if messages.is_empty() {
            say(self.json, "(._.) No messages to undo.");
            return Ok(());
        }
        if !messages
            .iter()
            .any(|message| matches!(message, Message::User { .. }))
        {
            say(self.json, "(._.) No user message found to undo.");
            return Ok(());
        }
        let undo_since = self.undo_span_before(turns).await;
        let rewound = match self.session.rewind_user_turns(turns).await {
            Ok(rewound) => rewound,
            Err(error) => {
                say(
                    self.json,
                    &format!(
                        "(x_x) Undo failed; history was not changed: {}",
                        rewind_error(&error)
                    ),
                );
                return Ok(());
            }
        };
        let backup = match rewound.removed.first() {
            Some(Message::User { content }) => content.as_str(),
            _ => "",
        };
        if let Some(manager) = &self.memory_manager {
            let session_id = self.session.id().to_string();
            hermes_tools::memory_provider::with_manager(manager, |manager| {
                manager.on_session_switch(&session_id, "", false, true);
            });
        }
        let (text, suffix) = preview(backup, 60);
        let noun = if rewound.turns_undone == 1 {
            "turn"
        } else {
            "turns"
        };
        say(
            self.json,
            &format!(
                "(^_^)b Undid {} {noun} ({} message(s)). Backed up to: \"{text}{suffix}\"",
                rewound.turns_undone,
                rewound.removed.len()
            ),
        );
        let remaining = self.view().await?.len();
        say(
            self.json,
            &format!("  {remaining} message(s) remaining in history."),
        );
        if let (Some(manager), Some(since)) = (&self.checkpoints, undo_since) {
            let cwd = checkpoint_cwd(self);
            if let Some(hint) = hermes_tools::checkpoints::undo_hint_payload(
                Some(manager),
                &cwd.to_string_lossy(),
                Some(since),
            ) {
                say(self.json, &format!("  {}", hint.text));
            }
        }
        Ok(())
    }

    /// Active stored rows with timestamps, parsed as messages plus user-turn indices.
    async fn transcript_stamps(
        &self,
    ) -> Option<(Vec<hermes_tools::checkpoints::UndoMessageStamp>, Vec<usize>)> {
        let rows =
            hermes_sqlite::session_export_messages(self.root.clone(), self.session.id().clone())
                .await
                .ok()?;
        let mut stamps = Vec::with_capacity(rows.len());
        let mut user_indices = Vec::new();
        for row in &rows {
            let Ok(message) = serde_json::from_str::<Message>(&row.payload) else {
                continue;
            };
            if matches!(message, Message::User { .. }) {
                user_indices.push(stamps.len());
            }
            stamps.push(hermes_tools::checkpoints::UndoMessageStamp {
                timestamp: row.timestamp,
                compaction_summary: false,
            });
        }
        Some((stamps, user_indices))
    }

    async fn undo_span_before(&self, turns: usize) -> Option<f64> {
        let (stamps, user_indices) = self.transcript_stamps().await?;
        if user_indices.is_empty() {
            return None;
        }
        let cut = user_indices.len().saturating_sub(turns.max(1));
        let target_index = user_indices[cut];
        let target_timestamp = stamps.get(target_index).and_then(|stamp| stamp.timestamp);
        hermes_tools::checkpoints::undo_span_start(
            target_timestamp,
            stamps[..target_index].iter().map(|stamp| stamp.timestamp),
        )
    }

    /// `/diff session [--stat]` — cumulative checkpoint-baseline diff of everything changed in
    /// the working directory since the earliest retained checkpoint.
    fn diff_command(&self, args: &str) {
        let words: Vec<&str> = args.split_whitespace().collect();
        let stat_only = words
            .iter()
            .any(|word| matches!(word.to_ascii_lowercase().as_str(), "--stat" | "stat"));
        if !words
            .iter()
            .any(|word| word.eq_ignore_ascii_case("session"))
        {
            say(self.json, "  Usage: /diff session [--stat]");
            return;
        }
        let Some(manager) = self.checkpoints.as_ref() else {
            for line in [
                "Checkpoints are not enabled.",
                "Enable with: hermes --checkpoints",
                "Or in config.yaml: checkpoints: { enabled: true }",
            ] {
                say(self.json, &format!("  {line}"));
            }
            return;
        };
        if !manager.enabled() {
            say(self.json, "  Checkpoints are not enabled.");
            return;
        }
        if let Some(reason) = hermes_tools::checkpoints::unsupported_backend_reason_from_config(
            &crate::profiles::read_config(&self.root).unwrap_or_default(),
        ) {
            say(self.json, &format!("  {reason}"));
            return;
        }
        let cwd = checkpoint_cwd(self);
        let result = manager.session_diff(&cwd.to_string_lossy());
        for line in session_diff_lines(&result, stat_only) {
            say(self.json, &line);
        }
    }

    /// `/rollback [diff] <N|hash> [<file>|--all]` — list, diff, or restore checkpoints.
    async fn rollback(&mut self, args: &str) -> Result<()> {
        let Some(manager) = self.checkpoints.clone() else {
            for line in [
                "Checkpoints are not enabled.",
                "Enable with: hermes --checkpoints",
                "Or in config.yaml: checkpoints: { enabled: true }",
            ] {
                say(self.json, &format!("  {line}"));
            }
            return Ok(());
        };
        if !manager.enabled() {
            say(self.json, "  Checkpoints are not enabled.");
            return Ok(());
        }
        let cwd = checkpoint_cwd(self);
        let cwd_string = cwd.to_string_lossy().into_owned();
        if let Some(reason) = hermes_tools::checkpoints::unsupported_backend_reason_from_config(
            &crate::profiles::read_config(&self.root).unwrap_or_default(),
        ) {
            if args.trim().is_empty() {
                say(self.json, &format!("  {reason}"));
                say(
                    self.json,
                    &hermes_tools::checkpoints::format_checkpoint_list(
                        &manager.list_checkpoints(&cwd_string),
                        &cwd_string,
                    ),
                );
            } else {
                say(self.json, &format!("  {reason}"));
            }
            return Ok(());
        }
        let words: Vec<&str> = args.split_whitespace().collect();
        let restore_all = words
            .iter()
            .any(|word| matches!(word.to_ascii_lowercase().as_str(), "--all" | "--force"));
        let args: Vec<&str> = words
            .into_iter()
            .filter(|word| !matches!(word.to_ascii_lowercase().as_str(), "--all" | "--force"))
            .collect();
        if args.is_empty() {
            let checkpoints = manager.list_checkpoints(&cwd_string);
            if checkpoints.is_empty() {
                let all = manager.list_all_checkpoints();
                if !all.is_empty() {
                    say(
                        self.json,
                        &format!(
                            "  No checkpoints for {cwd_string} \u{2014} showing all directories."
                        ),
                    );
                    say(
                        self.json,
                        &hermes_tools::checkpoints::format_checkpoint_list(&all, "all directories"),
                    );
                    return Ok(());
                }
            }
            say(
                self.json,
                &hermes_tools::checkpoints::format_checkpoint_list(&checkpoints, &cwd_string),
            );
            return Ok(());
        }
        let is_diff = args[0].eq_ignore_ascii_case("diff");
        if is_diff && args.len() < 2 {
            say(self.json, "  Usage: /rollback diff <N>");
            return Ok(());
        }
        let checkpoints = manager.list_checkpoints(&cwd_string);
        if checkpoints.is_empty() {
            say(
                self.json,
                &format!("  No checkpoints found for {cwd_string}"),
            );
            return Ok(());
        }
        let target = args[if is_diff { 1 } else { 0 }];
        let target_hash =
            match hermes_tools::checkpoints::resolve_checkpoint_ref(&checkpoints, target) {
                Ok(hash) => hash,
                Err(error) => {
                    say(self.json, &format!("  {error}"));
                    return Ok(());
                }
            };
        if is_diff {
            let result = manager.diff(&cwd_string, &target_hash);
            if !result.success {
                say(
                    self.json,
                    &format!(
                        "  \u{274c} {}",
                        result
                            .error
                            .unwrap_or_else(|| "Could not generate diff".into())
                    ),
                );
                return Ok(());
            }
            if result.stat.is_empty() && result.diff.is_empty() {
                say(self.json, "  No changes since this checkpoint.");
                return Ok(());
            }
            if !result.stat.is_empty() {
                say(self.json, &format!("\n{}", result.stat));
            }
            if !result.diff.is_empty() {
                let lines: Vec<&str> = result.diff.lines().collect();
                if lines.len() > 80 {
                    say(self.json, &format!("\n{}", lines[..80].join("\n")));
                    say(
                        self.json,
                        &format!("  ... ({} more lines, showing first 80)", lines.len() - 80),
                    );
                } else {
                    say(self.json, &format!("\n{}", result.diff));
                }
            }
            return Ok(());
        }
        let file_path = args.get(1).copied();
        let taken =
            hermes_tools::checkpoints::checkpoint_taken_at(&manager, &cwd_string, &target_hash);
        let safe = !restore_all && file_path.is_none();
        let result = manager.restore(&cwd_string, &target_hash, file_path, safe);
        if !result.success {
            say(
                self.json,
                &format!(
                    "  \u{274c} {}",
                    result.error.unwrap_or_else(|| "Restore failed".into())
                ),
            );
            return Ok(());
        }
        let restored_to = result.restored_to.unwrap_or_default();
        let reason = result.reason.unwrap_or_default();
        match file_path {
            Some(file) => say(
                self.json,
                &format!("  \u{2705} Restored {file} from checkpoint {restored_to}: {reason}"),
            ),
            None => say(
                self.json,
                &format!("  \u{2705} Restored to checkpoint {restored_to}: {reason}"),
            ),
        }
        if let Some(skipped) = result
            .skipped_user_edits
            .as_ref()
            .filter(|files| !files.is_empty())
        {
            say(
                self.json,
                &format!(
                    "  \u{21b7} Kept your hand-edits: {}",
                    summarize_paths(skipped)
                ),
            );
            say(self.json, "  Use /rollback <N> --all to restore those too.");
        }
        if let Some(oversize) = result
            .skipped_oversize
            .as_ref()
            .filter(|files| !files.is_empty())
        {
            say(
                self.json,
                &format!(
                    "  \u{21b7} Kept (too large for checkpoints, no stored copy to revert to): {}",
                    summarize_paths(oversize)
                ),
            );
        }
        if let Some(failed) = result
            .failed_deletes
            .as_ref()
            .filter(|files| !files.is_empty())
        {
            say(
                self.json,
                &format!(
                    "  \u{26a0}\u{fe0f} Could not remove (left in place): {}",
                    summarize_paths(failed)
                ),
            );
        }
        say(
            self.json,
            "  A pre-rollback snapshot was saved automatically.",
        );
        if file_path.is_none() {
            self.rollback_chat_turn(taken).await?;
        }
        Ok(())
    }

    async fn rollback_chat_turn(&mut self, taken: Option<(f64, bool)>) -> Result<()> {
        let Some((stamps, user_indices)) = self.transcript_stamps().await else {
            return Ok(());
        };
        if !hermes_tools::checkpoints::rollback_rewinds_newest_turn(&stamps, &user_indices, taken) {
            return Ok(());
        }
        if self.session.rewind_user_turns(1).await.is_ok() {
            if let Some(manager) = &self.memory_manager {
                let session_id = self.session.id().to_string();
                hermes_tools::memory_provider::with_manager(manager, |manager| {
                    manager.on_session_switch(&session_id, "", false, true);
                });
            }
            say(
                self.json,
                "  Chat turn undone to match restored file state.",
            );
        }
        Ok(())
    }

    async fn history(&self) -> Result<()> {
        let messages = self.view().await?;
        if messages.is_empty() {
            say(self.json, "(._.) No conversation history yet.");
            return Ok(());
        }
        let rule = format!("+{}+", "-".repeat(50));
        for line in [
            String::new(),
            rule.clone(),
            format!(
                "|{}|",
                crate::slash::center("(^_^) Conversation History", 50)
            ),
            rule,
        ] {
            say(self.json, &line);
        }
        let mut index = 0;
        let mut hidden = 0;
        let flush = |hidden: &mut usize| {
            if *hidden == 0 {
                return;
            }
            say(self.json, "\n  [Tools]");
            say(
                self.json,
                &if *hidden == 1 {
                    "    (1 tool message hidden)".to_owned()
                } else {
                    format!("    ({hidden} tool messages hidden)")
                },
            );
            *hidden = 0;
        };
        for message in &messages {
            let (user, content, calls) = match message {
                Message::Tool { .. } => {
                    hidden += 1;
                    continue;
                }
                Message::User { content } => (true, content.as_str(), 0),
                Message::Assistant { content, .. } => (false, content.as_str(), 0),
                Message::AssistantToolCalls { calls, content, .. } => {
                    (false, content.as_deref().unwrap_or(""), calls.len())
                }
            };
            flush(&mut hidden);
            index += 1;
            let (text, suffix) = preview(content, 400);
            if user {
                say(self.json, &format!("\n  [You #{index}]"));
                say(self.json, &format!("    {text}{suffix}"));
                continue;
            }
            say(self.json, &format!("\n  [Hermes #{index}]"));
            let (text, suffix) = if content.is_empty() {
                let text = match calls {
                    0 => "(no text response)".to_owned(),
                    1 => "(requested 1 tool call)".to_owned(),
                    n => format!("(requested {n} tool calls)"),
                };
                (text, "")
            } else {
                (text, suffix)
            };
            say(self.json, &format!("    {text}{suffix}"));
        }
        flush(&mut hidden);
        say(self.json, "");
        Ok(())
    }

    /// Read-only context breakdown using the frozen prompt, active tool schemas and transcript.
    async fn context(&self, args: &str) -> Result<()> {
        let messages = self.view().await?;
        let prompt = self.system_prompt_text();
        let definitions = self.tools.inner.definitions()?;
        let memory = self.tools.inner.memory_blocks();
        let limit = self.compaction.as_ref().map_or(0, |p| p.context_length);
        let expanded = matches!(
            args.trim().to_lowercase().as_str(),
            "all" | "full" | "details"
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64());
        let prompt_cache = self.prompt_cache.as_ref().and_then(|host| {
            let window = host.window(now)?;
            hermes_providers::prompt_cache_lifecycle::clock::cache_window_payload(
                Some(&window),
                None,
                false,
                host.warming_disabled(),
            )
        });
        let cwd = checkpoint_cwd(self);
        let context_files = hermes_runtime::reliability::context::list_context_file_sources(
            Some(&cwd),
            Some(&self.root),
            (limit > 0).then_some(limit),
            true,
            false,
        );
        for line in crate::context_cmd::render(
            self.model.name(),
            &prompt,
            memory.as_deref(),
            &definitions,
            &messages,
            limit,
            expanded,
            &self.root,
            prompt_cache.as_ref(),
            &context_files,
            now,
        ) {
            say(self.json, &line);
        }
        Ok(())
    }

    /// The frozen model prompt, or the tool-built prompt for a fixture model without one.
    fn system_prompt_text(&self) -> String {
        if let Some(prompt) = self.model.system_prompt() {
            return prompt.to_owned();
        }
        let soul = crate::profiles::read_soul(&self.root).ok().flatten();
        self.tools.inner.system_prompt(soul).unwrap_or_default()
    }

    async fn usage(&self, args: &str) -> Result<()> {
        if !args.is_empty() {
            say(
                self.json,
                &format!(
                    "  Unknown /usage subcommand: {args}. Try /usage or /usage reset [--force]."
                ),
            );
            return Ok(());
        }
        if !self.agent_started {
            say(self.json, "(._.) No active agent -- send a message first.");
            return Ok(());
        }
        let totals = self
            .session
            .usage_totals()
            .await
            .map_err(anyhow::Error::from_boxed)?;
        if totals.api_call_count == 0 {
            say(self.json, "(._.) No API calls made yet in this session.");
            return Ok(());
        }
        let model = totals
            .model
            .clone()
            .or_else(|| self.model.name().map(str::to_owned))
            .unwrap_or_default();
        let prompt = totals.input_tokens + totals.cache_read_tokens + totals.cache_write_tokens;
        let completion = totals.output_tokens;
        let rows = |label: &str, value: i64| {
            say(
                self.json,
                &format!("  {label:<26} {:>10}", crate::slash::thousands(value)),
            );
        };
        say(self.json, "  \u{1f4ca} Session Token Usage");
        say(self.json, &format!("  {}", "\u{2500}".repeat(40)));
        say(self.json, &format!("  {:<26} {model}", "Model:"));
        rows("Input tokens:", totals.input_tokens);
        rows("Output tokens:", totals.output_tokens);
        if totals.reasoning_tokens != 0 {
            rows("\u{21b3} Reasoning (subset):", totals.reasoning_tokens);
        }
        rows("Prompt tokens (total):", prompt);
        rows("Completion tokens:", completion);
        rows("Total tokens:", prompt + completion);
        rows("API calls:", totals.api_call_count);
        say(
            self.json,
            &format!(
                "  {:<26} {:>10}",
                "Session duration:",
                duration_compact(self.started.elapsed().as_secs_f64())
            ),
        );
        say(self.json, &format!("  {}", "\u{2500}".repeat(40)));
        let messages = self.view().await?;
        let used = hermes_runtime::compaction::estimate_messages_tokens(&messages);
        let limit = self
            .compaction
            .as_ref()
            .map_or(0, |policy| policy.context_length);
        let percent = if limit == 0 {
            0.0
        } else {
            (used as f64 / limit as f64 * 100.0).min(100.0)
        };
        say(
            self.json,
            &format!(
                "  {:<17} ~{} / {} (~{percent:.0}%)",
                "Current context:",
                crate::slash::thousands(i64::try_from(used).unwrap_or(i64::MAX)),
                crate::slash::thousands(i64::try_from(limit).unwrap_or(i64::MAX)),
            ),
        );
        say(
            self.json,
            &format!("  {:<17} {}", "Messages:", messages.len()),
        );
        Ok(())
    }

    /// One summary call on `route`, recording its spend under the `compression` task whenever
    /// the provider answered, including a response that then failed validation.
    async fn summarize_on(
        &mut self,
        route: SummaryRoute,
        request: &[serde_json::Value],
    ) -> Result<(String, Option<hermes_contracts::TokenUsage>), AdapterError> {
        let outcome = self.model.summarize_counted_on(route, request).await;
        let usage = match &outcome {
            Ok((_, usage)) => *usage,
            Err(error) => hermes_runtime::compaction::failure::failure_usage(&**error),
        };
        if let Some(usage) = usage {
            let record = hermes_runtime::pricing::usage_record(
                self.model.summary_billing_route(route).as_ref(),
                usage,
            );
            let _ = self
                .session
                .record_auxiliary_usage("compression", &record)
                .await;
        }
        outcome
    }

    /// `/compress [here [N] | <focus>] [--preview]` (`_manual_compress`): summarize the
    /// whole history (or only the head before the last N exchanges) without the automatic
    /// threshold or failure cooldown. Preview and apply share the manual-compress core with
    /// injectable summary/clock seams; the active session guard records success/failure/refusal.
    async fn compress(&mut self, args: &str) -> Result<()> {
        use hermes_runtime::compaction::SummaryFailure;
        let rows = self
            .session
            .load()
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("load session")?;
        let persisted = self
            .session
            .compaction()
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("load compaction")?;
        let transcript = hermes_runtime::compaction::apply(rows.clone(), persisted.as_ref());
        if transcript.len() < crate::manual_compress::MIN_MESSAGES {
            say(
                self.json,
                &format!(
                    "(._.) Not enough conversation to compress (need at least {} messages).",
                    crate::manual_compress::MIN_MESSAGES
                ),
            );
            return Ok(());
        }
        if !self.agent_started {
            say(self.json, "(._.) No active agent -- send a message first.");
            return Ok(());
        }
        let request = crate::manual_compress::parse_compress_args(args);
        if request.aggressive {
            say(
                self.json,
                &format!("(._.) {}", crate::manual_compress::AGGRESSIVE_UNSUPPORTED),
            );
            if !request.preview {
                return Ok(());
            }
        }
        let Some(policy) = self.compaction.clone() else {
            return Ok(());
        };
        let before = transcript.len();
        let before_tokens = self.request_tokens(&transcript)?;
        let json = self.json;
        let report = |icon: &str, headline: String, token_line: String, note: Option<String>| {
            say(json, &format!("  {icon} {headline}"));
            say(json, &format!("     {token_line}"));
            if let Some(note) = note {
                say(json, &format!("     {note}"));
            }
        };
        let unchanged = format!(
            "Approx request size: ~{} tokens (unchanged)",
            crate::slash::thousands(i64::try_from(before_tokens).unwrap_or(i64::MAX))
        );
        let prepared = match crate::manual_compress::prepare_manual(
            &transcript,
            &request,
            &policy,
            before_tokens,
            self.session.id().as_str(),
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                say(
                    self.json,
                    &format!("  \u{274c} Compression failed: {error}"),
                );
                return Ok(());
            }
        };
        let prepared = match prepared {
            crate::manual_compress::ManualPlan::Preview(preview) => {
                for line in preview.lines {
                    say(self.json, &format!("\u{1f5dc}\u{fe0f}  {line}"));
                }
                return Ok(());
            }
            crate::manual_compress::ManualPlan::NoChanges { before } => {
                report(
                    "\u{1f5dc}\u{fe0f}",
                    format!("No changes from compression: {before} messages"),
                    unchanged,
                    None,
                );
                return Ok(());
            }
            crate::manual_compress::ManualPlan::Ready(mut prepared) => {
                let memory_context = match crate::memory_host::manual_compress_memory_context(
                    self.memory_manager.as_ref(),
                    &transcript,
                    policy.checkpoint_required,
                ) {
                    Ok(context) => context,
                    Err(error) => {
                        say(
                            self.json,
                            &format!("  \u{274c} Compression failed: {error}"),
                        );
                        return Ok(());
                    }
                };
                if let Err(error) = crate::manual_compress::apply_manual_memory_context(
                    &mut prepared,
                    &policy,
                    &memory_context,
                ) {
                    say(
                        self.json,
                        &format!("  \u{274c} Compression failed: {error}"),
                    );
                    return Ok(());
                }
                prepared
            }
        };
        let keep_last = request.keep_last_or_default();
        if prepared.partial {
            say(
                self.json,
                &format!(
                    "\u{1f5dc}\u{fe0f}  Summarizing up to here: {before} messages, keeping last {keep_last} exchange(s) verbatim..."
                ),
            );
        } else if let Some(focus) = &request.focus_topic {
            say(
                self.json,
                &format!("\u{1f5dc}\u{fe0f}  Compressing {before} messages, focus: \"{focus}\"..."),
            );
        } else {
            say(
                self.json,
                &format!("\u{1f5dc}\u{fe0f}  Compressing {before} messages..."),
            );
        }
        // Same routing as automatic compaction: the configured summary route first, then one
        // main-model retry when a distinct summary model failed for any reason but no-provider.
        let mut outcome = self
            .summarize_on(SummaryRoute::Configured, &prepared.request)
            .await;
        let mut access_carried = false;
        if let Err(error) = &outcome
            && self.model.has_distinct_summary_model()
        {
            let first = SummaryFailure::from_error(&**error);
            if !first.is_no_provider() {
                access_carried =
                    hermes_runtime::compaction::CompactionGuard::is_access_failure(&first);
                outcome = self
                    .summarize_on(SummaryRoute::Main, &prepared.request)
                    .await;
            }
        }
        let summary_result = match outcome {
            Ok((summary, _)) => Ok(summary),
            Err(error) => Err(SummaryFailure::from_error(&*error)),
        };
        let mut guard = self
            .session
            .compaction_guard()
            .await
            .map_err(anyhow::Error::from_boxed)?
            .unwrap_or_default();
        let now = policy.now();
        let after_tokens =
            |messages: &[Message]| self.request_tokens(messages).unwrap_or(before_tokens);
        let applied = crate::manual_compress::finalize_manual(
            &prepared,
            &policy,
            self.session.id().as_str(),
            summary_result,
            access_carried,
            &mut guard,
            now,
            after_tokens,
            &|text: &str| hermes_tools::redact::redact_sensitive_text(text, true),
        );
        self.session
            .save_compaction_guard(&guard)
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("save compaction guard")?;
        match applied {
            crate::manual_compress::ManualApply::Aborted { feedback } => {
                report(
                    "\u{26a0}\u{fe0f}",
                    feedback.headline,
                    feedback.token_line,
                    feedback.note,
                );
            }
            crate::manual_compress::ManualApply::Refused { feedback } => {
                report(
                    "\u{26a0}\u{fe0f}",
                    feedback.headline,
                    feedback.token_line,
                    feedback.note,
                );
            }
            crate::manual_compress::ManualApply::Committed {
                replacement,
                feedback,
                ..
            } => {
                self.session
                    .save_compaction(&hermes_runtime::compaction::Compaction {
                        covered: rows.len(),
                        messages: replacement.clone(),
                    })
                    .await
                    .map_err(anyhow::Error::from_boxed)
                    .context("save compaction")?;
                if let Some(rebuilt) = self.tools.inner.rebuilt_system_prompt()
                    && let Some(previous) = self
                        .session
                        .replace_system_prompt(&rebuilt)
                        .await
                        .map_err(anyhow::Error::from_boxed)
                        .context("save rebuilt system prompt")?
                    && previous != rebuilt
                {
                    self.model.replace_system_prompt(&previous, &rebuilt);
                }
                let icon = if feedback.fallback_used {
                    "\u{26a0}\u{fe0f}"
                } else {
                    "\u{2705}"
                };
                report(icon, feedback.headline, feedback.token_line, feedback.note);
            }
        }
        Ok(())
    }

    /// `/model ...` (`_handle_model_switch`): typed switches, `--reasoning`, `--refresh`,
    /// `--runtime` and the line picker.
    async fn model_command(&mut self, args: &str) {
        let normalized = normalize_dash_flags(args);
        let trimmed = normalized.trim();
        if let Some(runtime_args) = runtime_flag_args(trimmed) {
            self.codex_runtime(&runtime_args);
            return;
        }
        if trimmed.is_empty() {
            self.show_model_picker().await;
            return;
        }
        let request = match SwitchRequest::parse(trimmed) {
            Ok(request) => request,
            Err(message) => {
                say(self.json, &format!("  \u{2717} {message}"));
                return;
            }
        };
        if request.refresh {
            say(self.json, "  Cleared model picker cache. Refreshing...");
        }
        if request.target.is_none() && request.provider.is_none() {
            self.show_model_picker().await;
            return;
        }
        let _ = request.refresh;
        if let Err(message) = self.try_switch_request(request).await {
            say(self.json, &format!("  \u{2717} {message}"));
        }
    }

    async fn collect_picker_providers(&self) -> Vec<PickerProvider> {
        let raw = crate::profiles::read_config(&self.root).unwrap_or_default();
        let config = hermes_config::model::ModelConfig::parse_for_profile(&self.root, &raw)
            .unwrap_or_default();
        let mut providers = Vec::new();
        for entry in &config.custom_providers.entries {
            let slug = entry
                .provider_key
                .clone()
                .unwrap_or_else(|| entry.name.clone());
            let route = hermes_providers::custom::route(entry, None, None, None, None);
            let current = self.provider.as_deref().is_some_and(|provider| {
                provider.eq_ignore_ascii_case(&route.provider)
                    || provider.eq_ignore_ascii_case(&slug)
                    || provider.eq_ignore_ascii_case(&entry.name)
            });
            let mut models = declared_models(&raw, entry);
            if let Some(model) = entry.model.clone().filter(|model| !model.trim().is_empty())
                && !models.iter().any(|existing| existing == &model)
            {
                models.push(model);
            }
            if current
                && let Some(name) = self.model.name()
                && !models.iter().any(|model| model == name)
            {
                models.insert(0, name.to_owned());
            }
            if models.is_empty() {
                models = detect_models(&route.base_url, &route.key).await;
            }
            providers.push(PickerProvider {
                slug,
                label: entry.name.clone(),
                current,
                models,
            });
        }
        for profile in hermes_providers::profiles::ALL {
            if profile.route_as.is_some() {
                continue;
            }
            let current = self
                .provider
                .as_deref()
                .is_some_and(|provider| provider.eq_ignore_ascii_case(profile.name));
            let Ok(Some(route)) =
                hermes_providers::custom::builtin_route_pooled(profile.name, &self.root)
            else {
                continue;
            };
            let mut models = Vec::new();
            if current && let Some(name) = self.model.name() {
                models.push(name.to_owned());
            }
            if models.is_empty() {
                models = detect_models(&route.base_url, &route.key).await;
            }
            if models.is_empty()
                && !current
                && !hermes_providers::registry::requires_credential(profile)
            {
                continue;
            }
            providers.push(PickerProvider {
                slug: route.provider.clone(),
                label: profile.display_name.unwrap_or(profile.name).to_owned(),
                current,
                models,
            });
        }
        providers
    }

    async fn show_model_picker(&mut self) {
        let providers = self.collect_picker_providers().await;
        let current_model = self.model.name().unwrap_or("(scripted fixture)");
        say(self.json, &format!("  Current model: {current_model}"));
        if providers.is_empty() {
            say(self.json, "  No authenticated providers found.");
            say(self.json, "");
            for line in model_usage_lines() {
                say(self.json, &line);
            }
            self.pending_picker = None;
            return;
        }
        say(self.json, "  Model picker");
        say(self.json, "  Providers:");
        for (index, provider) in providers.iter().enumerate() {
            let current = if provider.current { " [current]" } else { "" };
            let models = if provider.models.is_empty() {
                String::new()
            } else {
                format!(" — {}", provider.models.join(", "))
            };
            say(
                self.json,
                &format!(
                    "    {}. {} ({}){current}{models}",
                    index + 1,
                    provider.label,
                    provider.slug
                ),
            );
        }
        say(self.json, "  Select a provider by number.");
        self.pending_picker = Some(ModelPicker {
            providers,
            models: None,
        });
    }

    async fn consume_picker_selection(&mut self, text: &str) {
        let Some(picker) = self.pending_picker.as_ref() else {
            return;
        };
        let Ok(index) = text.trim().parse::<usize>() else {
            return;
        };
        if let Some((slug, _label, models)) = picker.models.clone() {
            if index == 0 || index > models.len() {
                say(self.json, "  Invalid selection.");
                return;
            }
            self.pending_picker = None;
            let request = SwitchRequest {
                target: Some(models[index - 1].clone()),
                provider: Some(slug),
                ..SwitchRequest::default()
            };
            if let Err(message) = self.try_switch_request(request).await {
                say(self.json, &format!("  \u{2717} {message}"));
            }
            return;
        }
        if index == 0 || index > picker.providers.len() {
            say(self.json, "  Invalid selection.");
            return;
        }
        let provider = picker.providers[index - 1].clone();
        let _ = provider.label;
        if provider.models.len() > 1 {
            say(
                self.json,
                &format!("  Models for {} ({}):", provider.label, provider.slug),
            );
            for (position, model) in provider.models.iter().enumerate() {
                say(self.json, &format!("    {}. {model}", position + 1));
            }
            say(self.json, "  Choose a model by number.");
            if let Some(picker) = self.pending_picker.as_mut() {
                picker.models = Some((provider.slug, provider.label, provider.models));
            }
            return;
        }
        self.pending_picker = None;
        let request = SwitchRequest {
            target: provider.models.into_iter().next(),
            provider: Some(provider.slug),
            ..SwitchRequest::default()
        };
        if let Err(message) = self.try_switch_request(request).await {
            say(self.json, &format!("  \u{2717} {message}"));
        }
    }

    /// `/model --runtime`: toggle `model.openai_runtime` (`codex_runtime_switch.py`).
    fn codex_runtime(&self, arg: &str) {
        let raw = arg.trim().to_lowercase();
        let new_value = if raw.is_empty() {
            None
        } else {
            let mapped = match raw.as_str() {
                "on" | "codex" | "enable" => "codex_app_server",
                "off" | "default" | "disable" | "hermes" => "auto",
                other => other,
            };
            if matches!(mapped, "auto" | "codex_app_server") {
                Some(mapped.to_owned())
            } else {
                say(
                    self.json,
                    &format!(
                        "❌ Unknown runtime '{raw}'. Use one of: auto, codex_app_server, on, off"
                    ),
                );
                return;
            }
        };
        let raw_config = crate::profiles::read_config(&self.root).unwrap_or_default();
        let config =
            hermes_config::document::merged_config(&raw_config).unwrap_or(serde_json::Value::Null);
        let current = config
            .get("model")
            .and_then(|model| model.get("openai_runtime"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .map(str::to_lowercase)
            .filter(|value| matches!(value.as_str(), "auto" | "codex_app_server"))
            .unwrap_or_else(|| "auto".to_owned());
        let codex_bin = config
            .get("model")
            .and_then(|model| model.get("codex_bin"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("codex")
            .to_owned();
        let check_binary = || codex_binary(&codex_bin);
        if new_value.is_none() {
            let status = match check_binary() {
                (true, Some(version)) if !version.is_empty() => format!("OK {version}"),
                (true, _) => "OK".to_owned(),
                (false, Some(message)) if !message.is_empty() => {
                    format!("not available — {message}")
                }
                (false, _) => "not available — install with `npm i -g @openai/codex`".to_owned(),
            };
            say(self.json, &format!("  ✓ openai_runtime: {current}"));
            say(self.json, &format!("    codex CLI: {status}"));
            return;
        }
        let new_value = new_value.expect("checked");
        let reapplying = new_value == current && new_value == "codex_app_server";
        if new_value == current && !reapplying {
            say(
                self.json,
                &format!("  ✓ openai_runtime already set to {current}"),
            );
            return;
        }
        if new_value == "codex_app_server" {
            let (ok, detail) = check_binary();
            if !ok {
                let reason = detail
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or_else(|| "codex CLI not available".to_owned());
                say(
                    self.json,
                    &format!("  ✗ Cannot enable codex_app_server runtime: {reason}"),
                );
                say(self.json, "    Install with: npm i -g @openai/codex");
                return;
            }
        }
        if !reapplying
            && let Err(error) =
                crate::profiles::set_config_value(&self.root, "model", "openai_runtime", &new_value)
        {
            say(
                self.json,
                &format!("  ✗ updated config in memory but persist failed: {error:#}"),
            );
            return;
        }
        let mut lines = Vec::new();
        if reapplying {
            lines.push(
                "openai_runtime already set to codex_app_server — re-applying migration".to_owned(),
            );
        } else {
            lines.push(format!("openai_runtime: {current} → {new_value}"));
        }
        if new_value == "codex_app_server" {
            if let (true, Some(version)) = check_binary()
                && !version.is_empty()
            {
                lines.push(format!("codex CLI: {version}"));
            }
            lines.push(
                "OpenAI/Codex turns now run through `codex app-server` (terminal/file ops/patching inside Codex; Hermes tools available via MCP callback)."
                    .to_owned(),
            );
            lines.push(
                "Effective on next session — current cached agent keeps the prior runtime to preserve prompt cache."
                    .to_owned(),
            );
        } else {
            lines.push("OpenAI/Codex turns will use the default Hermes runtime.".to_owned());
            lines.push("Effective on next session.".to_owned());
        }
        for (index, line) in lines.iter().enumerate() {
            if index == 0 && line.starts_with("openai_runtime") {
                say(self.json, &format!("  ✓ {line}"));
            } else {
                say(self.json, &format!("    {line}"));
            }
        }
        say(
            self.json,
            "    Tip: `/reset` starts a new session immediately.",
        );
    }

    async fn try_switch_request(&mut self, request: SwitchRequest) -> Result<(), String> {
        let session_id = self.session.id().to_string();
        let raw = crate::profiles::read_config(&self.root).map_err(|e| e.to_string())?;
        let config = hermes_config::model::ModelConfig::parse_for_profile(&self.root, &raw)
            .map_err(|e| format!("Could not reload profile model settings: {e}"))?;
        let old_name = self.model.name().map(str::to_owned);
        let Some(old_name) = old_name else {
            return Err("The scripted fixture model cannot be switched.".to_owned());
        };
        let old_reasoning = self.model.reasoning().cloned();
        let requested_reasoning = request
            .reasoning_effort
            .as_deref()
            .and_then(parse_reasoning_level);

        // Resolve the target route: (model, provider name, custom route).
        let reset = request.target.as_deref().is_some_and(is_reset_token);
        let mut custom: Option<crate::providers::Route> = None;
        let mut builtin = false;
        let provider_name: Option<String>;
        let target: String;
        if reset {
            let configured_provider = config
                .provider
                .clone()
                .filter(|name| !name.eq_ignore_ascii_case("auto"));
            custom =
                crate::providers::main_route_for_profile(Some(&self.root), &config, None, None)
                    .map(|route| route.with_session_id(Some(&session_id)));
            target = config
                .model
                .clone()
                .or_else(|| custom.as_ref().and_then(|route| route.model.clone()))
                .ok_or("No default model is configured in config.yaml.")?;
            provider_name = custom
                .as_ref()
                .map(|route| route.provider.clone())
                .or(configured_provider);
            if target == old_name && provider_name == self.provider {
                self.restore = None;
                self.reasoning_restore = None;
                self.review_restore = None;
                say(
                    self.json,
                    &format!("  Already on the configured default: {target}"),
                );
                return Ok(());
            }
        } else if let Some(name) = &request.provider {
            let route = match crate::providers::find(&config.custom_providers, name) {
                Some(entry) => crate::providers::route(entry, None, None, None, None)
                    .with_session_id(Some(&session_id)),
                None => crate::providers::builtin_route_pooled(name, &self.root)?.inspect(|_| builtin = true).ok_or_else(|| {
                    format!("Unknown provider '{name}'. Run `hermes auth` to see the provider list, or add a custom provider to config.yaml.")
                })?,
            };
            let display_name = route.provider.clone();
            target = match request
                .target
                .clone()
                .filter(|target| !target.trim().is_empty())
            {
                Some(target) => target,
                None => {
                    if let Some(model) =
                        route.model.clone().filter(|model| !model.trim().is_empty())
                    {
                        model
                    } else {
                        let detected = detect_models(&route.base_url, &route.key).await;
                        if detected.len() == 1 {
                            detected[0].clone()
                        } else {
                            return Err(format!(
                                "No model detected on {display_name} ({}). Specify the model explicitly: /model <model-name> --provider {name}.",
                                route.base_url
                            ));
                        }
                    }
                }
            };
            provider_name = Some(route.provider.clone());
            custom = Some(route);
        } else {
            target = request.target.clone().unwrap_or_default();
            provider_name = self.provider.clone();
        }

        // `resolve_persist_behavior`: a fresh install's first pick persists.
        let persist = !reset
            && !request.once
            && !request.session
            && (request.global
                || config.persist_switch_by_default
                || (config.model.is_none() && config.provider.is_none()));

        // Swap the client. A name-only switch on the current route changes the name in place.
        let rebuild = reset || request.provider.is_some();
        let mut base_url: Option<String> = None;
        let mut api_mode: Option<&'static str> = None;
        let mut new_main: Option<crate::background_review::MainRoute> = None;
        let displaced = if rebuild {
            let base = custom
                .as_ref()
                .map(|route| route.base_url.clone())
                .or_else(|| config.base_url.clone())
                .ok_or("set model.base_url in the selected profile")?;
            let mode = match &custom {
                Some(route) => route.mode,
                None => crate::ApiMode::resolve_for(
                    provider_name.as_deref(),
                    None,
                    config.api_mode.as_deref(),
                    &base,
                    Some(&target),
                )
                .map_err(|e| e.to_string())?,
            };
            let definitions = self.tools.inner.definitions().map_err(|e| e.to_string())?;
            let prompt = self.model.system_prompt().map(str::to_owned);
            let static_prefix = self.tools.inner.static_system_prefix(
                crate::profiles::read_soul(&self.root)
                    .ok()
                    .flatten()
                    .as_deref(),
            );
            let built = crate::providers::build(crate::providers::Build {
                base_url: &base,
                model: target.clone(),
                mode,
                stream: self.stream,
                definitions,
                session_system_prompt: prompt.clone(),
                system_prompt: prompt,
                static_system_prefix: static_prefix,
                provider: provider_name.as_deref(),
                session_source: Some("cli"),
                custom_providers: Some(&config.custom_providers),
                cache_ttl: config.cache_ttl,
                route_ttl_ceilings: &config.route_ttl_ceilings,
                reasoning: requested_reasoning
                    .clone()
                    .or_else(|| config.reasoning_for_model(&target)),
            })
            .map(|built| built.with_native_options(&config.native))
            .and_then(|built| built.with_default_headers(&config.default_headers))
            .map(|built| {
                built
                    .with_session_scope(Some(session_id.as_str()))
                    .with_profile_rejected_thinking(&self.root)
            })
            .and_then(|built| match &custom {
                Some(route) => crate::providers::finish(built, route),
                None => Ok(built),
            })
            .and_then(|built| {
                let pool_key = hermes_providers::pool::route_pool_key(
                    provider_name.as_deref(),
                    custom.as_ref(),
                );
                built
                    .with_pool(hermes_providers::pool::lease(
                        &self.root,
                        pool_key.as_deref(),
                    ))
                    .map(|built| {
                        built.with_error_classification_hook(self.plugin_host.clone().map(|host| {
                            host as Arc<dyn hermes_providers::pool::ErrorClassificationHook>
                        }))
                    })
            })
            .map_err(|e| format!("Could not switch to {target}: {e:#}"))?;
            let built = crate::auxiliary::apply_for_native_with_headers(
                &self.root,
                Some(&session_id),
                built,
                &target,
                &config.compression,
                &config.custom_providers,
                &config.native,
                &config.default_headers,
            );
            let built = built.with_native_compaction(
                config.compression.codex_responses_native.unwrap_or(false),
                config.compression.codex_responses_compact_threshold,
                self.compaction
                    .as_ref()
                    .map(|policy| policy.threshold_tokens()),
                config.compression.checkpoint_required.unwrap_or(false),
            );
            new_main = Some(crate::background_review::MainRoute {
                base_url: base.clone(),
                model: target.clone(),
                mode,
                provider: provider_name.clone(),
                cache_ttl: config.cache_ttl,
                route_ttl_ceilings: config.route_ttl_ceilings.clone(),
                reasoning: requested_reasoning
                    .clone()
                    .or_else(|| config.reasoning_for_model(&target)),
                custom: custom.map(std::sync::Arc::new),
                default_headers: config.default_headers.clone(),
                session_scope: Some(session_id.clone()),
                native: config.native.clone(),
            });
            base_url = Some(base);
            api_mode = Some(mode.wire_name());
            Some(std::mem::replace(&mut self.model, built))
        } else {
            if !self.model.set_name(&target, &config) {
                return Err("The scripted fixture model cannot be switched.".to_owned());
            }
            None
        };
        // The reviewer's main route moves with the switch (upstream resolves it from the live
        // agent); a `--once` override puts the previous one back with the model.
        if let Some(reviewer) = &self.reviewer {
            if request.once && self.restore.is_none() {
                self.review_restore = Some(reviewer.main());
            }
            match new_main {
                Some(main) => reviewer.set_main(main),
                None => reviewer.set_main_model(
                    &target,
                    requested_reasoning
                        .clone()
                        .or_else(|| config.reasoning_for_model(&target)),
                ),
            }
        }
        if request.once {
            // A second `--once` before the turn restores to the route before the first.
            if self.restore.is_none() {
                self.restore = Some(match displaced {
                    Some(old) => Restore::Model(Box::new(old), self.provider.clone()),
                    None => Restore::Name(old_name.clone()),
                });
                self.reasoning_restore = Some(old_reasoning);
            }
        } else {
            self.restore = None;
            self.reasoning_restore = None;
            self.review_restore = None;
        }
        self.provider = provider_name.clone();
        self.tools.inner.set_prompt_identity(PromptIdentity::new(
            Some(target.clone()),
            provider_name.clone(),
            "cli",
        ));

        let label = provider_name
            .clone()
            .unwrap_or_else(|| "the configured endpoint".to_owned());
        self.pending_note = Some(format!(
            "[Note: model was just switched from {old_name} to {target} via {label}. {}Adjust your self-identification accordingly.]",
            if request.once {
                "This override applies to the next turn only. "
            } else {
                ""
            }
        ));
        say(self.json, &format!("  \u{2713} Model switched: {target}"));
        if let Some(name) = &provider_name {
            say(self.json, &format!("    Provider: {name}"));
        }
        if let (Some(effort), Some(parsed)) = (
            request.reasoning_effort.as_deref(),
            requested_reasoning.clone(),
        ) {
            self.model.set_reasoning(Some(parsed));
            let effort = effort.trim();
            let saved = !request.once
                && persist
                && crate::profiles::set_config_value(
                    &self.root,
                    "agent",
                    "reasoning_effort",
                    &effort.to_lowercase(),
                )
                .is_ok();
            if saved {
                say(
                    self.json,
                    &format!("    Reasoning effort: {effort} (saved to config)"),
                );
            } else {
                say(self.json, &format!("    Reasoning effort: {effort}"));
            }
        }
        let mut persisted = false;
        if persist {
            let mut result =
                crate::profiles::set_config_value(&self.root, "model", "default", &target);
            if result.is_ok()
                && let Some(name) = &provider_name
            {
                result = crate::profiles::set_config_value(&self.root, "model", "provider", name);
            }
            // The route's endpoint and wire mode replace the old provider's (never linger);
            // an inline key belongs to one endpoint, so a built-in target drops a stale one.
            if result.is_ok()
                && let (Some(url), Some(mode)) = (&base_url, api_mode)
            {
                result = crate::profiles::set_config_value(&self.root, "model", "base_url", url)
                    .and_then(|()| {
                        crate::profiles::set_config_value(&self.root, "model", "api_mode", mode)
                    });
                if result.is_ok() && builtin {
                    for key in ["api_key", "key_env", "api_key_env"] {
                        result = result.and_then(|()| {
                            crate::profiles::unset_config_value(&self.root, "model", key)
                        });
                    }
                }
            }
            match result {
                Ok(()) => persisted = true,
                Err(error) => say(
                    self.json,
                    &format!("    Could not save to config.yaml: {error:#}"),
                ),
            }
        }
        if persisted {
            say(self.json, "    Saved to config.yaml");
        } else if request.once {
            say(
                self.json,
                "    (next turn only \u{2014} restores after one response)",
            );
        } else {
            say(
                self.json,
                "    (session only \u{2014} add --global to persist)",
            );
        }
        // The row records what this session runs even on `--global`; `--once` never touches it.
        if !request.once {
            let route = hermes_sqlite::SessionRoute {
                model: target.clone(),
                provider: provider_name,
                base_url,
                api_mode: api_mode.map(str::to_owned),
            };
            if let Err(error) = hermes_sqlite::set_session_route(
                self.root.clone(),
                self.session.id().clone(),
                route,
            )
            .await
            {
                say(
                    self.json,
                    &format!("    Could not update the session's model: {error}"),
                );
            }
        }
        Ok(())
    }

    /// After a turn, put back the route a `/model --once` displaced.
    fn restore_once(&mut self) {
        if let (Some(reviewer), Some(main)) = (&self.reviewer, self.review_restore.take()) {
            reviewer.set_main(main);
        }
        match self.restore.take() {
            None => {}
            Some(Restore::Model(old, provider)) => {
                self.model = *old;
                self.provider = provider;
            }
            Some(Restore::Name(name)) => {
                let config = crate::profiles::read_config(&self.root)
                    .ok()
                    .and_then(|raw| {
                        hermes_config::model::ModelConfig::parse_for_profile(&self.root, &raw).ok()
                    })
                    .unwrap_or_default();
                self.model.set_name(&name, &config);
            }
        }
        if let Some(reasoning) = self.reasoning_restore.take() {
            self.model.set_reasoning(reasoning);
        }
        self.tools.inner.set_prompt_identity(self.prompt_identity());
    }

    fn prompt_identity(&self) -> PromptIdentity {
        PromptIdentity::new(
            self.model.name().map(str::to_owned),
            self.provider.clone(),
            "cli",
        )
    }

    /// Adopt an operator prompt-refresh request recorded after this warm session's prompt was
    /// built, as upstream `refresh_warm_prompt` does for a warm agent.
    async fn refresh_prompt_if_requested(&mut self) -> Result<()> {
        let identity = self.prompt_identity();
        self.tools.inner.set_prompt_identity(identity);
        let soul = crate::profiles::read_soul(&self.root)?;
        if let Some(fresh) = crate::session_prompt::apply_refresh_epoch(
            &self.root,
            self.session.id(),
            &self.tools.inner,
            soul,
        )
        .await?
        {
            match self.model.system_prompt().map(str::to_owned) {
                Some(previous) if previous != fresh => {
                    self.model.replace_system_prompt(&previous, &fresh);
                }
                None => self.model.set_system_prompt(Some(fresh)),
                _ => {}
            }
        }
        Ok(())
    }

    /// Rough tokens in the frozen prompt, tool schemas and transcript.
    async fn context_estimate(&self) -> Result<u64> {
        let messages = self.view().await?;
        self.request_tokens(&messages)
    }

    /// `estimate_request_tokens_rough`: transcript + system prompt + tool schemas.
    fn request_tokens(&self, messages: &[Message]) -> Result<u64> {
        let tools = self.tools.inner.definitions()?;
        Ok(hermes_runtime::compaction::estimate_request_tokens(
            messages,
            &self.system_prompt_text(),
            &tools,
        ))
    }

    /// `_show_session_status`: the gateway-style session report.
    async fn status(&self) -> Result<()> {
        let id = self.session.id().to_string();
        let title = self
            .session
            .title()
            .await
            .map_err(anyhow::Error::from_boxed)?
            .or_else(|| self.pending_title.clone())
            .unwrap_or_default();
        let tokens = if self.agent_started {
            let totals = self
                .session
                .usage_totals()
                .await
                .map_err(anyhow::Error::from_boxed)?;
            totals.input_tokens
                + totals.cache_read_tokens
                + totals.cache_write_tokens
                + totals.output_tokens
        } else {
            0
        };
        let created = chrono::Local::now() - chrono::Duration::from_std(self.started.elapsed())?;
        let stamp = created.format("%Y-%m-%d %H:%M");
        let path = self.root.display().to_string();
        let path = match std::env::var("HOME") {
            Ok(home) if !home.is_empty() && path.starts_with(&home) => {
                format!("~{}", &path[home.len()..])
            }
            _ => path,
        };
        let model = self.model.name().filter(|name| !name.is_empty());
        let policy = hermes_config::approval::ApprovalPolicy::parse(
            &crate::profiles::read_config(&self.root)?,
        )?;
        let mut lines = vec![
            "Hermes CLI Status".to_owned(),
            String::new(),
            format!("Session ID: {id}"),
            format!("Path: {path}"),
        ];
        if !title.is_empty() {
            lines.push(format!("Title: {title}"));
        }
        lines.push(format!(
            "Model: {} ({})",
            model.unwrap_or("(unknown)"),
            self.provider.as_deref().unwrap_or("unknown")
        ));
        let config = hermes_config::model::ModelConfig::parse_for_profile(
            &self.root,
            &crate::profiles::read_config(&self.root)?,
        )?;
        let reasoning = self
            .model
            .reasoning()
            .cloned()
            .or_else(|| self.reasoning_override.clone().flatten())
            .or_else(|| model.and_then(|name| config.reasoning_for_model(name)));
        match reasoning {
            Some(hermes_config::model::ReasoningConfig::Disabled) => {
                lines.push("Reasoning: off".to_owned());
            }
            Some(hermes_config::model::ReasoningConfig::Effort(effort)) => {
                lines.push(format!("Reasoning: {effort}"));
            }
            None => {}
        }
        lines.push(format!("Approvals: {}", approval_mode_name(policy.mode)));
        let limit = self.compaction.as_ref().map_or(0, |p| p.context_length);
        if self.agent_started && limit > 0 {
            let used = self.context_estimate().await?.min(limit);
            let left = 100u64.saturating_sub(used * 100 / limit);
            lines.push(format!(
                "Context: {left}% left \u{b7} {} / {} tokens used (estimated)",
                crate::slash::thousands(i64::try_from(used).unwrap_or(i64::MAX)),
                crate::slash::thousands(i64::try_from(limit).unwrap_or(i64::MAX)),
            ));
        }
        lines.push(format!("Created: {stamp}"));
        lines.push(format!("Last Activity: {stamp}"));
        lines.push(format!("Tokens: {}", crate::slash::thousands(tokens)));
        lines.push("Agent Running: No".to_owned());
        lines.extend(crate::egress::status_lines(&self.root));
        for line in lines {
            say(self.json, &line);
        }
        Ok(())
    }

    /// `_toggle_yolo`: flip the live session bypass. A process-level `HERMES_YOLO_MODE`
    /// (resolved through the profile `.env`, never written back) is locked on.
    fn yolo(&self) {
        if hermes_tools::write_file::process_yolo() {
            say(
                self.json,
                "  \u{26a1} YOLO is locked ON for this process (started with --yolo / HERMES_YOLO_MODE). /yolo cannot disable it \u{2014} restart without the flag to re-enable approvals.",
            );
            return;
        }
        let enabled = !self.tools.session_yolo.fetch_not(Ordering::Relaxed);
        if enabled {
            say(
                self.json,
                "  \u{26a1} YOLO mode ON \u{2014} all commands auto-approved. Use with caution.",
            );
        } else {
            say(
                self.json,
                "  \u{26a0} YOLO mode OFF \u{2014} dangerous commands will require approval.",
            );
        }
    }

    /// `_handle_memory_command`: pending-write review and the `memory.write_approval` gate.
    fn memory(&self, args: &str) {
        let enabled = crate::profiles::read_config(&self.root)
            .ok()
            .and_then(|source| hermes_config::memory::MemoryConfig::parse(&source).ok())
            .is_some_and(|config| config.write_approval);
        let words: Vec<&str> = args.split_whitespace().collect();
        let save = |on: bool| {
            crate::profiles::set_config_value(
                &self.root,
                "memory",
                "write_approval",
                if on { "true" } else { "false" },
            )
            .map_err(|error| format!("{error:#}"))
        };
        say(
            self.json,
            &hermes_tools::memory_review::handle(&self.root, enabled, &words, &save),
        );
    }

    /// `/approvals [mode]`: show or persist `approvals.mode` (`run_approval_mode_command`).
    fn approvals(&self, args: &str) -> Result<()> {
        use hermes_config::approval::ApprovalPolicy;
        let requested = args.trim().to_lowercase();
        if !requested.is_empty() {
            if !matches!(requested.as_str(), "manual" | "smart" | "off") {
                say(self.json, "  Usage: /approvals [manual|smart|off]");
                return Ok(());
            }
            if let Err(error) = crate::profiles::set_approval_mode(&self.root, &requested) {
                say(
                    self.json,
                    &format!("  Failed to save approval mode: {error:#}"),
                );
                return Ok(());
            }
            let policy = ApprovalPolicy::parse(&crate::profiles::read_config(&self.root)?)?;
            let effective = approval_mode_name(policy.mode);
            if effective != requested {
                say(
                    self.json,
                    &format!(
                        "  Approval mode remains {effective}; the requested value did not become effective."
                    ),
                );
                return Ok(());
            }
            say(
                self.json,
                &format!("  Approval mode: {effective} (persistent profile setting)."),
            );
            return Ok(());
        }
        let policy = ApprovalPolicy::parse(&crate::profiles::read_config(&self.root)?)?;
        let mode = approval_mode_name(policy.mode);
        say(
            self.json,
            &format!("  Approval mode: {mode} (persistent profile setting)."),
        );
        Ok(())
    }
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

fn set_nested_config(root: &std::path::Path, key: &str, value: &serde_json::Value) -> Result<()> {
    let text = crate::profiles::read_config(root)?;
    let updated = doc::set_text(&text, key, value, false)?;
    crate::config_cmd::write_config(root, &updated)
}

fn clear_goal_wait(state: &mut serde_json::Value) {
    state["waiting_on_pid"] = serde_json::Value::Null;
    state["waiting_on_session"] = serde_json::Value::Null;
    state["waiting_until"] = serde_json::json!(0.0);
    state["waiting_on_delegations"] = serde_json::json!(0);
    state["waiting_reason"] = serde_json::Value::Null;
    state["waiting_since"] = serde_json::json!(0.0);
}

fn goal_has_wait(state: &serde_json::Value) -> bool {
    state
        .get("waiting_on_pid")
        .is_some_and(|value| !value.is_null())
        || state
            .get("waiting_on_session")
            .is_some_and(|value| !value.is_null())
        || state
            .get("waiting_until")
            .and_then(serde_json::Value::as_f64)
            .is_some_and(|until| until > 0.0)
}

fn goal_gates_text(state: &serde_json::Value) -> String {
    if state.get("status").and_then(serde_json::Value::as_str) == Some("cleared") {
        return "(no active goal)".to_owned();
    }
    let Some(gates) = state.get("gates").and_then(serde_json::Value::as_array) else {
        return "(no active goal)".to_owned();
    };
    if gates.is_empty() {
        return "(no quality gates \u{2014} use /goal gate add <command> to require one)"
            .to_owned();
    }
    gates
        .iter()
        .enumerate()
        .map(|(index, gate)| {
            let command = gate
                .get("command")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let status = match gate
                .get("last_exit_code")
                .and_then(serde_json::Value::as_i64)
            {
                Some(0) => " \u{2713} passing".to_owned(),
                Some(code) => format!(
                    " \u{2717} failing (exit {code}, attempt {}/{})",
                    gate.get("attempts")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0),
                    gate.get("max_retries")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(3),
                ),
                None => String::new(),
            };
            format!("- {}. $ {command}{status}", index + 1)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn goal_status_line(state: &serde_json::Value) -> String {
    let goal = state
        .get("goal")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let status = state
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("active");
    let turns_used = state
        .get("turns_used")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let max_turns = state
        .get("max_turns")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(20);
    let subgoals = state
        .get("subgoals")
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len);
    let sub = if subgoals > 0 {
        format!(
            ", {subgoals} subgoal{}",
            if subgoals == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    let gates = state
        .get("gates")
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len);
    let gat = if gates > 0 {
        format!(", {gates} gate{}", if gates == 1 { "" } else { "s" })
    } else {
        String::new()
    };
    let meta = format!("{turns_used}/{max_turns} turns{sub}{gat}");
    if status == "active" && goal_has_wait(state) {
        let target = if let Some(pid) = state
            .get("waiting_on_pid")
            .and_then(serde_json::Value::as_u64)
        {
            format!("pid {pid}")
        } else if let Some(session) = state
            .get("waiting_on_session")
            .and_then(serde_json::Value::as_str)
        {
            format!("session {session}")
        } else {
            let until = state
                .get("waiting_until")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            format!("{}s remaining", (until - now_epoch()).max(0.0) as i64)
        };
        let reason = state
            .get("waiting_reason")
            .and_then(serde_json::Value::as_str)
            .filter(|reason| !reason.trim().is_empty())
            .map(|reason| format!(" \u{2014} {reason}"))
            .unwrap_or_default();
        return format!("\u{23f3} Goal (parked on {target}{reason}, {meta}): {goal}");
    }
    match status {
        "cleared" => "No active goal. Set one with /goal <text>.".to_owned(),
        "active" => format!("\u{2299} Goal (active, {meta}): {goal}"),
        "paused" => {
            let extra = state
                .get("paused_reason")
                .and_then(serde_json::Value::as_str)
                .map(|reason| format!(" \u{2014} {reason}"))
                .unwrap_or_default();
            format!("\u{23f8} Goal (paused, {meta}{extra}): {goal}")
        }
        "done" => format!("\u{2713} Goal done ({meta}): {goal}"),
        other => format!("Goal ({other}, {meta}): {goal}"),
    }
}

fn goal_subgoals_text(state: &serde_json::Value) -> String {
    state
        .get("subgoals")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            if items.is_empty() {
                "(no subgoals \u{2014} use /goal add <criterion> to add criteria)".to_owned()
            } else {
                items
                    .iter()
                    .enumerate()
                    .filter_map(|(index, item)| {
                        item.as_str().map(|text| format!("- {}. {text}", index + 1))
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        })
        .unwrap_or_else(|| "(no subgoals)".to_owned())
}

fn split_shell_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in text.chars() {
        match quote {
            Some(active) if ch == active => quote = None,
            Some(_) => current.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

#[derive(Default)]
struct CronFlags {
    schedule: Option<String>,
    prompt: Option<String>,
    name: Option<String>,
    deliver: Option<String>,
    repeat: Option<i64>,
    skills: Vec<String>,
    clear_skills: bool,
    positionals: Vec<String>,
}

fn parse_cron_flags(tokens: &[String]) -> Option<CronFlags> {
    let mut flags = CronFlags::default();
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index].as_str();
        let value = tokens.get(index + 1).cloned();
        match token {
            "--clear-skills" => {
                flags.clear_skills = true;
                index += 1;
            }
            "--name" | "--deliver" | "--prompt" | "--schedule" | "--skill" | "--add-skill"
            | "--remove-skill"
                if value.is_some() =>
            {
                let value = value.expect("checked");
                match token {
                    "--name" => flags.name = Some(value),
                    "--deliver" => flags.deliver = Some(value),
                    "--prompt" => flags.prompt = Some(value),
                    "--schedule" => flags.schedule = Some(value),
                    "--skill" | "--add-skill" => flags.skills.push(value),
                    "--remove-skill" => {}
                    _ => {}
                }
                index += 2;
            }
            "--repeat" => {
                let value = value?;
                flags.repeat = Some(value.parse::<i64>().ok()?);
                index += 2;
            }
            other => {
                flags.positionals.push(other.to_owned());
                index += 1;
            }
        }
    }
    Some(flags)
}

fn is_reset_token(target: &str) -> bool {
    target.trim().eq_ignore_ascii_case("reset")
}

const SWITCH_USAGE: &str = "Usage: /model <name> [--provider <slug>] [--global | --session | --once] [--reasoning <level>] [--refresh]  |  /model reset  |  /model --runtime [auto|codex_app_server]";

/// `normalize_model_args`: Telegram/iOS auto-convert `--` to a Unicode dash before a flag.
fn normalize_dash_flags(args: &str) -> String {
    args.split_whitespace()
        .map(|token| {
            for dash in ['\u{2012}', '\u{2013}', '\u{2014}', '\u{2015}'] {
                if let Some(rest) = token.strip_prefix(dash)
                    && matches!(
                        rest,
                        "provider"
                            | "reasoning"
                            | "global"
                            | "session"
                            | "refresh"
                            | "once"
                            | "runtime"
                    )
                {
                    return format!("--{rest}");
                }
            }
            token.to_owned()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn runtime_flag_args(args: &str) -> Option<String> {
    let trimmed = args.trim();
    let mut split = trimmed.splitn(2, char::is_whitespace);
    let first = split.next()?;
    if !first.eq_ignore_ascii_case("--runtime") {
        return None;
    }
    Some(split.next().unwrap_or("").trim().to_owned())
}

fn parse_reasoning_level(value: &str) -> Option<hermes_config::model::ReasoningConfig> {
    let level = value.trim().to_ascii_lowercase();
    if matches!(level.as_str(), "none" | "false" | "disabled") {
        return Some(hermes_config::model::ReasoningConfig::Disabled);
    }
    matches!(
        level.as_str(),
        "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
    )
    .then_some(hermes_config::model::ReasoningConfig::Effort(level))
}

fn model_usage_lines() -> Vec<String> {
    const ROWS: [(&str, &str); 8] = [
        ("/model <name>", "switch model (this session)"),
        (
            "/model <name> --global",
            "switch model and persist as default",
        ),
        ("/model <name> --once", "switch for the next turn only"),
        ("/model <name> --session", "switch for this session only"),
        ("/model <name> --provider <slug>", "switch provider + model"),
        (
            "/model <name> --reasoning <level>",
            "switch and set reasoning effort",
        ),
        ("/model --provider <slug>", "switch provider"),
        ("/model --refresh", "re-fetch live model lists"),
    ];
    ROWS.iter()
        .map(|(form, description)| format!("  {form:<36} {description}"))
        .collect()
}

/// `_auto_detect_local_model`: query a provider's `/models` endpoint; a single model is adopted.
async fn detect_models(base_url: &str, key: &str) -> Vec<String> {
    let base = base_url.trim().trim_end_matches('/');
    let url = if base.ends_with("/v1") {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    };
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
    {
        Ok(client) => client,
        Err(_) => return Vec::new(),
    };
    let mut request = client.get(url);
    if !key.trim().is_empty() && key != "no-key-required" {
        request = request.bearer_auth(key);
    }
    let Ok(response) = request.send().await else {
        return Vec::new();
    };
    if !response.status().is_success() {
        return Vec::new();
    }
    let Ok(value) = response.json::<serde_json::Value>().await else {
        return Vec::new();
    };
    value
        .get("data")
        .and_then(serde_json::Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("id").and_then(serde_json::Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `check_codex_binary`: probe the configured codex CLI for its version.
fn codex_binary(binary: &str) -> (bool, Option<String>) {
    match Command::new(binary).arg("--version").output() {
        Ok(output) if output.status.success() => {
            let text = if !output.stdout.is_empty() {
                String::from_utf8_lossy(&output.stdout).into_owned()
            } else {
                String::from_utf8_lossy(&output.stderr).into_owned()
            };
            (true, Some(text.trim().to_owned()))
        }
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            (false, (!text.is_empty()).then_some(text))
        }
        Err(_) => (false, None),
    }
}

/// Declared model IDs from a custom provider's `models` config (`_declared_model_ids`).
fn declared_models(raw: &str, entry: &hermes_config::providers::CustomProvider) -> Vec<String> {
    let Ok(document) = hermes_config::document::parse_document(raw) else {
        return Vec::new();
    };
    let Some(providers) = document
        .get("providers")
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (key, value) in providers {
        let name = value
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(key);
        let matches = entry
            .provider_key
            .as_deref()
            .is_some_and(|wanted| key.eq_ignore_ascii_case(wanted))
            || name.eq_ignore_ascii_case(&entry.name);
        if !matches {
            continue;
        }
        let candidates: Vec<serde_json::Value> = match value.get("models") {
            Some(serde_json::Value::String(text)) => vec![serde_json::Value::String(text.clone())],
            Some(serde_json::Value::Array(items)) => items.clone(),
            Some(serde_json::Value::Object(map)) => map
                .keys()
                .filter(|key| {
                    !matches!(
                        key.as_str(),
                        "__explicit_model_allowlist__" | "__discovered_model_catalog__"
                    )
                })
                .map(|key| serde_json::Value::String(key.clone()))
                .collect(),
            _ => Vec::new(),
        };
        for candidate in candidates {
            let text = candidate.as_str().map(str::to_owned).or_else(|| {
                candidate
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| candidate.get("name").and_then(serde_json::Value::as_str))
                    .map(str::to_owned)
            });
            if let Some(text) = text.map(|text| text.trim().to_owned())
                && !text.is_empty()
                && seen.insert(text.to_ascii_lowercase())
            {
                ids.push(text);
            }
        }
    }
    // Legacy `custom_providers` list entries can also declare `models`.
    if let Some(entries) = document
        .get("custom_providers")
        .and_then(serde_json::Value::as_array)
    {
        for value in entries {
            let name = value
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if entry.provider_key.is_some() || !name.eq_ignore_ascii_case(&entry.name) {
                continue;
            }
            let candidates: Vec<serde_json::Value> = match value.get("models") {
                Some(serde_json::Value::String(text)) => {
                    vec![serde_json::Value::String(text.clone())]
                }
                Some(serde_json::Value::Array(items)) => items.clone(),
                Some(serde_json::Value::Object(map)) => map
                    .keys()
                    .filter(|key| {
                        !matches!(
                            key.as_str(),
                            "__explicit_model_allowlist__" | "__discovered_model_catalog__"
                        )
                    })
                    .map(|key| serde_json::Value::String(key.clone()))
                    .collect(),
                _ => Vec::new(),
            };
            for candidate in candidates {
                let text = candidate.as_str().map(str::to_owned).or_else(|| {
                    candidate
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| candidate.get("name").and_then(serde_json::Value::as_str))
                        .map(str::to_owned)
                });
                if let Some(text) = text.map(|text| text.trim().to_owned())
                    && !text.is_empty()
                    && seen.insert(text.to_ascii_lowercase())
                {
                    ids.push(text);
                }
            }
        }
    }
    ids
}

/// `parse_model_switch_args`: the `/model` flags this port handles.
#[derive(Default)]
struct SwitchRequest {
    target: Option<String>,
    provider: Option<String>,
    reasoning_effort: Option<String>,
    global: bool,
    session: bool,
    once: bool,
    refresh: bool,
}

impl SwitchRequest {
    fn parse(args: &str) -> Result<Self, String> {
        let mut request = Self::default();
        let mut tokens = args.split_whitespace();
        while let Some(token) = tokens.next() {
            match token {
                "--global" => request.global = true,
                "--session" => request.session = true,
                "--once" => request.once = true,
                "--refresh" => request.refresh = true,
                "--provider" => match tokens.next() {
                    Some(name) => request.provider = Some(name.to_owned()),
                    None => return Err(SWITCH_USAGE.to_owned()),
                },
                "--reasoning" => match tokens.next() {
                    Some(level) => request.reasoning_effort = Some(level.to_owned()),
                    None => return Err(SWITCH_USAGE.to_owned()),
                },
                flag if flag.starts_with("--") => {
                    return Err(format!("/model {flag} is not supported by this port yet."));
                }
                name if request.target.is_none() => request.target = Some(name.to_owned()),
                _ => return Err(SWITCH_USAGE.to_owned()),
            }
        }
        if let Some(level) = &request.reasoning_effort
            && parse_reasoning_level(level).is_none()
        {
            return Err(
                "/model --reasoning takes none, minimal, low, medium, high, xhigh, max or ultra."
                    .to_owned(),
            );
        }
        let reset_flags = request.global
            || request.session
            || request.once
            || request.provider.is_some()
            || request.reasoning_effort.is_some();
        if request.target.as_deref().is_some_and(is_reset_token) && reset_flags {
            return Err("/model reset takes no flags \u{2014} it clears this session's model override so the configured default applies again.".to_owned());
        }
        if request.once && request.global {
            return Err("/model --once cannot be combined with --global".to_owned());
        }
        if request.once && request.target.is_none() && request.provider.is_none() {
            return Err("/model --once requires a model or provider.".to_owned());
        }
        if request.target.is_none()
            && request.provider.is_none()
            && !request.refresh
            && request.reasoning_effort.is_none()
        {
            return Err(SWITCH_USAGE.to_owned());
        }
        Ok(request)
    }
}

fn approval_mode_name(mode: hermes_config::approval::ApprovalMode) -> &'static str {
    use hermes_config::approval::ApprovalMode;
    match mode {
        ApprovalMode::Manual => "manual",
        ApprovalMode::Smart => "smart",
        ApprovalMode::Off => "off",
    }
}

pub async fn run(setup: Setup) -> Result<()> {
    let Setup {
        root,
        session,
        model,
        tools,
        max_model_calls,
        compaction,
        json,
        provider,
        stream,
        reviewer,
        plugin_host,
        prompt_cache,
        memory_manager,
        subagents,
        mcp_context,
        mcp_selection,
    } = setup;
    let timeout = hermes_tools::write_file::prompt_timeout(root.clone()).await;
    let grants = Arc::new(
        SqliteApprovalGrants::open(root.clone())
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("open profile approval store")?,
    );
    let lines = spawn_reader();
    let aux_hooks = tools.turn_hook_handle();
    let session_key = session.id().as_str().to_owned();
    let clarify_prompt = hermes_tools::prompt_hooks::with_human_input_clarify_hooks(
        Arc::new(StdinClarifyPrompt {
            lines: Arc::clone(&lines),
        }),
        aux_hooks.clone(),
        "cli",
        &session_key,
    );
    let approval_prompt = hermes_tools::prompt_hooks::with_human_input_approval_hooks(
        Arc::new(StdinPrompt {
            lines: Arc::clone(&lines),
        }),
        aux_hooks.clone(),
        "cli",
        &session_key,
    );
    if let Some(context) = &mcp_context {
        context.set_session_id(session.id().as_str());
        context.set_clarify(Arc::clone(&clarify_prompt));
        context.set_approval(Arc::clone(&approval_prompt));
        context.set_progress(Arc::new(StdinProgress));
    }
    let mut tools = tools.with_clarify_prompt(Arc::clone(&clarify_prompt));
    let session_yolo = Arc::new(AtomicBool::new(false));
    tools.use_session_yolo(Arc::clone(&session_yolo));
    tools.scope_process_registry(session.id());
    let checkpoints = tools.checkpoint_manager();
    if let Some(manager) = &checkpoints {
        manager.set_session_id(session.id().as_str());
    }
    tools.enable_process_notifications();
    let tools = InteractiveTools {
        inner: tools,
        session_yolo,
        approvals: SessionApprovals::with_shared_grants(
            session.id().clone(),
            timeout,
            Arc::clone(&grants) as _,
        ),
        prompt: approval_prompt,
        timeout,
    };
    let plugin_tasks = match &plugin_host {
        Some(host) => host.auxiliary_task_registrations().await,
        None => Vec::new(),
    };
    let mut repl = Repl {
        root,
        session,
        model,
        tools,
        grants,
        timeout,
        max_model_calls,
        compaction,
        json,
        started: Instant::now(),
        pending_title: None,
        agent_started: false,
        provider,
        stream,
        restore: None,
        reasoning_restore: None,
        reasoning_override: None,
        pending_note: None,
        reviewer,
        prompt_cache,
        review_restore: None,
        mcp_context,
        mcp_selection,
        pending_resume: None,
        pending_picker: None,
        last_reply_at: None,
        plugin_host,
        plugin_tasks,
        aux_hooks,
        memory_manager,
        subagents,
        pending_subagent_notices: VecDeque::new(),
        checkpoints,
    };
    let tty = io::stdin().is_terminal();
    let mut delete = false;
    enum NextInput {
        Line(String),
        Notice(String),
        Wake(IdleWake),
        Eof,
    }
    loop {
        if let Some(registry) = &repl.subagents {
            registry.sweep_stalled();
            registry.auto_resume_tick();
        }
        repl.drain_subagent_notices();
        repl.tools.inner.tick_process_background();
        if let Some(notice) = repl.take_subagent_notice_turn() {
            if let Err(error) = repl.execute_turn(&notice).await {
                eprintln!("Error: {error:#}");
            }
            continue;
        }
        if let Some(notice) = repl.take_process_turn_notice() {
            if let Err(error) = repl.execute_turn(&notice).await {
                eprintln!("Error: {error:#}");
            }
            continue;
        }
        if tty {
            eprint!("> ");
            let _ = io::stderr().flush();
        }
        let next = loop {
            repl.drain_subagent_notices();
            if let Some(notice) = repl.take_subagent_notice_turn() {
                break NextInput::Notice(notice);
            }
            if let Some(notice) = repl.take_process_turn_notice() {
                break NextInput::Notice(notice);
            }
            let mut eof = false;
            let pending = {
                let mut receiver = lines.lock().await;
                match receiver.try_recv() {
                    Ok(line) => Some(line),
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        eof = true;
                        None
                    }
                    Err(mpsc::error::TryRecvError::Empty) => None,
                }
            };
            if let Some(line) = pending {
                break NextInput::Line(line);
            }
            if let Some(wake) = repl.next_idle_wakeup() {
                break NextInput::Wake(wake);
            }
            if eof {
                break NextInput::Eof;
            }
            tokio::select! {
                line = async { lines.lock().await.recv().await } => match line {
                    Some(line) => break NextInput::Line(line),
                    None => break NextInput::Eof,
                },
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    repl.tools.inner.tick_process_background();
                }
            }
        };
        let line = match next {
            NextInput::Eof => break,
            NextInput::Notice(notice) => {
                if let Err(error) = repl.execute_turn(&notice).await {
                    eprintln!("Error: {error:#}");
                }
                continue;
            }
            NextInput::Wake(wake) => {
                if let Err(error) = repl.handle_idle_wake(wake).await {
                    eprintln!("Error: {error:#}");
                }
                continue;
            }
            NextInput::Line(line) => line,
        };
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let bare_number = text.chars().all(|ch| ch.is_ascii_digit());
        if repl.pending_resume.is_some() {
            if bare_number {
                if let Err(error) = repl.consume_pending_resume(text).await {
                    eprintln!("Error: {error:#}");
                }
                continue;
            }
            repl.pending_resume = None;
        }
        if repl.pending_picker.is_some() {
            if bare_number {
                repl.consume_picker_selection(text).await;
                continue;
            }
            repl.pending_picker = None;
        }
        let mut resend: Option<String> = None;
        // A path such as `/tmp/x` is a message, not a command.
        let is_command = text.starts_with('/')
            && text
                .split_whitespace()
                .next()
                .is_some_and(|word| word.len() > 1 && !word[1..].contains('/'));
        if is_command {
            let typed = text
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_start_matches('/')
                .to_lowercase();
            if crate::slash::resolve(&typed).is_none()
                && let Some(host) = &repl.plugin_host
            {
                let plugin_command = host
                    .command_registrations()
                    .await
                    .into_iter()
                    .find(|command| command.name == typed.replace(' ', "-"));
                if let Some(command) = plugin_command {
                    let raw_args = text
                        .split_once(char::is_whitespace)
                        .map(|(_, rest)| rest.trim())
                        .unwrap_or("");
                    match host.execute_command(&command.name, raw_args).await {
                        Ok(Some(output)) => say(repl.json, &output),
                        Ok(None) => {}
                        Err(error) => {
                            say(repl.json, &format!("Plugin command failed: {error}"));
                        }
                    }
                    continue;
                }
            }
            let (def, line) = match crate::slash::route(text) {
                crate::slash::Resolution::Run(def, line) => (def, line),
                crate::slash::Resolution::Notice(notice) => {
                    for line in notice {
                        say(repl.json, &line);
                    }
                    continue;
                }
            };
            if !crate::slash::is_ported(def) {
                let word = line.split_whitespace().next().unwrap_or("");
                eprintln!("{} is not supported by this port yet.", word.escape_debug());
                continue;
            }
            match repl.dispatch(def, &line).await {
                Ok(Flow::Continue) => {}
                Ok(Flow::Send(message)) => resend = Some(message),
                Ok(Flow::Exit { delete: remove }) => {
                    delete = remove;
                    break;
                }
                Err(error) => eprintln!("Error: {error:#}"),
            }
            if resend.is_none() {
                continue;
            }
        }
        let text = resend.as_deref().unwrap_or(text).to_owned();
        if let Err(error) = repl.execute_turn(&text).await {
            eprintln!("Error: {error:#}");
        }
    }
    if let Some(reviewer) = repl.reviewer.as_mut() {
        reviewer.finish().await;
    }
    if let Some(manager) = &repl.memory_manager {
        if let Ok(messages) = repl.session.load().await {
            let rows: Vec<serde_json::Value> = messages
                .iter()
                .filter_map(|message| serde_json::to_value(message).ok())
                .collect();
            hermes_tools::memory_provider::with_manager(manager, |manager| {
                manager.on_session_end(&rows);
            });
        }
        hermes_tools::memory_provider::with_manager(manager, |manager| {
            manager.shutdown_all();
        });
    }
    if delete {
        repl.session
            .delete()
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("delete session")?;
    }
    Ok(())
}
