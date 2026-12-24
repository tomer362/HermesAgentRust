//! Pure application state machine for the Ratatui client.
//!
//! `App` owns the transcript, streaming turn state, session picker, prompt
//! overlays, multi-line composer, slash palette and reconnect budget. All
//! side effects are returned as [`Effect`] values so the terminal runtime and
//! CI tests can execute them against real loopback RPC servers or scripted
//! fakes without touching a TTY.

use std::collections::{BTreeMap, VecDeque};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use hermes_rpc::RpcError;
use serde_json::{Map, Value, json};

use crate::protocol::{
    ApprovalPrompt, ClarifyPrompt, ClarifyQuestion, EventsSinceResult, GatewayEvent, SessionInfo,
    SessionRow, ToolStatus, ToolTrace, UsageSummary, ValuePrompt, compact_args, parse_event_params,
    parse_events_since, parse_open_requests, parse_server_request, parse_session_create_result,
    parse_session_list, parse_session_snapshot, truncate_chars,
};
use crate::theme::{Theme, ThemeName};

pub const RECOVERY_LIMIT: usize = 3;
pub const RECOVERY_WINDOW_MS: u64 = 60_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashCommandDef {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub args_hint: &'static str,
    pub description: &'static str,
}

pub const SLASH_COMMANDS: &[SlashCommandDef] = &[
    SlashCommandDef {
        name: "help",
        aliases: &[],
        args_hint: "",
        description: "list local commands and keys",
    },
    SlashCommandDef {
        name: "new",
        aliases: &["clear", "reset"],
        args_hint: "[title]",
        description: "start a new session",
    },
    SlashCommandDef {
        name: "resume",
        aliases: &["sessions"],
        args_hint: "[id|prefix]",
        description: "pick or resume a stored session",
    },
    SlashCommandDef {
        name: "status",
        aliases: &[],
        args_hint: "",
        description: "show gateway session status",
    },
    SlashCommandDef {
        name: "stop",
        aliases: &["interrupt"],
        args_hint: "",
        description: "interrupt the running turn",
    },
    SlashCommandDef {
        name: "usage",
        aliases: &[],
        args_hint: "",
        description: "show session token usage",
    },
    SlashCommandDef {
        name: "history",
        aliases: &[],
        args_hint: "",
        description: "show conversation history",
    },
    SlashCommandDef {
        name: "title",
        aliases: &[],
        args_hint: "[name]",
        description: "read or set the session title",
    },
    SlashCommandDef {
        name: "undo",
        aliases: &[],
        args_hint: "[N]",
        description: "back up user turns for editing",
    },
    SlashCommandDef {
        name: "rewind",
        aliases: &[],
        args_hint: "[N | fork N]",
        description: "rewind to an earlier prompt or fork from there",
    },
    SlashCommandDef {
        name: "branch",
        aliases: &["fork"],
        args_hint: "[--here] [name]",
        description: "branch the current session into a new copy",
    },
    SlashCommandDef {
        name: "compress",
        aliases: &["compact"],
        args_hint: "[here [N] | focus topic | --preview|--dry-run]",
        description: "compress conversation context",
    },
    SlashCommandDef {
        name: "model",
        aliases: &[],
        args_hint: "[model] [--provider name]",
        description: "switch the session model",
    },
    SlashCommandDef {
        name: "reasoning",
        aliases: &[],
        args_hint: "[level]",
        description: "change reasoning effort",
    },
    SlashCommandDef {
        name: "busy",
        aliases: &[],
        args_hint: "[queue|steer|interrupt|status]",
        description: "set busy-turn input behavior",
    },
    SlashCommandDef {
        name: "approvals",
        aliases: &[],
        args_hint: "[manual|smart|off]",
        description: "show or set the persistent approval mode",
    },
    SlashCommandDef {
        name: "tools",
        aliases: &[],
        args_hint: "",
        description: "list available tools",
    },
    SlashCommandDef {
        name: "toolsets",
        aliases: &[],
        args_hint: "",
        description: "list toolsets and enabled state",
    },
    SlashCommandDef {
        name: "skills",
        aliases: &[],
        args_hint: "[pending|approve|reject|diff|approval]",
        description: "list skills or review pending skill writes",
    },
    SlashCommandDef {
        name: "memory",
        aliases: &[],
        args_hint: "[pending|approve|reject|approval]",
        description: "review pending memory writes",
    },
    SlashCommandDef {
        name: "goal",
        aliases: &[],
        args_hint: "[text|status|pause|resume|clear|add|remove|subgoals]",
        description: "manage the standing session goal",
    },
    SlashCommandDef {
        name: "cron",
        aliases: &[],
        args_hint: "[subcommand]",
        description: "list scheduled tasks",
    },
    SlashCommandDef {
        name: "config",
        aliases: &[],
        args_hint: "",
        description: "show the active configuration",
    },
    SlashCommandDef {
        name: "profile",
        aliases: &[],
        args_hint: "",
        description: "show the active profile and path",
    },
    SlashCommandDef {
        name: "queue",
        aliases: &["q"],
        args_hint: "[list|add|edit|remove|move|clear|steer] [args]",
        description: "inspect or edit queued messages",
    },
    SlashCommandDef {
        name: "steer",
        aliases: &["s"],
        args_hint: "<message>",
        description: "steer the running turn (queues when idle)",
    },
    SlashCommandDef {
        name: "models",
        aliases: &[],
        args_hint: "",
        description: "pick a session model",
    },
    SlashCommandDef {
        name: "theme",
        aliases: &[],
        args_hint: "[dark|light|auto]",
        description: "switch the client color theme",
    },
    SlashCommandDef {
        name: "copy",
        aliases: &[],
        args_hint: "[N|all]",
        description: "copy an assistant reply to the clipboard",
    },
    SlashCommandDef {
        name: "export",
        aliases: &["save"],
        args_hint: "[path]",
        description: "export the transcript as markdown",
    },
    SlashCommandDef {
        name: "quit",
        aliases: &["exit"],
        args_hint: "",
        description: "exit Hermes TUI",
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    System,
    Tool,
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptEntry {
    pub role: Role,
    pub text: String,
    pub tools: Vec<ToolTrace>,
}

impl TranscriptEntry {
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            text: text.into(),
            tools: Vec::new(),
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            role: Role::Error,
            text: text.into(),
            tools: Vec::new(),
        }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            text: text.into(),
            tools: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamingTurn {
    pub text: String,
    pub tools: Vec<ToolTrace>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum ConnectionState {
    #[default]
    Connecting,
    Connected,
    Reconnecting {
        attempt: usize,
    },
    Disconnected {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionPickerState {
    pub rows: Vec<SessionRow>,
    pub selected: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOptionRow {
    pub provider: String,
    pub provider_label: String,
    pub model: String,
    pub is_current: bool,
    pub authenticated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelPickerState {
    pub rows: Vec<ModelOptionRow>,
    pub selected: usize,
    pub current_model: String,
    pub current_provider: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelState {
    ModelPicker(ModelPickerState),
}

impl ModelPickerState {
    pub fn from_value(value: &Value) -> Self {
        let current_model = value
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let current_provider = value
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut rows = Vec::new();
        if let Some(providers) = value.get("providers").and_then(Value::as_array) {
            for provider in providers {
                let slug = provider
                    .get("slug")
                    .or_else(|| provider.get("provider"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let label = provider
                    .get("label")
                    .or_else(|| provider.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or(&slug)
                    .to_owned();
                let is_current = provider
                    .get("is_current")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let authenticated = provider
                    .get("authenticated")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let models = provider
                    .get("models")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for model in models {
                    let Some(model) = model.as_str().map(str::trim).filter(|m| !m.is_empty())
                    else {
                        continue;
                    };
                    rows.push(ModelOptionRow {
                        provider: slug.clone(),
                        provider_label: label.clone(),
                        model: model.to_owned(),
                        is_current: is_current
                            && (current_model.is_empty() || model == current_model),
                        authenticated,
                    });
                }
            }
        }
        rows.sort_by_key(|row| {
            (
                !row.is_current,
                !row.authenticated,
                row.provider_label.clone(),
                row.model.clone(),
            )
        });
        rows.truncate(200);
        let selected = rows.iter().position(|row| row.is_current).unwrap_or(0);
        Self {
            rows,
            selected,
            current_model,
            current_provider,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalUi {
    pub prompt: ApprovalPrompt,
    pub selected: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClarifyUi {
    pub prompt: ClarifyPrompt,
    pub active: usize,
    pub selected: usize,
    pub typing: bool,
    pub custom: String,
    pub picked: Vec<String>,
    pub answers: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValueUi {
    pub prompt: ValuePrompt,
    pub buffer: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Approval(ApprovalUi),
    Clarify(ClarifyUi),
    Value(ValueUi),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingPrompt {
    pub id: Value,
    pub session_id: Option<String>,
    pub kind: PromptKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalAction {
    CopyText { text: String },
    WriteFile { path: String, content: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    Request {
        tag: RequestTag,
        method: String,
        params: Value,
    },
    Respond {
        id: Value,
        result: Value,
    },
    RespondError {
        id: Value,
        code: i32,
        message: String,
    },
    Local {
        action: LocalAction,
    },
    Quit,
    Reconnect {
        delay_ms: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestTag {
    ClientCapabilities,
    CreateSession {
        title: Option<String>,
        announce: bool,
    },
    ListSessions,
    ResumeSession {
        target: String,
        recover: bool,
        announce: bool,
    },
    SessionStatus {
        session_id: String,
    },
    Interrupt {
        session_id: String,
    },
    CloseSession {
        session_id: String,
    },
    Submit {
        session_id: String,
        text: String,
    },
    SyncEvents {
        session_id: String,
        apply: bool,
    },
    SlashExec {
        session_id: String,
        command: String,
    },
    ShellExec {
        session_id: String,
        command: String,
    },
    ModelOptions,
    SetModel {
        session_id: String,
        model: String,
        provider: String,
    },
    Steer {
        session_id: String,
        text: String,
        requeue_on_reject: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryPlan {
    pub attempts: Vec<u64>,
    pub recover: bool,
    pub session_id: Option<String>,
}

/// Upstream `planGatewayRecovery`: at most three reconnect attempts inside a
/// sliding 60 second window while a session is known.
pub fn plan_gateway_recovery(
    live_sid: Option<&str>,
    recover_sid: Option<&str>,
    attempts: &[u64],
    now_ms: u64,
) -> RecoveryPlan {
    let sid = live_sid
        .filter(|sid| !sid.is_empty())
        .or_else(|| recover_sid.filter(|sid| !sid.is_empty()))
        .map(str::to_owned);
    let recent: Vec<u64> = attempts
        .iter()
        .copied()
        .filter(|timestamp| now_ms >= *timestamp && now_ms - *timestamp < RECOVERY_WINDOW_MS)
        .collect();
    let recover = sid.is_some() && recent.len() < RECOVERY_LIMIT;
    let mut next = recent;
    if recover {
        next.push(now_ms);
    }
    RecoveryPlan {
        attempts: next,
        recover,
        session_id: sid,
    }
}

pub fn reconnect_delay_ms(attempt: usize) -> u64 {
    match attempt {
        0 | 1 => 100,
        2 => 250,
        _ => 500,
    }
}

#[derive(Clone, Debug, Default)]
pub struct AppOptions {
    pub initial_session: Option<String>,
    pub initial_title: Option<String>,
    pub initial_cwd: Option<String>,
    pub auto_create: bool,
}

impl AppOptions {
    pub fn interactive() -> Self {
        Self {
            initial_session: None,
            initial_title: None,
            initial_cwd: None,
            auto_create: true,
        }
    }
}

pub struct App {
    pub connection: ConnectionState,
    pub session_id: Option<String>,
    pub session_info: SessionInfo,
    pub transcript: Vec<TranscriptEntry>,
    pub streaming: Option<StreamingTurn>,
    pub running: bool,
    pub usage: Option<UsageSummary>,
    pub input: String,
    pub cursor: usize,
    pub scroll_from_bottom: usize,
    pub notice: Option<String>,
    pub overlay: Option<SessionPickerState>,
    pub panel: Option<PanelState>,
    pub theme: Theme,
    pub prompts: Vec<PendingPrompt>,
    pub queued: VecDeque<String>,
    pub replay_epoch: Option<String>,
    pub heartbeat: bool,
    pub last_seq: u64,
    pub palette_selected: usize,
    pub recovery_attempts: Vec<u64>,
    pub recovery_target: Option<String>,
    auto_create: bool,
    initial_title: Option<String>,
    initial_cwd: Option<String>,
    pending_resume: Option<String>,
    history: Vec<String>,
    history_pos: Option<usize>,
    history_draft: String,
    connected_once: bool,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    pub fn new() -> Self {
        Self::with_options(AppOptions::interactive())
    }

    pub fn with_options(options: AppOptions) -> Self {
        Self {
            connection: ConnectionState::Connecting,
            session_id: None,
            session_info: SessionInfo::default(),
            transcript: Vec::new(),
            streaming: None,
            running: false,
            usage: None,
            input: String::new(),
            cursor: 0,
            scroll_from_bottom: 0,
            notice: None,
            overlay: None,
            panel: None,
            theme: Theme::default(),
            prompts: Vec::new(),
            queued: VecDeque::new(),
            replay_epoch: None,
            heartbeat: false,
            last_seq: 0,
            palette_selected: 0,
            recovery_attempts: Vec::new(),
            recovery_target: None,
            auto_create: options.auto_create,
            initial_title: options.initial_title,
            initial_cwd: options
                .initial_cwd
                .map(|cwd| cwd.trim().to_owned())
                .filter(|cwd| !cwd.is_empty()),
            pending_resume: options.initial_session,
            history: Vec::new(),
            history_pos: None,
            history_draft: String::new(),
            connected_once: false,
        }
    }

    pub fn session_title(&self) -> Option<&str> {
        if !self.session_info.title.trim().is_empty() {
            Some(self.session_info.title.as_str())
        } else {
            None
        }
    }

    pub fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some(text.into());
    }

    pub fn set_input(&mut self, text: impl Into<String>) {
        self.input = text.into();
        self.cursor = self.input.chars().count();
        self.palette_selected = 0;
        self.history_pos = None;
    }

    pub fn append_system(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !text.trim().is_empty() {
            self.transcript.push(TranscriptEntry::system(text));
            self.scroll_from_bottom = 0;
        }
    }

    pub fn append_error(&mut self, text: impl Into<String>) {
        self.transcript.push(TranscriptEntry::error(text));
        self.scroll_from_bottom = 0;
    }

    pub fn visible_prompt_index(&self) -> Option<usize> {
        self.prompts.iter().position(|prompt| {
            prompt.session_id.is_none()
                || self.session_id.is_none()
                || prompt.session_id == self.session_id
        })
    }

    pub fn visible_prompt(&self) -> Option<&PendingPrompt> {
        self.visible_prompt_index()
            .and_then(|idx| self.prompts.get(idx))
    }

    /// Slash palette matches for the current input when it is a single-line
    /// `/command` prefix (no whitespace yet).
    pub fn palette_matches(&self) -> Vec<&'static SlashCommandDef> {
        let trimmed = self.input.trim_start();
        if !trimmed.starts_with('/') || trimmed.contains('\n') {
            return Vec::new();
        }
        let rest = &trimmed[1..];
        if rest.chars().any(char::is_whitespace) {
            return Vec::new();
        }
        let prefix = rest.to_ascii_lowercase();
        if prefix.is_empty() {
            return SLASH_COMMANDS.iter().collect();
        }
        let mut ranked: Vec<(usize, usize, &'static SlashCommandDef)> = SLASH_COMMANDS
            .iter()
            .enumerate()
            .filter_map(|(index, command)| {
                let rank = if command.name.starts_with(&prefix) {
                    Some(0)
                } else if command
                    .aliases
                    .iter()
                    .any(|alias| alias.starts_with(&prefix))
                {
                    Some(1)
                } else if prefix.chars().count() >= 2 && command.name.contains(&prefix) {
                    Some(2)
                } else if prefix.chars().count() >= 3
                    && command.description.to_ascii_lowercase().contains(&prefix)
                {
                    Some(3)
                } else {
                    None
                };
                rank.map(|rank| (rank, index, command))
            })
            .collect();
        ranked.sort_by_key(|(rank, index, _)| (*rank, *index));
        ranked.into_iter().map(|(_, _, command)| command).collect()
    }

    pub fn palette_selected_command(&self) -> Option<&'static SlashCommandDef> {
        let matches = self.palette_matches();
        if matches.is_empty() {
            return None;
        }
        let index = self.palette_selected.min(matches.len() - 1);
        Some(matches[index])
    }

    pub fn on_connected(&mut self, _now_ms: u64) -> Vec<Effect> {
        self.connection = ConnectionState::Connected;
        self.connected_once = true;
        self.notice = None;
        let mut effects = vec![Effect::Request {
            tag: RequestTag::ClientCapabilities,
            method: "client.capabilities".to_owned(),
            params: json!({
                "server_requests": true,
                "client": {
                    "name": "hermes-tui",
                    "kind": "tui",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        }];
        if let Some(target) = self.pending_resume.take() {
            effects.push(self.resume_effect(target, false, true));
        } else if let Some(session_id) = self.session_id.clone() {
            effects.push(self.resume_effect(session_id, true, false));
        } else if self.auto_create {
            let title = self.initial_title.take();
            effects.push(Effect::Request {
                tag: RequestTag::CreateSession {
                    title: title.clone(),
                    announce: false,
                },
                method: "session.create".to_owned(),
                params: self.create_params(title.as_deref()),
            });
        }
        effects
    }

    fn create_params(&self, title: Option<&str>) -> Value {
        let mut params = Map::new();
        if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
            params.insert("title".to_owned(), json!(title));
        }
        if let Some(cwd) = self
            .initial_cwd
            .as_deref()
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
        {
            params.insert("cwd".to_owned(), json!(cwd));
        }
        Value::Object(params)
    }

    fn resume_effect(&mut self, target: String, recover: bool, announce: bool) -> Effect {
        if !recover {
            self.overlay = None;
        }
        Effect::Request {
            tag: RequestTag::ResumeSession {
                target: target.clone(),
                recover,
                announce,
            },
            method: "session.resume".to_owned(),
            params: json!({ "session_id": target }),
        }
    }

    pub fn on_connect_failed(&mut self, reason: &str, now_ms: u64) -> Vec<Effect> {
        self.schedule_recovery(reason, now_ms)
    }

    pub fn on_disconnected(&mut self, reason: &str, now_ms: u64) -> Vec<Effect> {
        if !self.prompts.is_empty() {
            self.prompts.clear();
            self.append_system("Connection lost; dismissed pending prompt(s).");
        }
        self.schedule_recovery(reason, now_ms)
    }

    pub fn on_reconnect_failed(&mut self, reason: &str, now_ms: u64) -> Vec<Effect> {
        self.schedule_recovery(reason, now_ms)
    }

    fn schedule_recovery(&mut self, reason: &str, now_ms: u64) -> Vec<Effect> {
        let plan = plan_gateway_recovery(
            self.session_id.as_deref(),
            self.recovery_target.as_deref(),
            &self.recovery_attempts,
            now_ms,
        );
        self.recovery_attempts = plan.attempts.clone();
        if plan.recover {
            let attempt = self.recovery_attempts.len();
            self.connection = ConnectionState::Reconnecting { attempt };
            self.set_notice(format!("Connection lost: {reason}; reconnecting…"));
            vec![Effect::Reconnect {
                delay_ms: reconnect_delay_ms(attempt),
            }]
        } else {
            self.connection = ConnectionState::Disconnected {
                reason: reason.to_owned(),
            };
            self.finalize_lost_turn(reason);
            self.set_notice(format!(
                "Connection lost: {reason} (recovery budget exhausted)"
            ));
            Vec::new()
        }
    }

    fn finalize_lost_turn(&mut self, reason: &str) {
        self.running = false;
        if let Some(streaming) = self.streaming.take()
            && (!streaming.text.is_empty() || !streaming.tools.is_empty())
        {
            self.transcript.push(TranscriptEntry {
                role: Role::Assistant,
                text: streaming.text,
                tools: streaming.tools,
            });
        }
        self.append_error(format!(
            "Connection lost before the turn completed: {reason}"
        ));
    }

    pub fn on_protocol_error(&mut self, message: &str) -> Vec<Effect> {
        self.set_notice(format!("protocol error: {message}"));
        self.append_system(format!("gateway protocol error: {message}"));
        Vec::new()
    }

    pub fn on_event_params(&mut self, params: &Value) -> Vec<Effect> {
        let Some(event) = parse_event_params(params) else {
            return self.on_protocol_error("event frame missing type");
        };
        self.apply_event(event)
    }

    fn apply_event(&mut self, event: GatewayEvent) -> Vec<Effect> {
        if let GatewayEvent::Ready {
            replay_epoch,
            heartbeat,
            ..
        } = &event
        {
            if let Some(epoch) = replay_epoch {
                self.replay_epoch = Some(epoch.clone());
            }
            self.heartbeat = *heartbeat;
            return Vec::new();
        }
        if let GatewayEvent::RequestCancel {
            id, method, reason, ..
        } = event
        {
            let before = self.prompts.len();
            self.prompts.retain(|prompt| prompt.id != id);
            if self.prompts.len() != before {
                self.set_notice(format!("Prompt cancelled: {} ({})", method, reason));
                self.append_system(format!("Prompt cancelled: {method} ({reason})"));
            }
            return Vec::new();
        }
        if let Some(session_id) = event.session_id() {
            let Some(current) = self.session_id.as_deref() else {
                return Vec::new();
            };
            if current != session_id {
                return Vec::new();
            }
            if let Some(seq) = event.seq() {
                if seq <= self.last_seq {
                    return Vec::new();
                }
                self.last_seq = seq;
            }
        }
        match event {
            GatewayEvent::Ready { .. } => Vec::new(),
            GatewayEvent::MessageStart { .. } => {
                self.running = true;
                if self.streaming.is_none() {
                    self.streaming = Some(StreamingTurn::default());
                }
                self.scroll_from_bottom = 0;
                Vec::new()
            }
            GatewayEvent::MessageDelta { text, .. } => {
                self.running = true;
                let streaming = self.streaming.get_or_insert_with(StreamingTurn::default);
                streaming.text.push_str(&text);
                self.scroll_from_bottom = 0;
                Vec::new()
            }
            GatewayEvent::ToolStart { tool_id, name, .. } => {
                self.running = true;
                let streaming = self.streaming.get_or_insert_with(StreamingTurn::default);
                if let Some(tool) = streaming
                    .tools
                    .iter_mut()
                    .find(|tool| tool.tool_id == tool_id)
                {
                    tool.name = name;
                    tool.status = ToolStatus::Running;
                } else {
                    streaming.tools.push(ToolTrace {
                        tool_id,
                        name,
                        status: ToolStatus::Running,
                        detail: None,
                    });
                }
                self.scroll_from_bottom = 0;
                Vec::new()
            }
            GatewayEvent::ToolComplete {
                tool_id,
                name,
                result_summary,
                blocked,
                ..
            } => {
                let streaming = self.streaming.get_or_insert_with(StreamingTurn::default);
                let status = if blocked {
                    ToolStatus::Blocked
                } else {
                    ToolStatus::Complete
                };
                if let Some(tool) = streaming
                    .tools
                    .iter_mut()
                    .find(|tool| tool.tool_id == tool_id)
                {
                    if !name.is_empty() {
                        tool.name = name;
                    }
                    tool.status = status;
                    tool.detail = result_summary;
                } else {
                    streaming.tools.push(ToolTrace {
                        tool_id,
                        name,
                        status,
                        detail: result_summary,
                    });
                }
                Vec::new()
            }
            GatewayEvent::MessageComplete {
                text,
                usage,
                status,
                error,
                recoverable,
                response_previewed,
                ..
            } => self.complete_turn(text, usage, &status, error, recoverable, response_previewed),
            GatewayEvent::RequestCancel { .. } => Vec::new(),
            GatewayEvent::SessionInfo { info, .. } => {
                self.merge_session_info(info);
                Vec::new()
            }
            GatewayEvent::Unknown { .. } => Vec::new(),
        }
    }

    fn merge_session_info(&mut self, info: SessionInfo) {
        if !info.model.is_empty() {
            self.session_info.model = info.model;
        }
        if !info.provider.is_empty() {
            self.session_info.provider = info.provider;
        }
        if !info.cwd.is_empty() {
            self.session_info.cwd = info.cwd;
        }
        if !info.title.is_empty() {
            self.session_info.title = info.title;
        }
        if !info.version.is_empty() {
            self.session_info.version = info.version;
        }
    }

    fn complete_turn(
        &mut self,
        payload_text: String,
        usage: Option<UsageSummary>,
        status: &str,
        error: Option<String>,
        recoverable: bool,
        _response_previewed: bool,
    ) -> Vec<Effect> {
        self.running = false;
        let streaming = self.streaming.take().unwrap_or_default();
        let final_text = if payload_text.trim().is_empty() {
            streaming.text
        } else {
            payload_text
        };
        let tools = streaming.tools;
        if let Some(usage) = usage {
            self.usage = Some(usage);
        }
        match status {
            "complete" => {
                if !final_text.trim().is_empty() || !tools.is_empty() {
                    self.transcript.push(TranscriptEntry {
                        role: Role::Assistant,
                        text: final_text,
                        tools,
                    });
                }
            }
            "interrupted" => {
                if !final_text.trim().is_empty() || !tools.is_empty() {
                    self.transcript.push(TranscriptEntry {
                        role: Role::Assistant,
                        text: final_text,
                        tools,
                    });
                }
                self.append_system("Turn interrupted.");
            }
            other => {
                if !final_text.trim().is_empty() || !tools.is_empty() {
                    self.transcript.push(TranscriptEntry {
                        role: Role::Assistant,
                        text: final_text,
                        tools,
                    });
                }
                let detail = error.unwrap_or_else(|| format!("turn ended with status {other}"));
                let suffix = if recoverable { " (recoverable)" } else { "" };
                self.append_error(format!("Turn failed: {detail}{suffix}"));
            }
        }
        self.scroll_from_bottom = 0;
        self.notice = None;
        let mut effects = Vec::new();
        if let Some(next) = self.queued.pop_front() {
            self.set_notice(format!(
                "Sending queued message ({} left)",
                self.queued.len()
            ));
            effects.extend(self.submit_prompt(next));
        }
        effects
    }

    pub fn on_server_request(&mut self, id: Value, method: &str, params: &Value) -> Vec<Effect> {
        if self.prompts.iter().any(|prompt| prompt.id == id) {
            return Vec::new();
        }
        match parse_server_request(id.clone(), method, params) {
            crate::protocol::ServerRequest::Unsupported { id, method } => {
                self.set_notice(format!("Declined unsupported server request: {method}"));
                vec![Effect::RespondError {
                    id,
                    code: -32601,
                    message: hermes_rpc::unknown_method_message(&method),
                }]
            }
            crate::protocol::ServerRequest::Clarify(prompt) if prompt.questions.is_empty() => {
                vec![Effect::Respond {
                    id: prompt.request_id,
                    result: json!({}),
                }]
            }
            crate::protocol::ServerRequest::Approval(prompt) => {
                let session_id = prompt.session_id.clone();
                self.set_notice("Approval needed");
                self.prompts.push(PendingPrompt {
                    id,
                    session_id,
                    kind: PromptKind::Approval(ApprovalUi {
                        prompt,
                        selected: 0,
                    }),
                });
                Vec::new()
            }
            crate::protocol::ServerRequest::Clarify(prompt) => {
                let session_id = prompt.session_id.clone();
                self.set_notice("Waiting for input");
                self.prompts.push(PendingPrompt {
                    id,
                    session_id,
                    kind: PromptKind::Clarify(ClarifyUi::new(prompt)),
                });
                Vec::new()
            }
            crate::protocol::ServerRequest::Value(prompt) => {
                let session_id = prompt.session_id.clone();
                self.set_notice(format!("Input requested: {}", prompt.label));
                self.prompts.push(PendingPrompt {
                    id,
                    session_id,
                    kind: PromptKind::Value(ValueUi {
                        prompt,
                        buffer: String::new(),
                    }),
                });
                Vec::new()
            }
        }
    }

    pub fn on_response(&mut self, tag: RequestTag, result: Result<Value, RpcError>) -> Vec<Effect> {
        match tag {
            RequestTag::ClientCapabilities => match result {
                Ok(_) => Vec::new(),
                Err(error) => {
                    self.set_notice(format!("client.capabilities failed: {error}"));
                    Vec::new()
                }
            },
            RequestTag::CreateSession { announce, .. } => match result {
                Ok(value) => self.apply_create(&value, announce),
                Err(error) => {
                    self.append_error(format!("failed to create session: {error}"));
                    self.set_notice("Failed to create session");
                    Vec::new()
                }
            },
            RequestTag::ListSessions => match result {
                Ok(value) => {
                    let rows = parse_session_list(&value);
                    self.overlay = Some(SessionPickerState { rows, selected: 0 });
                    self.set_notice("Pick a stored session (Enter resume · n new · Esc cancel)");
                    Vec::new()
                }
                Err(error) => {
                    self.append_error(format!("failed to list sessions: {error}"));
                    Vec::new()
                }
            },
            RequestTag::ResumeSession {
                target,
                recover,
                announce,
            } => match result {
                Ok(value) => self.apply_resume(&value, recover, announce),
                Err(error) => self.apply_resume_error(&target, recover, &error),
            },
            RequestTag::SessionStatus { session_id } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        if let Some(output) = value.get("output").and_then(Value::as_str) {
                            self.append_system(output.trim_end().to_owned());
                        }
                        Vec::new()
                    }
                    Err(error) => {
                        self.append_error(format!("session.status failed: {error}"));
                        Vec::new()
                    }
                }
            }
            RequestTag::Interrupt { session_id } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        let status = value
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("interrupted");
                        self.set_notice(format!("Interrupt requested ({status})"));
                        Vec::new()
                    }
                    Err(error) => {
                        self.append_error(format!("session.interrupt failed: {error}"));
                        Vec::new()
                    }
                }
            }
            RequestTag::CloseSession { session_id } => {
                if let Ok(value) = result
                    && let Some(messages) = value.get("messages").and_then(Value::as_array)
                {
                    for message in messages.iter().filter_map(Value::as_str) {
                        self.append_system(message.to_owned());
                    }
                }
                if self.session_id.as_deref() == Some(session_id.as_str()) {
                    self.set_notice("Closed previous session");
                }
                Vec::new()
            }
            RequestTag::Submit { session_id, text } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        let status = value
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("streaming");
                        if status == "streaming" {
                            self.running = true;
                            self.notice = None;
                        } else {
                            self.set_notice(format!("prompt.submit: {status}"));
                        }
                        Vec::new()
                    }
                    Err(error) => {
                        self.remove_optimistic_user(&text);
                        if error.code == 4009 {
                            self.queued.push_back(text);
                            self.set_notice(format!(
                                "Session busy; queued message ({} queued)",
                                self.queued.len()
                            ));
                        } else {
                            if self.input.is_empty() {
                                self.set_input(text);
                            }
                            self.append_error(format!("prompt.submit failed: {error}"));
                            self.set_notice("Prompt not accepted");
                        }
                        Vec::new()
                    }
                }
            }
            RequestTag::SyncEvents { session_id, apply } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                match result {
                    Ok(value) => self.apply_events_since(&value, apply),
                    Err(error) => {
                        self.append_error(format!("session.events.since failed: {error}"));
                        Vec::new()
                    }
                }
            }
            RequestTag::SlashExec {
                session_id,
                command,
            } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        let branch_session = value
                            .get("branched_session_id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.trim().is_empty())
                            .map(str::to_owned);
                        let mut effects = match value.get("type").and_then(Value::as_str) {
                            Some("prefill") => {
                                if let Some(message) = value
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .filter(|text| !text.trim().is_empty())
                                {
                                    self.set_input(message.to_owned());
                                }
                                let notice = value
                                    .get("notice")
                                    .and_then(Value::as_str)
                                    .filter(|text| !text.trim().is_empty())
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| {
                                        "↶ Undid one turn — edit and resubmit, or send a new message."
                                            .to_owned()
                                    });
                                self.append_system(notice.clone());
                                self.set_notice(notice);
                                Vec::new()
                            }
                            Some("send") => {
                                let notice = value
                                    .get("notice")
                                    .and_then(Value::as_str)
                                    .filter(|text| !text.trim().is_empty())
                                    .map(str::to_owned);
                                if let Some(notice) = notice.clone() {
                                    self.append_system(notice.clone());
                                    self.set_notice(notice);
                                }
                                if let Some(message) = value
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .filter(|text| !text.trim().is_empty())
                                {
                                    self.submit_prompt(message.to_owned())
                                } else {
                                    Vec::new()
                                }
                            }
                            _ => {
                                let output = value
                                    .get("output")
                                    .and_then(Value::as_str)
                                    .filter(|text| !text.trim().is_empty())
                                    .unwrap_or("(no output)");
                                self.append_system(output.to_owned());
                                if let Some(warning) = value
                                    .get("warning")
                                    .and_then(Value::as_str)
                                    .filter(|text| !text.trim().is_empty())
                                {
                                    self.append_system(format!("Warning: {warning}"));
                                }
                                Vec::new()
                            }
                        };
                        if let Some(child) = branch_session {
                            self.set_notice("Switching to branch…");
                            effects.push(self.resume_effect(child, false, true));
                        }
                        effects
                    }
                    Err(error) => {
                        self.append_error(format!("/{command} failed: {error}"));
                        self.set_notice(format!("/{command} not available on this backend"));
                        Vec::new()
                    }
                }
            }
            RequestTag::ModelOptions => match result {
                Ok(value) => {
                    let picker = ModelPickerState::from_value(&value);
                    if picker.rows.is_empty() {
                        self.append_system("No configured models available.");
                        self.set_notice("No models available");
                    } else {
                        self.panel = Some(PanelState::ModelPicker(picker));
                        self.set_notice("Pick a model (Enter apply · Esc cancel)");
                    }
                    Vec::new()
                }
                Err(error) => {
                    self.append_error(format!("model.options failed: {error}"));
                    self.set_notice("Model list unavailable");
                    Vec::new()
                }
            },
            RequestTag::SetModel {
                session_id,
                model,
                provider,
            } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        let model = value
                            .get("value")
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                            .map(str::to_owned)
                            .unwrap_or(model);
                        let provider = value
                            .get("provider")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or(provider);
                        if !model.is_empty() {
                            self.session_info.model = model.clone();
                        }
                        if !provider.is_empty() {
                            self.session_info.provider = provider.clone();
                        }
                        let label = if provider.is_empty() {
                            model
                        } else {
                            format!("{model} ({provider})")
                        };
                        self.append_system(format!("Model set to {label}."));
                        self.set_notice(format!("Model: {label}"));
                        Vec::new()
                    }
                    Err(error) => {
                        self.append_error(format!("config.set model failed: {error}"));
                        self.set_notice("Model switch failed");
                        Vec::new()
                    }
                }
            }
            RequestTag::Steer {
                session_id,
                text,
                requeue_on_reject,
            } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        let status = value
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("queued");
                        if status == "queued" || status == "redirected" || status == "steered" {
                            self.append_system(format!(
                                "Steer {}: {}",
                                if status == "queued" { "queued" } else { "sent" },
                                truncate_chars(&text, 80)
                            ));
                            self.set_notice("Steer sent");
                        } else if requeue_on_reject {
                            self.queued.push_back(text);
                            self.append_system(
                                "Steer rejected (turn ended); message kept in the queue.",
                            );
                            self.set_notice(format!(
                                "Queued message ({} queued)",
                                self.queued.len()
                            ));
                        } else {
                            self.append_system("Steer rejected (no active turn).");
                            self.set_notice("Steer rejected");
                        }
                        Vec::new()
                    }
                    Err(error) => {
                        if requeue_on_reject {
                            self.queued.push_back(text);
                            self.set_notice(format!(
                                "Steer failed; queued message ({} queued)",
                                self.queued.len()
                            ));
                        } else {
                            self.set_notice("Steer failed");
                        }
                        self.append_error(format!("session.steer failed: {error}"));
                        Vec::new()
                    }
                }
            }
            RequestTag::ShellExec {
                session_id,
                command,
            } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        let output = value
                            .get("output")
                            .and_then(Value::as_str)
                            .unwrap_or("(no output)");
                        self.append_system(output.to_owned());
                        Vec::new()
                    }
                    Err(error) => {
                        self.append_error(format!("!{command} failed: {error}"));
                        self.set_notice("Shell execution not available on this backend");
                        Vec::new()
                    }
                }
            }
        }
    }

    fn apply_create(&mut self, value: &Value, announce: bool) -> Vec<Effect> {
        let created = parse_session_create_result(value);
        if created.session_id.is_empty() {
            self.append_error("session.create returned no session_id");
            return Vec::new();
        }
        self.session_id = Some(created.session_id.clone());
        self.recovery_target = Some(created.session_id.clone());
        self.session_info = created.info;
        if self.session_info.title.is_empty() {
            // Keep whatever title came back; `/new [title]` is reflected by the
            // gateway when it assigns one, otherwise the footer falls back to id.
        }
        self.transcript = transcript_from_messages(&created.messages);
        self.streaming = None;
        self.running = false;
        self.last_seq = 0;
        self.usage = None;
        self.queued.clear();
        self.overlay = None;
        self.panel = None;
        self.recovery_attempts.clear();
        if announce {
            self.append_system(format!("Started session {}", short_id(&created.session_id)));
        }
        self.set_notice("Session ready");
        Vec::new()
    }

    fn apply_resume(&mut self, value: &Value, recover: bool, announce: bool) -> Vec<Effect> {
        let snapshot = parse_session_snapshot(value);
        if snapshot.session_id.is_empty() {
            self.append_error("session.resume returned no session_id");
            return Vec::new();
        }
        self.overlay = None;
        self.panel = None;
        let open_requests = parse_open_requests(value);
        let keep_local_live = recover && snapshot.running && self.running;
        if keep_local_live {
            let sid = snapshot.session_id.clone();
            self.merge_session_info(snapshot.info);
            self.session_id = Some(sid.clone());
            self.running = true;
            self.recovery_target = Some(sid.clone());
            self.recovery_attempts.clear();
            self.set_notice("Reconnected; resuming live turn");
            let mut effects = Vec::new();
            for request in open_requests {
                effects.extend(self.on_server_request(
                    request.id,
                    &request.method,
                    &request.params,
                ));
            }
            effects.push(Effect::Request {
                tag: RequestTag::SyncEvents {
                    session_id: sid.clone(),
                    apply: true,
                },
                method: "session.events.since".to_owned(),
                params: json!({
                    "session_id": sid,
                    "last_seen": self.last_seq,
                }),
            });
            return effects;
        }
        let sid = snapshot.session_id.clone();
        let was_running = snapshot.running;
        self.session_id = Some(sid.clone());
        self.recovery_target = Some(sid.clone());
        self.merge_session_info(snapshot.info);
        self.transcript = transcript_from_messages(&snapshot.messages);
        self.streaming = None;
        self.running = was_running;
        self.last_seq = 0;
        self.recovery_attempts.clear();
        if announce {
            let title = self
                .session_title()
                .map(|title| format!(" · {title}"))
                .unwrap_or_default();
            self.append_system(format!("Resumed session {}{}", short_id(&sid), title));
        }
        self.set_notice("Session resumed");
        let mut effects = Vec::new();
        for request in open_requests {
            effects.extend(self.on_server_request(request.id, &request.method, &request.params));
        }
        effects.push(Effect::Request {
            tag: RequestTag::SyncEvents {
                session_id: sid.clone(),
                apply: false,
            },
            method: "session.events.since".to_owned(),
            params: json!({ "session_id": sid, "last_seen": 0 }),
        });
        effects
    }

    fn apply_resume_error(&mut self, target: &str, recover: bool, error: &RpcError) -> Vec<Effect> {
        if recover {
            if error.code == 4007 || error.code == 4001 {
                self.append_error(format!(
                    "Previous session {target} is no longer available on the reconnected gateway"
                ));
                self.session_id = None;
                self.recovery_target = None;
                self.last_seq = 0;
                self.streaming = None;
                self.running = false;
                self.transcript.clear();
                self.recovery_attempts.clear();
                self.set_notice("Starting a fresh session");
                return vec![Effect::Request {
                    tag: RequestTag::CreateSession {
                        title: None,
                        announce: true,
                    },
                    method: "session.create".to_owned(),
                    params: self.create_params(None),
                }];
            }
            self.append_error(format!("session.resume failed during recovery: {error}"));
            self.set_notice("Reconnect resume failed");
            return Vec::new();
        }
        self.append_error(format!("failed to resume {target}: {error}"));
        self.set_notice("Resume failed");
        Vec::new()
    }

    fn apply_events_since(&mut self, value: &Value, apply: bool) -> Vec<Effect> {
        let parsed: EventsSinceResult = parse_events_since(value);
        if let Some(epoch) = parsed.epoch.as_deref()
            && self
                .replay_epoch
                .as_deref()
                .is_some_and(|current| current != epoch)
        {
            if apply {
                self.append_system(
                    "Gateway replay epoch changed; some live events may be missing.",
                );
            }
            self.replay_epoch = Some(epoch.to_owned());
        }
        let mut effects = Vec::new();
        if apply {
            if parsed.truncated {
                self.append_system("Event replay was truncated; history may have gaps.");
            } else {
                for event in parsed.events {
                    effects.extend(self.apply_event(event));
                }
            }
        }
        self.last_seq = self.last_seq.max(parsed.latest_seq);
        for request in parsed.open_requests {
            effects.extend(self.on_server_request(request.id, &request.method, &request.params));
        }
        effects
    }

    fn remove_optimistic_user(&mut self, text: &str) {
        if self
            .transcript
            .last()
            .is_some_and(|entry| entry.role == Role::User && entry.text == text)
        {
            self.transcript.pop();
        }
    }

    pub fn submit_prompt(&mut self, text: String) -> Vec<Effect> {
        let Some(session_id) = self.session_id.clone() else {
            self.append_system("No active session yet; wait for connection or run /new.");
            return Vec::new();
        };
        if self.running {
            self.queued.push_back(text);
            self.set_notice(format!(
                "Session busy; queued message ({} queued)",
                self.queued.len()
            ));
            return Vec::new();
        }
        self.transcript.push(TranscriptEntry::user(text.clone()));
        self.scroll_from_bottom = 0;
        self.set_notice("Sending prompt…");
        vec![Effect::Request {
            tag: RequestTag::Submit {
                session_id: session_id.clone(),
                text: text.clone(),
            },
            method: "prompt.submit".to_owned(),
            params: json!({ "session_id": session_id, "text": text }),
        }]
    }

    fn start_new_session(&mut self, title: Option<String>) -> Vec<Effect> {
        let mut effects = Vec::new();
        if let Some(session_id) = self.session_id.clone()
            && !self.running
        {
            effects.push(Effect::Request {
                tag: RequestTag::CloseSession {
                    session_id: session_id.clone(),
                },
                method: "session.close".to_owned(),
                params: json!({ "session_id": session_id }),
            });
        }
        let title = title
            .map(|title| title.trim().to_owned())
            .filter(|title| !title.is_empty());
        effects.push(Effect::Request {
            tag: RequestTag::CreateSession {
                title: title.clone(),
                announce: true,
            },
            method: "session.create".to_owned(),
            params: self.create_params(title.as_deref()),
        });
        effects
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }
        if let Some(index) = self.visible_prompt_index() {
            return self.handle_prompt_key(index, key);
        }
        if self.panel.is_some() {
            return self.handle_panel_key(key);
        }
        if self.overlay.is_some() {
            return self.handle_picker_key(key);
        }
        self.handle_chat_key(key)
    }

    fn handle_prompt_key(&mut self, index: usize, key: KeyEvent) -> Vec<Effect> {
        let reply = match &mut self.prompts[index].kind {
            PromptKind::Approval(approval) => approval.handle_key(&key),
            PromptKind::Clarify(clarify) => clarify.handle_key(&key),
            PromptKind::Value(value_prompt) => value_prompt.handle_key(&key),
        };
        match reply {
            Some(result) => {
                let removed = self.prompts.remove(index);
                self.notice = None;
                vec![Effect::Respond {
                    id: removed.id,
                    result,
                }]
            }
            None => Vec::new(),
        }
    }

    fn handle_picker_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C'))) {
            self.overlay = None;
            self.notice = None;
            return Vec::new();
        }
        let Some(picker) = self.overlay.as_mut() else {
            return Vec::new();
        };
        match key.code {
            KeyCode::Up => {
                if picker.selected > 0 {
                    picker.selected -= 1;
                }
                Vec::new()
            }
            KeyCode::Down => {
                if picker.selected + 1 < picker.rows.len() {
                    picker.selected += 1;
                }
                Vec::new()
            }
            KeyCode::Home => {
                picker.selected = 0;
                Vec::new()
            }
            KeyCode::End => {
                picker.selected = picker.rows.len().saturating_sub(1);
                Vec::new()
            }
            KeyCode::Char('n' | 'N') => {
                self.overlay = None;
                self.notice = None;
                self.start_new_session(None)
            }
            KeyCode::Char(digit @ '1'..='9') => {
                let index = digit as usize - '1' as usize;
                if index < picker.rows.len() {
                    picker.selected = index;
                    let target = picker.rows[index].id.clone();
                    self.overlay = None;
                    self.notice = Some(format!("Resuming {}…", short_id(&target)));
                    return vec![self.resume_effect(target, false, true)];
                }
                Vec::new()
            }
            KeyCode::Enter => {
                let Some(row) = picker.rows.get(picker.selected) else {
                    return Vec::new();
                };
                let target = row.id.clone();
                self.overlay = None;
                self.notice = Some(format!("Resuming {}…", short_id(&target)));
                vec![self.resume_effect(target, false, true)]
            }
            _ => Vec::new(),
        }
    }

    fn handle_panel_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C'))) {
            self.panel = None;
            self.notice = None;
            return Vec::new();
        }
        let Some(PanelState::ModelPicker(picker)) = self.panel.as_mut() else {
            self.panel = None;
            return Vec::new();
        };
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if picker.selected > 0 {
                    picker.selected -= 1;
                }
                Vec::new()
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if picker.selected + 1 < picker.rows.len() {
                    picker.selected += 1;
                }
                Vec::new()
            }
            KeyCode::Home => {
                picker.selected = 0;
                Vec::new()
            }
            KeyCode::End => {
                picker.selected = picker.rows.len().saturating_sub(1);
                Vec::new()
            }
            KeyCode::Enter => {
                let Some(row) = picker.rows.get(picker.selected).cloned() else {
                    self.panel = None;
                    return Vec::new();
                };
                let Some(session_id) = self.session_id.clone() else {
                    self.panel = None;
                    self.append_system("No active session yet; wait for connection or run /new.");
                    return Vec::new();
                };
                self.panel = None;
                let value = if row.provider.is_empty() {
                    row.model.clone()
                } else {
                    format!("{} --provider {}", row.model, row.provider)
                };
                self.set_notice(format!("Switching model to {}…", row.model));
                vec![Effect::Request {
                    tag: RequestTag::SetModel {
                        session_id: session_id.clone(),
                        model: row.model.clone(),
                        provider: row.provider.clone(),
                    },
                    method: "config.set".to_owned(),
                    params: json!({
                        "session_id": session_id,
                        "key": "model",
                        "value": value,
                    }),
                }]
            }
            _ => Vec::new(),
        }
    }

    fn open_model_picker(&mut self) -> Vec<Effect> {
        self.set_notice("Loading models…");
        let mut params = Map::new();
        if let Some(session_id) = self.session_id.clone() {
            params.insert("session_id".to_owned(), json!(session_id));
        }
        vec![Effect::Request {
            tag: RequestTag::ModelOptions,
            method: "model.options".to_owned(),
            params: Value::Object(params),
        }]
    }

    fn print_queue(&mut self) {
        if self.queued.is_empty() {
            self.append_system(
                "Queue is empty. Usage: /queue [list|add <text>|edit <N> <text>|remove <N>|move <from> <to>|clear|steer <N>]",
            );
            return;
        }
        let mut lines = vec![format!("Queued messages ({}):", self.queued.len())];
        for (index, item) in self.queued.iter().enumerate() {
            lines.push(format!("  {}. {}", index + 1, truncate_chars(item, 80)));
        }
        self.append_system(lines.join("\n"));
    }

    fn queue_index(token: &str, len: usize) -> Option<usize> {
        token
            .parse::<usize>()
            .ok()
            .filter(|index| *index >= 1 && *index <= len)
            .map(|index| index - 1)
    }

    fn enqueue_local(&mut self, text: String) {
        self.queued.push_back(text);
        self.set_notice(format!("Queued message ({} queued)", self.queued.len()));
    }

    fn handle_queue_slash(&mut self, args: &str) -> Vec<Effect> {
        let trimmed = args.trim();
        if trimmed.is_empty() {
            self.print_queue();
            return Vec::new();
        }
        let (verb, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((verb, rest)) => (verb.to_ascii_lowercase(), rest.trim()),
            None => (trimmed.to_ascii_lowercase(), ""),
        };
        match verb.as_str() {
            "list" | "ls" | "show" | "status" => {
                if rest.is_empty() {
                    self.print_queue();
                } else {
                    self.enqueue_local(trimmed.to_owned());
                }
                Vec::new()
            }
            "add" => {
                if rest.is_empty() {
                    self.append_system("Usage: /queue add <text>");
                } else {
                    self.enqueue_local(rest.to_owned());
                    self.append_system(format!(
                        "Queued message {}: {}",
                        self.queued.len(),
                        truncate_chars(rest, 80)
                    ));
                }
                Vec::new()
            }
            "edit" | "set" => {
                let (token, text) = match rest.split_once(char::is_whitespace) {
                    Some((token, text)) => (token, text.trim()),
                    None => (rest, ""),
                };
                let len = self.queued.len();
                let Some(index) = Self::queue_index(token, len) else {
                    self.append_system(format!(
                        "Queue item not found. Usage: /queue edit <1-{len}> <text>"
                    ));
                    return Vec::new();
                };
                if text.is_empty() {
                    self.append_system("Usage: /queue edit <N> <text>");
                    return Vec::new();
                }
                if let Some(slot) = self.queued.get_mut(index) {
                    *slot = text.to_owned();
                }
                self.set_notice(format!("Edited queued message {}", index + 1));
                self.append_system(format!(
                    "Edited queued message {}: {}",
                    index + 1,
                    truncate_chars(text, 80)
                ));
                Vec::new()
            }
            "remove" | "rm" | "delete" | "del" | "pop" => {
                let len = self.queued.len();
                let Some(index) = Self::queue_index(rest, len) else {
                    self.append_system(format!(
                        "Queue item not found. Usage: /queue remove <1-{len}>"
                    ));
                    return Vec::new();
                };
                if let Some(removed) = self.queued.remove(index) {
                    self.set_notice(format!("Removed queued message {}", index + 1));
                    self.append_system(format!(
                        "Removed queued message {}: {}",
                        index + 1,
                        truncate_chars(&removed, 80)
                    ));
                }
                Vec::new()
            }
            "move" => {
                let mut bits = rest.split_whitespace();
                let from = bits.next().unwrap_or("");
                let to = bits.next().unwrap_or("");
                let len = self.queued.len();
                let (Some(from), Some(to)) =
                    (Self::queue_index(from, len), Self::queue_index(to, len))
                else {
                    self.append_system(format!("Usage: /queue move <1-{len}> <1-{len}>"));
                    return Vec::new();
                };
                if from != to
                    && let Some(item) = self.queued.remove(from)
                {
                    self.queued.insert(to, item);
                }
                self.set_notice(format!("Moved queued message {} → {}", from + 1, to + 1));
                self.append_system(format!("Moved queued message {} to {}", from + 1, to + 1));
                Vec::new()
            }
            "clear" => {
                let count = self.queued.len();
                self.queued.clear();
                self.set_notice("Queue cleared");
                self.append_system(if count == 1 {
                    "Cleared 1 queued message.".to_owned()
                } else {
                    format!("Cleared {count} queued messages.")
                });
                Vec::new()
            }
            "steer" => {
                let len = self.queued.len();
                let Some(index) = Self::queue_index(rest, len) else {
                    self.append_system(format!("Usage: /queue steer <1-{len}>"));
                    return Vec::new();
                };
                let Some(session_id) = self.session_id.clone() else {
                    self.append_system("No active session yet.");
                    return Vec::new();
                };
                if !self.running {
                    self.append_system("No active turn; queued message left in the queue.");
                    return Vec::new();
                }
                let Some(text) = self.queued.remove(index) else {
                    return Vec::new();
                };
                self.set_notice("Sending steer…");
                vec![Effect::Request {
                    tag: RequestTag::Steer {
                        session_id: session_id.clone(),
                        text: text.clone(),
                        requeue_on_reject: true,
                    },
                    method: "session.steer".to_owned(),
                    params: json!({ "session_id": session_id, "text": text }),
                }]
            }
            _ => {
                self.enqueue_local(trimmed.to_owned());
                Vec::new()
            }
        }
    }

    pub fn export_markdown(&self) -> String {
        let mut out = String::new();
        let title = self
            .session_title()
            .unwrap_or("Hermes transcript")
            .to_owned();
        out.push_str("# ");
        out.push_str(&title);
        out.push_str("\n\n");
        if let Some(session_id) = self.session_id.as_deref() {
            out.push_str(&format!("- Session: `{session_id}`\n"));
        }
        if !self.session_info.model.is_empty() {
            let model = if self.session_info.provider.is_empty() {
                self.session_info.model.clone()
            } else {
                format!(
                    "{} ({})",
                    self.session_info.model, self.session_info.provider
                )
            };
            out.push_str(&format!("- Model: {model}\n"));
        }
        out.push_str("\n---\n\n");
        for entry in &self.transcript {
            match entry.role {
                Role::User => {
                    out.push_str("## User\n\n");
                    out.push_str(entry.text.trim_end());
                    out.push_str("\n\n");
                }
                Role::Assistant => {
                    out.push_str("## Hermes\n\n");
                    if !entry.tools.is_empty() {
                        for tool in &entry.tools {
                            let status = match tool.status {
                                ToolStatus::Running => "running",
                                ToolStatus::Complete => "complete",
                                ToolStatus::Blocked => "blocked",
                            };
                            out.push_str(&format!("- `{}` ({status})", tool.name));
                            if let Some(detail) = tool
                                .detail
                                .as_deref()
                                .filter(|detail| !detail.trim().is_empty())
                            {
                                out.push_str(&format!(": {}", truncate_chars(detail.trim(), 120)));
                            }
                            out.push('\n');
                        }
                        out.push('\n');
                    }
                    out.push_str(entry.text.trim_end());
                    out.push_str("\n\n");
                }
                Role::System => {
                    out.push_str("> ");
                    out.push_str(&entry.text.replace('\n', "\n> "));
                    out.push_str("\n\n");
                }
                Role::Tool => {
                    out.push_str("- **Tool:** ");
                    out.push_str(entry.text.trim());
                    out.push('\n');
                }
                Role::Error => {
                    out.push_str("**Error:** ");
                    out.push_str(&entry.text.replace('\n', " "));
                    out.push_str("\n\n");
                }
            }
        }
        if let Some(streaming) = &self.streaming
            && !streaming.text.trim().is_empty()
        {
            out.push_str("## Hermes (partial)\n\n");
            out.push_str(streaming.text.trim_end());
            out.push_str("\n\n");
        }
        out
    }

    fn handle_chat_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if ctrl && matches!(key.code, KeyCode::Char('c' | 'C')) {
            return self.handle_ctrl_c();
        }
        if ctrl && matches!(key.code, KeyCode::Char('d' | 'D')) {
            return vec![Effect::Quit];
        }
        if ctrl && matches!(key.code, KeyCode::Char('l' | 'L')) {
            return self.start_new_session(None);
        }
        if ctrl && matches!(key.code, KeyCode::Char('j' | 'J')) {
            self.insert_newline();
            return Vec::new();
        }
        if ctrl && matches!(key.code, KeyCode::Char('a' | 'A')) {
            self.cursor = 0;
            return Vec::new();
        }
        if ctrl && matches!(key.code, KeyCode::Char('e' | 'E')) {
            self.cursor = self.input.chars().count();
            return Vec::new();
        }
        if ctrl && matches!(key.code, KeyCode::Char('u' | 'U')) {
            let byte = byte_index(&self.input, self.cursor);
            self.input.drain(..byte);
            self.cursor = 0;
            self.on_input_changed();
            return Vec::new();
        }
        if ctrl && matches!(key.code, KeyCode::Char('k' | 'K')) {
            let byte = byte_index(&self.input, self.cursor);
            self.input.truncate(byte);
            self.on_input_changed();
            return Vec::new();
        }
        if ctrl && matches!(key.code, KeyCode::Char('w' | 'W')) {
            self.delete_word_left();
            return Vec::new();
        }
        if alt && key.code == KeyCode::Enter {
            self.insert_newline();
            return Vec::new();
        }
        match key.code {
            KeyCode::Enter => {
                if shift || ctrl {
                    self.insert_newline();
                    return Vec::new();
                }
                if self.input.ends_with('\\') {
                    self.input.pop();
                    let byte = byte_index(&self.input, self.cursor);
                    if self.cursor == self.input.chars().count() + 1 {
                        // The trailing backslash was at the cursor.
                        self.cursor = self.input.chars().count();
                    }
                    let _ = byte;
                    self.insert_newline();
                    return Vec::new();
                }
                if self.palette_enter_applies_completion() {
                    return self.apply_palette_completion();
                }
                self.submit_input()
            }
            KeyCode::Tab => self.apply_palette_completion(),
            KeyCode::BackTab => {
                if !self.palette_matches().is_empty() {
                    let len = self.palette_matches().len();
                    self.palette_selected = if self.palette_selected == 0 {
                        len - 1
                    } else {
                        self.palette_selected - 1
                    };
                }
                Vec::new()
            }
            KeyCode::Up => {
                if !self.palette_matches().is_empty() {
                    if self.palette_selected > 0 {
                        self.palette_selected -= 1;
                    }
                    Vec::new()
                } else {
                    self.history_previous();
                    Vec::new()
                }
            }
            KeyCode::Down => {
                if !self.palette_matches().is_empty() {
                    let len = self.palette_matches().len();
                    if self.palette_selected + 1 < len {
                        self.palette_selected += 1;
                    }
                    Vec::new()
                } else {
                    self.history_next();
                    Vec::new()
                }
            }
            KeyCode::PageUp => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(10);
                Vec::new()
            }
            KeyCode::PageDown => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(10);
                Vec::new()
            }
            KeyCode::Left => {
                if ctrl {
                    self.cursor = word_left(&self.input, self.cursor);
                } else {
                    self.cursor = self.cursor.saturating_sub(1);
                }
                Vec::new()
            }
            KeyCode::Right => {
                if ctrl {
                    self.cursor = word_right(&self.input, self.cursor);
                } else {
                    self.cursor = (self.cursor + 1).min(self.input.chars().count());
                }
                Vec::new()
            }
            KeyCode::Home => {
                self.cursor = 0;
                Vec::new()
            }
            KeyCode::End => {
                self.cursor = self.input.chars().count();
                Vec::new()
            }
            KeyCode::Backspace => {
                self.delete_back();
                Vec::new()
            }
            KeyCode::Delete => {
                self.delete_forward();
                Vec::new()
            }
            KeyCode::Char(ch) if !ctrl && !alt => {
                self.insert_char(ch);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn handle_ctrl_c(&mut self) -> Vec<Effect> {
        if self.running
            && let Some(session_id) = self.session_id.clone()
        {
            self.set_notice("Interrupting turn…");
            return vec![Effect::Request {
                tag: RequestTag::Interrupt {
                    session_id: session_id.clone(),
                },
                method: "session.interrupt".to_owned(),
                params: json!({ "session_id": session_id }),
            }];
        }
        if !self.input.is_empty() {
            self.set_input("");
            self.notice = None;
            return Vec::new();
        }
        vec![Effect::Quit]
    }

    fn palette_enter_applies_completion(&self) -> bool {
        let matches = self.palette_matches();
        if matches.is_empty() {
            return false;
        }
        let trimmed = self.input.trim();
        let token = trimmed.trim_start_matches('/').to_ascii_lowercase();
        if token.is_empty() {
            return true;
        }
        !matches.iter().any(|command| {
            command.name == token || command.aliases.iter().any(|alias| *alias == token)
        })
    }

    fn apply_palette_completion(&mut self) -> Vec<Effect> {
        let Some(command) = self.palette_selected_command() else {
            return Vec::new();
        };
        let mut text = format!("/{}", command.name);
        if !command.args_hint.is_empty() {
            text.push(' ');
        }
        self.set_input(text);
        self.notice = None;
        Vec::new()
    }

    fn submit_input(&mut self) -> Vec<Effect> {
        let text = self.input.trim().to_owned();
        if text.is_empty() {
            return Vec::new();
        }
        if self.history.last().is_none_or(|last| last != &text) {
            self.history.push(text.clone());
        }
        self.history_pos = None;
        self.history_draft.clear();
        self.set_input("");
        self.notice = None;
        if text.starts_with('/') {
            return self.handle_slash(&text);
        }
        if let Some(command) = text.strip_prefix('!') {
            let Some(session_id) = self.session_id.clone() else {
                self.append_system("No active session yet; wait for connection or run /new.");
                return Vec::new();
            };
            let command = command.trim().to_owned();
            if command.is_empty() {
                self.append_system("Usage: !<shell command>");
                return Vec::new();
            }
            return vec![Effect::Request {
                tag: RequestTag::ShellExec {
                    session_id: session_id.clone(),
                    command: command.clone(),
                },
                method: "shell.exec".to_owned(),
                params: json!({ "session_id": session_id, "command": command }),
            }];
        }
        self.submit_prompt(text)
    }

    fn handle_slash(&mut self, text: &str) -> Vec<Effect> {
        let body = text.trim_start_matches('/');
        let mut parts = body.splitn(2, char::is_whitespace);
        let command = parts.next().unwrap_or_default().to_ascii_lowercase();
        let args = parts.next().unwrap_or_default().trim().to_owned();
        match command.as_str() {
            "help" => {
                self.append_system(help_text());
                Vec::new()
            }
            "quit" | "exit" => vec![Effect::Quit],
            "new" | "clear" | "reset" => self.start_new_session((!args.is_empty()).then_some(args)),
            "resume" | "sessions" => {
                if args.is_empty() {
                    vec![Effect::Request {
                        tag: RequestTag::ListSessions,
                        method: "session.list".to_owned(),
                        params: json!({}),
                    }]
                } else {
                    self.notice = Some(format!("Resuming {}…", short_id(&args)));
                    vec![self.resume_effect(args, false, true)]
                }
            }
            "status" => {
                let Some(session_id) = self.session_id.clone() else {
                    self.append_system("No active session yet.");
                    return Vec::new();
                };
                vec![Effect::Request {
                    tag: RequestTag::SessionStatus {
                        session_id: session_id.clone(),
                    },
                    method: "session.status".to_owned(),
                    params: json!({ "session_id": session_id }),
                }]
            }
            "stop" | "interrupt" => {
                let Some(session_id) = self.session_id.clone() else {
                    self.append_system("No active session yet.");
                    return Vec::new();
                };
                if !self.running {
                    self.append_system("No active turn to interrupt.");
                    return Vec::new();
                }
                vec![Effect::Request {
                    tag: RequestTag::Interrupt {
                        session_id: session_id.clone(),
                    },
                    method: "session.interrupt".to_owned(),
                    params: json!({ "session_id": session_id }),
                }]
            }
            "queue" | "q" => self.handle_queue_slash(&args),
            "steer" | "s" => {
                let payload = args.trim();
                if payload.is_empty() {
                    self.append_system("Usage: /steer <message>");
                    return Vec::new();
                }
                let Some(session_id) = self.session_id.clone() else {
                    self.append_system("No active session yet.");
                    return Vec::new();
                };
                if !self.running {
                    self.enqueue_local(payload.to_owned());
                    self.append_system("No active turn; queued message for the next turn.");
                    return Vec::new();
                }
                self.set_notice("Sending steer…");
                vec![Effect::Request {
                    tag: RequestTag::Steer {
                        session_id: session_id.clone(),
                        text: payload.to_owned(),
                        requeue_on_reject: true,
                    },
                    method: "session.steer".to_owned(),
                    params: json!({ "session_id": session_id, "text": payload }),
                }]
            }
            "models" => self.open_model_picker(),
            "theme" => {
                let value = args.trim();
                if value.is_empty() {
                    self.append_system(format!(
                        "Theme: {} (resolved: {})",
                        self.theme.name.label(),
                        self.theme.resolved.label()
                    ));
                    return Vec::new();
                }
                match ThemeName::parse(value) {
                    Some(name) => {
                        self.theme = Theme::from_name(name);
                        let label = self.theme.name.label();
                        let resolved = self.theme.resolved.label();
                        self.set_notice(format!("Theme: {label}"));
                        self.append_system(format!("Theme set to {label} ({resolved})."));
                    }
                    None => self.append_system("Usage: /theme [dark|light|auto]"),
                }
                Vec::new()
            }
            "copy" => {
                let arg = args.trim();
                if arg.eq_ignore_ascii_case("all") {
                    let content = self.export_markdown();
                    self.set_notice("Copied transcript");
                    self.append_system(format!(
                        "Copying transcript ({} chars) to clipboard…",
                        content.chars().count()
                    ));
                    return vec![Effect::Local {
                        action: LocalAction::CopyText { text: content },
                    }];
                }
                let replies: Vec<&TranscriptEntry> = self
                    .transcript
                    .iter()
                    .filter(|entry| entry.role == Role::Assistant && !entry.text.trim().is_empty())
                    .collect();
                if replies.is_empty() {
                    self.append_system("No assistant reply to copy.");
                    return Vec::new();
                }
                let target = if arg.is_empty() {
                    replies.last().copied()
                } else {
                    match arg.parse::<usize>() {
                        Ok(number) if number >= 1 => replies.get(number - 1).copied(),
                        _ => None,
                    }
                };
                let Some(target) = target else {
                    self.append_system("Usage: /copy [N|all]");
                    return Vec::new();
                };
                let text = target.text.clone();
                self.set_notice("Copied assistant reply");
                self.append_system(format!(
                    "Copying assistant reply ({} chars) to clipboard…",
                    text.chars().count()
                ));
                vec![Effect::Local {
                    action: LocalAction::CopyText { text },
                }]
            }
            "export" | "save" => {
                let content = self.export_markdown();
                let path = if args.trim().is_empty() {
                    let filename = match self.session_id.as_deref() {
                        Some(id) => format!("hermes-session-{}.md", short_id(id)),
                        None => "hermes-transcript.md".to_owned(),
                    };
                    if self.session_info.cwd.trim().is_empty() {
                        filename
                    } else {
                        std::path::Path::new(&self.session_info.cwd)
                            .join(filename)
                            .to_string_lossy()
                            .into_owned()
                    }
                } else {
                    args.trim().trim_matches(['"', '\'']).to_owned()
                };
                if path.is_empty() {
                    self.append_system("Usage: /export [path]");
                    return Vec::new();
                }
                self.set_notice(format!("Exporting to {path}…"));
                self.append_system(format!("Exporting transcript to {path}…"));
                vec![Effect::Local {
                    action: LocalAction::WriteFile { path, content },
                }]
            }
            "model" if args.is_empty() => self.open_model_picker(),
            _ => {
                let Some(session_id) = self.session_id.clone() else {
                    self.append_system("No active session yet.");
                    return Vec::new();
                };
                vec![Effect::Request {
                    tag: RequestTag::SlashExec {
                        session_id: session_id.clone(),
                        command: body.to_owned(),
                    },
                    method: "slash.exec".to_owned(),
                    params: json!({
                        "session_id": session_id,
                        "command": body,
                    }),
                }]
            }
        }
    }

    fn on_input_changed(&mut self) {
        self.palette_selected = 0;
        self.history_pos = None;
        self.notice = None;
    }

    fn insert_char(&mut self, ch: char) {
        if ch == '\n' || ch == '\r' {
            self.insert_newline();
            return;
        }
        let byte = byte_index(&self.input, self.cursor);
        self.input.insert(byte, ch);
        self.cursor += 1;
        self.on_input_changed();
    }

    fn insert_newline(&mut self) {
        let byte = byte_index(&self.input, self.cursor);
        self.input.insert(byte, '\n');
        self.cursor += 1;
        self.on_input_changed();
    }

    fn delete_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let start = byte_index(&self.input, self.cursor - 1);
        let end = byte_index(&self.input, self.cursor);
        self.input.replace_range(start..end, "");
        self.cursor -= 1;
        self.on_input_changed();
    }

    fn delete_forward(&mut self) {
        let len = self.input.chars().count();
        if self.cursor >= len {
            return;
        }
        let start = byte_index(&self.input, self.cursor);
        let end = byte_index(&self.input, self.cursor + 1);
        self.input.replace_range(start..end, "");
        self.on_input_changed();
    }

    fn delete_word_left(&mut self) {
        let target = word_left(&self.input, self.cursor);
        if target == self.cursor {
            return;
        }
        let start = byte_index(&self.input, target);
        let end = byte_index(&self.input, self.cursor);
        self.input.replace_range(start..end, "");
        self.cursor = target;
        self.on_input_changed();
    }

    fn history_previous(&mut self) {
        if self.history.is_empty() || self.input.contains('\n') {
            return;
        }
        let next = match self.history_pos {
            None => {
                self.history_draft = self.input.clone();
                self.history.len() - 1
            }
            Some(index) => index.saturating_sub(1),
        };
        self.history_pos = Some(next);
        let text = self.history[next].clone();
        self.input = text;
        self.cursor = self.input.chars().count();
        self.palette_selected = 0;
    }

    fn history_next(&mut self) {
        if self.input.contains('\n') {
            return;
        }
        let Some(index) = self.history_pos else {
            return;
        };
        if index + 1 < self.history.len() {
            let next = index + 1;
            self.history_pos = Some(next);
            self.input = self.history[next].clone();
            self.cursor = self.input.chars().count();
        } else {
            self.history_pos = None;
            self.input = self.history_draft.clone();
            self.cursor = self.input.chars().count();
        }
        self.palette_selected = 0;
    }
}

impl ApprovalUi {
    fn handle_key(&mut self, key: &KeyEvent) -> Option<Value> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C'))) {
            return Some(self.deny_value());
        }
        match key.code {
            KeyCode::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                }
            }
            KeyCode::Down => {
                let last = self.prompt.choices.len().saturating_sub(1);
                if self.selected < last {
                    self.selected += 1;
                }
            }
            KeyCode::Char(digit @ '1'..='9') => {
                let index = digit as usize - '1' as usize;
                if let Some(choice) = self.prompt.choices.get(index) {
                    return Some(json!({ "choice": choice }));
                }
            }
            KeyCode::Char(ch) if !ctrl => {
                let wanted = match ch.to_ascii_lowercase() {
                    'o' => Some("once"),
                    's' => Some("session"),
                    'a' => Some("always"),
                    'd' => Some("deny"),
                    _ => None,
                };
                if let Some(wanted) = wanted
                    && self.prompt.choices.iter().any(|choice| choice == wanted)
                {
                    return Some(json!({ "choice": wanted }));
                }
            }
            KeyCode::Enter => {
                if let Some(choice) = self.prompt.choices.get(self.selected) {
                    return Some(json!({ "choice": choice }));
                }
                return Some(self.deny_value());
            }
            _ => {}
        }
        None
    }

    fn deny_value(&self) -> Value {
        let choice = if self.prompt.choices.iter().any(|choice| choice == "deny") {
            "deny".to_owned()
        } else {
            self.prompt
                .choices
                .last()
                .cloned()
                .unwrap_or_else(|| "deny".to_owned())
        };
        json!({ "choice": choice })
    }
}

impl ClarifyUi {
    fn new(prompt: ClarifyPrompt) -> Self {
        let answers = prompt.prefilled_answers.clone();
        let first_unanswered = prompt
            .questions
            .iter()
            .position(|question| !answers.contains_key(&question.qid))
            .unwrap_or(0);
        let custom = prompt
            .questions
            .get(first_unanswered)
            .and_then(|question| answers.get(&question.qid))
            .cloned()
            .unwrap_or_default();
        Self {
            prompt,
            active: first_unanswered,
            selected: 0,
            typing: false,
            custom,
            picked: Vec::new(),
            answers,
        }
    }

    fn cancel_value() -> Value {
        json!({ "answers": Value::Null, "outcome": "cancelled" })
    }

    fn submitted_value(&self) -> Value {
        let mut answers = Map::new();
        for question in &self.prompt.questions {
            let value = self.answers.get(&question.qid).cloned().unwrap_or_default();
            answers.insert(question.qid.clone(), Value::String(value));
        }
        json!({ "answers": Value::Object(answers), "outcome": "submitted" })
    }

    fn handle_key(&mut self, key: &KeyEvent) -> Option<Value> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c' | 'C')) {
            return Some(Self::cancel_value());
        }
        if self.typing {
            match key.code {
                KeyCode::Esc => {
                    self.typing = false;
                    return None;
                }
                KeyCode::Enter => {
                    let value = self.custom.trim().to_owned();
                    self.typing = false;
                    return self.lock_active(value);
                }
                KeyCode::Backspace => {
                    self.custom.pop();
                    return None;
                }
                KeyCode::Char(ch) if !ctrl => {
                    self.custom.push(ch);
                    return None;
                }
                _ => return None,
            }
        }
        if key.code == KeyCode::Esc {
            return Some(Self::cancel_value());
        }
        if key.code == KeyCode::Tab || key.code == KeyCode::BackTab {
            let len = self.prompt.questions.len();
            if len > 0 {
                let delta: isize = if key.modifiers.contains(KeyModifiers::SHIFT)
                    || key.code == KeyCode::BackTab
                {
                    -1
                } else {
                    1
                };
                self.active = ((self.active as isize + delta).rem_euclid(len as isize)) as usize;
                self.selected = 0;
                self.typing = false;
                self.picked.clear();
                let qid = &self.prompt.questions[self.active].qid;
                self.custom = self.answers.get(qid).cloned().unwrap_or_default();
            }
            return None;
        }
        let Some(question) = self.prompt.questions.get(self.active).cloned() else {
            return Some(self.submitted_value());
        };
        let choices = &question.choices;
        match key.code {
            KeyCode::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                }
                None
            }
            KeyCode::Down => {
                if self.selected < choices.len() {
                    self.selected += 1;
                }
                None
            }
            KeyCode::Char(' ') if question.multi_select && self.selected < choices.len() => {
                let choice = choices[self.selected].clone();
                if let Some(pos) = self.picked.iter().position(|picked| picked == &choice) {
                    self.picked.remove(pos);
                } else {
                    self.picked.push(choice);
                }
                None
            }
            KeyCode::Char(digit @ '1'..='9') if !ctrl => {
                let index = digit as usize - '1' as usize;
                if let Some(choice) = choices.get(index) {
                    if question.multi_select {
                        if self.picked.iter().any(|picked| picked == choice) {
                            self.picked.retain(|picked| picked != choice);
                        } else {
                            self.picked.push(choice.clone());
                        }
                        None
                    } else {
                        self.lock_active(choice.clone())
                    }
                } else if choices.is_empty() {
                    self.typing = true;
                    self.custom.clear();
                    self.custom.push(digit);
                    None
                } else {
                    None
                }
            }
            KeyCode::Enter => {
                if choices.is_empty() {
                    self.typing = true;
                    self.custom = self.answers.get(&question.qid).cloned().unwrap_or_default();
                    return None;
                }
                if self.selected < choices.len() {
                    if question.multi_select {
                        let value = if self.picked.is_empty() {
                            choices[self.selected].clone()
                        } else {
                            Value::Array(
                                self.picked
                                    .iter()
                                    .map(|choice| Value::String(choice.clone()))
                                    .collect(),
                            )
                            .to_string()
                        };
                        self.lock_active(value)
                    } else {
                        self.lock_active(choices[self.selected].clone())
                    }
                } else {
                    self.typing = true;
                    self.custom = self.answers.get(&question.qid).cloned().unwrap_or_default();
                    None
                }
            }
            KeyCode::Char(ch) if !ctrl && choices.is_empty() => {
                self.typing = true;
                self.custom.clear();
                self.custom.push(ch);
                None
            }
            _ => None,
        }
    }

    fn lock_active(&mut self, value: String) -> Option<Value> {
        let Some(question) = self.prompt.questions.get(self.active) else {
            return Some(self.submitted_value());
        };
        let qid = question.qid.clone();
        self.answers.insert(qid, value);
        let next = (0..self.prompt.questions.len())
            .map(|offset| (self.active + 1 + offset) % self.prompt.questions.len())
            .find(|index| {
                let qid = &self.prompt.questions[*index].qid;
                !self.answers.contains_key(qid)
            });
        if let Some(next) = next {
            self.active = next;
            self.selected = 0;
            self.typing = false;
            self.picked.clear();
            self.custom = self
                .answers
                .get(&self.prompt.questions[next].qid)
                .cloned()
                .unwrap_or_default();
            None
        } else {
            self.active = self.active.min(self.prompt.questions.len() - 1);
            Some(self.submitted_value())
        }
    }

    pub fn active_question(&self) -> Option<&ClarifyQuestion> {
        self.prompt.questions.get(self.active)
    }
}

impl ValueUi {
    fn handle_key(&mut self, key: &KeyEvent) -> Option<Value> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C'))) {
            return Some(json!({ "value": "" }));
        }
        match key.code {
            KeyCode::Enter => Some(json!({ "value": self.buffer })),
            KeyCode::Backspace => {
                self.buffer.pop();
                None
            }
            KeyCode::Char(ch) if !ctrl => {
                self.buffer.push(ch);
                None
            }
            _ => None,
        }
    }
}

fn transcript_from_messages(
    messages: &[crate::protocol::TranscriptMessage],
) -> Vec<TranscriptEntry> {
    let mut out = Vec::new();
    for message in messages {
        match message.role.as_str() {
            "user" => {
                if !message.text.trim().is_empty() {
                    out.push(TranscriptEntry::user(message.text.clone()));
                }
            }
            "assistant" => {
                if !message.text.trim().is_empty() {
                    out.push(TranscriptEntry {
                        role: Role::Assistant,
                        text: message.text.clone(),
                        tools: Vec::new(),
                    });
                }
            }
            "system" => {
                if !message.text.trim().is_empty() {
                    out.push(TranscriptEntry::system(message.text.clone()));
                }
            }
            "tool" => {
                let mut line = message.name.clone();
                if line.is_empty() {
                    line = "tool".to_owned();
                }
                let args = compact_args(&message.args);
                if !args.is_empty() {
                    line.push(' ');
                    line.push_str(&args);
                }
                if let Some(content) = message.content.as_deref() {
                    let preview =
                        truncate_chars(content.lines().next().unwrap_or_default().trim(), 120);
                    if !preview.is_empty() {
                        line.push_str(" → ");
                        line.push_str(&preview);
                    }
                }
                out.push(TranscriptEntry {
                    role: Role::Tool,
                    text: line,
                    tools: Vec::new(),
                });
            }
            _ => {
                if !message.text.trim().is_empty() {
                    out.push(TranscriptEntry::system(message.text.clone()));
                }
            }
        }
    }
    out
}

fn help_text() -> String {
    let mut lines = vec!["Local commands:".to_owned()];
    for command in SLASH_COMMANDS {
        let args = if command.args_hint.is_empty() {
            String::new()
        } else {
            format!(" {}", command.args_hint)
        };
        let aliases = if command.aliases.is_empty() {
            String::new()
        } else {
            format!(
                " (aliases: {})",
                command
                    .aliases
                    .iter()
                    .map(|alias| format!("/{alias}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        lines.push(format!(
            "/{}{args} — {}{aliases}",
            command.name, command.description
        ));
    }
    lines.push(
        "Keys: Enter send · Shift+Enter/Alt+Enter/Ctrl+J newline · \\+Enter continue line · Tab complete · Up/Down palette or history · PgUp/PgDn scroll · Ctrl+C interrupt/clear/exit · Ctrl+D exit · Ctrl+L new session".to_owned(),
    );
    lines.push(
        "Backend slash commands fall through to slash.exec; use /help there for the server catalog. `!cmd` uses shell.exec, which is not ported by hermes-rpc.".to_owned(),
    );
    lines.join("\n")
}

pub fn short_id(session_id: &str) -> String {
    let chars: Vec<char> = session_id.chars().collect();
    if chars.len() <= 12 {
        session_id.to_owned()
    } else {
        chars.into_iter().take(12).collect()
    }
}

fn byte_index(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map(|(index, _)| index)
        .unwrap_or(text.len())
}

fn word_left(text: &str, cursor: usize) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let mut index = cursor.min(chars.len());
    while index > 0 && chars[index - 1].is_whitespace() {
        index -= 1;
    }
    while index > 0 && !chars[index - 1].is_whitespace() {
        index -= 1;
    }
    index
}

fn word_right(text: &str, cursor: usize) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let mut index = cursor.min(chars.len());
    while index < chars.len() && !chars[index].is_whitespace() {
        index += 1;
    }
    while index < chars.len() && chars[index].is_whitespace() {
        index += 1;
    }
    index
}

#[cfg(test)]
mod dashboard_bridge_tests {
    use super::*;

    #[test]
    fn session_create_params_carry_the_picked_workspace_cwd() {
        let mut app = App::with_options(AppOptions {
            initial_cwd: Some("  /tmp/picked-workspace  ".to_owned()),
            ..AppOptions::interactive()
        });
        let effects = app.on_connected(0);
        let params = effects
            .iter()
            .find_map(|effect| match effect {
                Effect::Request { method, params, .. } if method == "session.create" => {
                    Some(params.clone())
                }
                _ => None,
            })
            .expect("auto-created session request");
        assert_eq!(params["cwd"], "/tmp/picked-workspace");

        let mut app = App::with_options(AppOptions::interactive());
        let effects = app.on_connected(0);
        let params = effects
            .iter()
            .find_map(|effect| match effect {
                Effect::Request { method, params, .. } if method == "session.create" => {
                    Some(params.clone())
                }
                _ => None,
            })
            .expect("auto-created session request");
        assert!(params.get("cwd").is_none());
    }
}
