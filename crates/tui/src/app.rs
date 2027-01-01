//! Pure application state machine for the Ratatui client.
//!
//! `App` owns the transcript, streaming turn state, session picker, prompt
//! overlays, multi-line composer, slash palette and reconnect budget. All
//! side effects are returned as [`Effect`] values so the terminal runtime and
//! CI tests can execute them against real loopback RPC servers or scripted
//! fakes without touching a TTY.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use hermes_rpc::RpcError;
use serde_json::{Map, Value, json};

use crate::catalog::{
    CompletionItem, CompletionRequest, PaletteAliases, PaletteEntry, PaletteSource, SlashCatalog,
    apply_completion, byte_offset_for_char_index, completion_request_for_input,
    parse_completion_result,
};
use crate::dock::IndicatorStyle;
use crate::mcp_interactive::{McpInteractiveUi, parse_pending_requests};
use crate::paste::{
    ExpandedPaste, PasteSpan, PasteToken, collapse_paste_span, expand_paste_chip,
    expand_paste_tokens, insert_at_cursor, inside_span, paste_token_label, prune_tokens,
    shift_span, should_collapse_paste, strip_trailing_paste_newlines, trim_tokens,
};
use crate::program_status::{
    ProgramStatusReport, TurnOutcome, blocking_status_for_prompt, completion_outcome,
    derive_program_status, error_outcome,
};
use crate::protocol::{
    ApprovalPrompt, BatteryInfo, ClarifyPrompt, ClarifyQuestion, ContextUsage, ControlSnapshot,
    EventsSinceResult, GatewayEvent, SessionInfo, SessionRow, SubagentEntry, TodoSnapshot,
    ToolStatus, ToolTrace, UsageSummary, ValuePrompt, clarify_revisit_state, compact_args,
    parse_active_sessions, parse_battery_info, parse_context_usage, parse_control_snapshot,
    parse_event_params, parse_events_since, parse_open_requests, parse_prompt_cache_update,
    parse_server_request, parse_session_create_result, parse_session_history, parse_session_list,
    parse_session_snapshot, parse_subagent_list, parse_subagent_tail, truncate_chars,
};
use crate::skin::{Skin, SkinBranding};
use crate::state::{self, TuiState, UNBOUND_QUEUE_KEY};
use crate::terminal_setup::SupportedTerminal;
use crate::theme::{Theme, ThemeName};

pub const RECOVERY_LIMIT: usize = 3;
pub const RECOVERY_WINDOW_MS: u64 = 60_000;
pub const APPROVAL_HISTORY_LIMIT: usize = 50;
pub const ACTIVITY_LIMIT: usize = 8;
pub const AGENT_POLL_INTERVAL_MS: u64 = 1_500;
pub const STATS_POLL_INTERVAL_MS: u64 = 5_000;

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
        name: "keys",
        aliases: &["hotkeys"],
        args_hint: "",
        description: "show keyboard shortcut panel",
    },
    SlashCommandDef {
        name: "search",
        aliases: &["find"],
        args_hint: "[query]",
        description: "search the transcript and jump to matches",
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
        name: "recent",
        aliases: &["continue"],
        args_hint: "",
        description: "continue the latest stored session",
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
        aliases: &["backtrack"],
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
        aliases: &["colors"],
        args_hint: "[dark|light|auto]",
        description: "switch and persist the client color theme",
    },
    SlashCommandDef {
        name: "skin",
        aliases: &[],
        args_hint: "[name]",
        description: "read or switch the gateway theme skin",
    },
    SlashCommandDef {
        name: "personality",
        aliases: &[],
        args_hint: "[name|none]",
        description: "show or set the session personality overlay",
    },
    SlashCommandDef {
        name: "copy",
        aliases: &[],
        args_hint: "[N|all]",
        description: "copy an assistant reply to the clipboard",
    },
    SlashCommandDef {
        name: "paste",
        aliases: &[],
        args_hint: "",
        description: "paste clipboard text into the composer",
    },
    SlashCommandDef {
        name: "editor",
        aliases: &[],
        args_hint: "",
        description: "compose the prompt in $VISUAL/$EDITOR",
    },
    SlashCommandDef {
        name: "terminal-setup",
        aliases: &[],
        args_hint: "[auto|vscode|cursor|windsurf]",
        description: "configure IDE terminal keybindings for multiline + undo/redo",
    },
    SlashCommandDef {
        name: "agents",
        aliases: &["subagents"],
        args_hint: "[dock|refresh|collapse|expand]",
        description: "open the subagent roster or tail/steer/interrupt agents",
    },
    SlashCommandDef {
        name: "todo",
        aliases: &["tasks"],
        args_hint: "[collapse|expand|status]",
        description: "inspect or toggle the task checklist panel",
    },
    SlashCommandDef {
        name: "statusbar",
        aliases: &["sb"],
        args_hint: "[full|compact|off|top|bottom|toggle|battery|indicator]",
        description: "set the footer status bar mode, placement, battery or busy indicator",
    },
    SlashCommandDef {
        name: "active",
        aliases: &["switcher"],
        args_hint: "",
        description: "switch between live sessions and close background ones",
    },
    SlashCommandDef {
        name: "worktree",
        aliases: &[],
        args_hint: "[new [name]|list|prune [--dry-run]]",
        description: "show, list, create, or prune isolated git worktrees",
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
    pub reasoning: String,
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

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionPickerState {
    pub rows: Vec<SessionRow>,
    pub selected: usize,
    pub query: String,
    pub search_mode: bool,
    pub marked: BTreeSet<String>,
    pub editor: PickerEditor,
    pub include_archived: bool,
    pub include_hidden: bool,
    pub group_lineage: bool,
    pub confirm_delete: bool,
    pub status: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PickerEditor {
    #[default]
    None,
    Rename {
        input: String,
    },
}

impl SessionPickerState {
    fn row_visible(&self, row: &SessionRow, needle: &str) -> bool {
        if !self.include_archived && row.archived {
            return false;
        }
        if !self.include_hidden && row.hidden {
            return false;
        }
        if needle.is_empty() {
            return true;
        }
        let haystack = format!(
            "{} {} {} {} {}",
            row.title, row.preview, row.id, row.source, row.status
        )
        .to_ascii_lowercase();
        haystack.contains(needle)
    }

    pub fn visible_indices(&self) -> Vec<usize> {
        let needle = self.query.trim().to_ascii_lowercase();
        let filtered: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| self.row_visible(row, &needle).then_some(index))
            .collect();
        if !self.group_lineage {
            return filtered;
        }
        self.grouped_indices(&filtered)
    }

    /// Number of visible rows without materializing the full index list
    /// (lineage grouping only reorders, it never filters rows out).
    pub fn visible_count(&self) -> usize {
        let needle = self.query.trim().to_ascii_lowercase();
        self.rows
            .iter()
            .filter(|row| self.row_visible(row, &needle))
            .count()
    }

    /// Visible row index at `slot`; avoids allocating every index for the
    /// non-grouped picker path so very large lists stay bounded per frame.
    pub fn visible_at(&self, slot: usize) -> Option<usize> {
        if self.group_lineage {
            return self.visible_indices().get(slot).copied();
        }
        let needle = self.query.trim().to_ascii_lowercase();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| self.row_visible(row, &needle))
            .nth(slot)
            .map(|(index, _)| index)
    }

    fn grouped_indices(&self, filtered: &[usize]) -> Vec<usize> {
        let included: BTreeSet<usize> = filtered.iter().copied().collect();
        let mut children: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut roots: Vec<usize> = Vec::new();
        for &index in filtered {
            let row = &self.rows[index];
            let parent = row.parent_id.as_deref();
            let parent_present = parent.is_some_and(|parent| {
                self.rows.iter().enumerate().any(|(other_index, other)| {
                    other_index != index && other.id == parent && included.contains(&other_index)
                })
            });
            if let Some(parent) = parent.filter(|_| parent_present) {
                children.entry(parent.to_owned()).or_default().push(index);
            } else {
                roots.push(index);
            }
        }
        if roots.is_empty() && !filtered.is_empty() {
            roots.push(filtered[0]);
        }
        let mut ordered = Vec::with_capacity(filtered.len());
        let mut seen = BTreeSet::new();
        let mut stack: Vec<usize> = roots.into_iter().rev().collect();
        while let Some(index) = stack.pop() {
            if !seen.insert(index) {
                continue;
            }
            ordered.push(index);
            if let Some(row) = self.rows.get(index)
                && let Some(kids) = children.get(&row.id)
            {
                for &child in kids.iter().rev() {
                    stack.push(child);
                }
            }
        }
        for &index in filtered {
            if seen.insert(index) {
                ordered.push(index);
            }
        }
        ordered
    }

    pub fn visible_rows(&self) -> Vec<&SessionRow> {
        self.visible_indices()
            .into_iter()
            .filter_map(|index| self.rows.get(index))
            .collect()
    }

    pub fn selected_visible_index(&self) -> Option<usize> {
        let total = self.visible_count();
        (total > 0).then(|| self.selected.min(total - 1))
    }

    pub fn selected_row(&self) -> Option<&SessionRow> {
        let total = self.visible_count();
        if total == 0 {
            return None;
        }
        let slot = self.selected.min(total - 1);
        let index = self.visible_at(slot)?;
        self.rows.get(index)
    }

    pub fn marked_or_selected_rows(&self) -> Vec<SessionRow> {
        if !self.marked.is_empty() {
            self.rows
                .iter()
                .filter(|row| self.marked.contains(&row.id))
                .cloned()
                .collect()
        } else {
            self.selected_row().cloned().into_iter().collect()
        }
    }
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

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TranscriptSearchState {
    pub query: String,
    pub selected: usize,
    pub matches: Vec<usize>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatusBarMode {
    #[default]
    Full,
    Compact,
    Off,
}

impl StatusBarMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "full" | "on" | "top" | "bottom" => Some(Self::Full),
            "compact" => Some(Self::Compact),
            "off" | "hide" | "hidden" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Compact => "compact",
            Self::Off => "off",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatusBarPlacement {
    #[default]
    Bottom,
    Top,
}

impl StatusBarPlacement {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "bottom" | "down" => Some(Self::Bottom),
            "top" | "up" | "on" => Some(Self::Top),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentTailView {
    pub subagent_id: String,
    pub available: bool,
    pub text: String,
    pub truncated: bool,
    pub loading: bool,
    pub scroll: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSteerEditor {
    pub subagent_id: String,
    pub input: String,
    pub in_flight: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentsPanelState {
    pub selected: usize,
    pub tail: Option<SubagentTailView>,
    pub steer: Option<AgentSteerEditor>,
    pub status: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelState {
    ModelPicker(ModelPickerState),
    TranscriptSearch(TranscriptSearchState),
    Agents(AgentsPanelState),
    Help,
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
    pub page: usize,
    pub telling: bool,
    pub instruction: String,
    pub tell_in_flight: bool,
}

impl ApprovalUi {
    /// Gateway choices plus the local "No, and tell Hermes…" row wherever
    /// Deny is offered (upstream `approvalRows`).
    pub fn rows(&self) -> Vec<String> {
        let mut rows = self.prompt.choices.clone();
        if rows.iter().any(|choice| choice == "deny") && !rows.iter().any(|choice| choice == "tell")
        {
            rows.push("tell".to_owned());
        }
        rows
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalDecision {
    pub command: String,
    pub description: String,
    pub choice: String,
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
    pub last_lock: Option<(String, String)>,
    pub lock_in_flight: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteRow {
    Entry(PaletteEntry),
    Item(CompletionItem),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValueStage {
    Single,
    SaveLoginIdentifier,
    SaveLoginPassword { identifier: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValueUi {
    pub prompt: ValuePrompt,
    pub buffer: String,
    pub stage: ValueStage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Approval(ApprovalUi),
    Clarify(ClarifyUi),
    Value(ValueUi),
    McpInteractive(McpInteractiveUi),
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
    ReadClipboard,
    EditText { initial: String },
    WriteFile { path: String, content: String },
    WriteSaveFile { path: String, content: String },
    TerminalSetup { target: String },
    SaveState { dir: PathBuf, state: TuiState },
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
    ListSessionsIncludeArchived,
    ListSessionsHidden {
        include_archived: bool,
    },
    ActiveSessions {
        for_picker: bool,
    },
    RenameSession {
        session_id: String,
        title: String,
    },
    Title {
        session_id: String,
        title: Option<String>,
    },
    Undo {
        session_id: String,
    },
    RewindTurns {
        session_id: String,
        turns: usize,
    },
    Compress {
        session_id: String,
        focus_topic: Option<String>,
        preview: bool,
        keep_turns: Option<usize>,
        here: bool,
    },
    BranchSession {
        session_id: String,
        name: String,
    },
    SetSessionHidden {
        session_id: String,
        hidden: bool,
    },
    ClosePickerLive {
        session_id: String,
    },
    ArchiveSession {
        session_id: String,
        archived: bool,
    },
    DeleteSession {
        session_id: String,
    },
    ExportSessionHistory {
        session_id: String,
        title: String,
    },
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
        display: Option<String>,
    },
    SyncEvents {
        session_id: String,
        apply: bool,
    },
    SlashExec {
        session_id: String,
        command: String,
    },
    CommandDispatch {
        session_id: String,
        name: String,
        arg: String,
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
    Catalog {
        session_id: Option<String>,
    },
    CompleteSlash {
        input: String,
        replace_from: usize,
        skills_only: bool,
    },
    CompletePath {
        input: String,
        replace_from: usize,
    },
    ConfigGetTheme,
    ConfigSetTheme {
        theme: String,
    },
    ConfigGetReasoning,
    ConfigSetReasoning {
        value: String,
    },
    ConfigGetSkin,
    ConfigSetSkin {
        skin: String,
    },
    ConfigGetPersonality,
    ConfigSetPersonality {
        name: String,
    },
    ConfigGetIndicator,
    ConfigSetIndicator {
        style: String,
    },
    ConfigSetBattery {
        enabled: bool,
    },
    BatteryPoll,
    BatteryStatus {
        enabled: bool,
    },
    SessionExport {
        session_id: String,
        format: String,
        redact: bool,
        filename: Option<String>,
    },
    AutoResumeConfig,
    MostRecent {
        startup: bool,
    },
    ControlRead {
        session_id: String,
    },
    SubagentList {
        session_id: String,
    },
    SubagentTail {
        session_id: String,
        subagent_id: String,
    },
    SubagentSteer {
        session_id: String,
        subagent_id: String,
        text: String,
    },
    SubagentInterrupt {
        session_id: String,
        subagent_id: String,
    },
    SessionStats {
        session_id: String,
    },
    ApprovalTell {
        session_id: String,
        prompt_id: Value,
        text: String,
    },
    ClarifyLock {
        prompt_id: Value,
        question_id: String,
        answer: String,
    },
    McpInteractivePoll,
    McpInteractiveRespond {
        id: String,
        result: Value,
    },
    McpInteractiveCancel {
        id: String,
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
    pub initial_state: TuiState,
    pub initial_theme: Option<ThemeName>,
    pub state_dir: Option<PathBuf>,
    pub theme_env_pinned: bool,
    /// `Some(true)` resumes the most recent stored session at startup, `Some(false)`
    /// creates a fresh session, and `None` asks the gateway's
    /// `display.tui_auto_resume_recent` config first (upstream opt-in default).
    pub auto_resume_recent: Option<bool>,
}

impl AppOptions {
    pub fn interactive() -> Self {
        Self {
            initial_session: None,
            initial_title: None,
            initial_cwd: None,
            auto_create: true,
            initial_state: TuiState::default(),
            initial_theme: None,
            state_dir: None,
            theme_env_pinned: false,
            auto_resume_recent: Some(false),
        }
    }
}

pub struct App {
    pub connection: ConnectionState,
    pub session_id: Option<String>,
    pub session_info: SessionInfo,
    pub transcript: Vec<TranscriptEntry>,
    pub(crate) reasoning_by_entry: BTreeMap<usize, String>,
    /// `display.reasoning_full`: show complete reasoning blocks instead of the 10-line clamp.
    pub reasoning_full: bool,
    pub streaming: Option<StreamingTurn>,
    pub running: bool,
    pub turn_outcome: Option<TurnOutcome>,
    pub usage: Option<UsageSummary>,
    pub input: String,
    pub cursor: usize,
    pub scroll_from_bottom: usize,
    pub notice: Option<String>,
    pub overlay: Option<SessionPickerState>,
    pub panel: Option<PanelState>,
    pub theme: Theme,
    pub persisted_state: TuiState,
    pub focused_entry: Option<usize>,
    pub prompts: Vec<PendingPrompt>,
    pub queued: VecDeque<String>,
    pub replay_epoch: Option<String>,
    pub heartbeat: bool,
    pub last_seq: u64,
    pub palette_selected: usize,
    pub recovery_attempts: Vec<u64>,
    pub recovery_target: Option<String>,
    pub slash_catalog: Option<SlashCatalog>,
    pub completions: Vec<CompletionItem>,
    pub completion_replace_from: usize,
    pub control: Option<ControlSnapshot>,
    pub subagents: Vec<SubagentEntry>,
    pub approval_history: VecDeque<ApprovalDecision>,
    pub clarify_lock_supported: bool,
    mcp_poll_in_flight: bool,
    mcp_poll_supported: bool,
    pub skin: Option<Skin>,
    pub skin_name: Option<String>,
    pub status_bar: StatusBarMode,
    pub status_bar_placement: StatusBarPlacement,
    pub active_sessions: Vec<SessionRow>,
    pub git_branch: Option<String>,
    pub todos: Option<TodoSnapshot>,
    pub todo_collapsed: bool,
    pub context: Option<ContextUsage>,
    pub activity: VecDeque<String>,
    pub agents_dock_collapsed: bool,
    pub queue_edit: Option<usize>,
    pub paste_tokens: Vec<PasteToken>,
    pub paste_span: Option<PasteSpan>,
    pub now_ms: u64,
    pub turn_started_ms: Option<u64>,
    pub last_turn_ended_ms: Option<u64>,
    pub probed_background: Option<String>,
    pub probed_foreground: Option<String>,
    pub indicator_style: IndicatorStyle,
    pub battery_enabled: bool,
    pub battery: Option<BatteryInfo>,
    pub last_battery_poll_ms: Option<u64>,
    pub prompt_cache_warm_until: Option<f64>,
    last_agent_poll_ms: Option<u64>,
    last_stats_poll_ms: Option<u64>,
    last_active_poll_ms: Option<u64>,
    theme_sync_available: bool,
    theme_env_pinned: bool,
    auto_resume_recent: Option<bool>,
    completion_input_seen: String,
    completion_dirty: bool,
    state_dir: Option<PathBuf>,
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
        let theme_name = options
            .initial_theme
            .or_else(|| options.initial_state.theme_name());
        let theme = theme_name.map(Theme::from_name).unwrap_or_default();
        let status_bar = options
            .initial_state
            .status_bar_mode()
            .and_then(StatusBarMode::parse)
            .unwrap_or_default();
        let status_bar_placement = options
            .initial_state
            .status_bar_position()
            .and_then(StatusBarPlacement::parse)
            .unwrap_or_default();
        let indicator_style = options
            .initial_state
            .indicator_style()
            .and_then(IndicatorStyle::parse)
            .unwrap_or_default();
        let battery_enabled = options.initial_state.battery_enabled().unwrap_or(false);
        let mut app = Self {
            connection: ConnectionState::Connecting,
            session_id: None,
            session_info: SessionInfo::default(),
            transcript: Vec::new(),
            reasoning_by_entry: BTreeMap::new(),
            reasoning_full: false,
            streaming: None,
            running: false,
            turn_outcome: None,
            usage: None,
            input: String::new(),
            cursor: 0,
            scroll_from_bottom: 0,
            notice: None,
            overlay: None,
            panel: None,
            theme,
            persisted_state: options.initial_state,
            focused_entry: None,
            prompts: Vec::new(),
            queued: VecDeque::new(),
            replay_epoch: None,
            heartbeat: false,
            last_seq: 0,
            palette_selected: 0,
            recovery_attempts: Vec::new(),
            recovery_target: None,
            slash_catalog: None,
            completions: Vec::new(),
            completion_replace_from: 0,
            control: None,
            subagents: Vec::new(),
            approval_history: VecDeque::new(),
            clarify_lock_supported: false,
            mcp_poll_in_flight: false,
            mcp_poll_supported: true,
            skin: None,
            skin_name: None,
            status_bar,
            status_bar_placement,
            active_sessions: Vec::new(),
            git_branch: None,
            todos: None,
            todo_collapsed: false,
            context: None,
            activity: VecDeque::new(),
            agents_dock_collapsed: false,
            queue_edit: None,
            paste_tokens: Vec::new(),
            paste_span: None,
            now_ms: 0,
            turn_started_ms: None,
            last_turn_ended_ms: None,
            probed_background: None,
            probed_foreground: None,
            indicator_style,
            battery_enabled,
            battery: None,
            last_battery_poll_ms: None,
            prompt_cache_warm_until: None,
            last_agent_poll_ms: None,
            last_stats_poll_ms: None,
            last_active_poll_ms: None,
            theme_sync_available: false,
            theme_env_pinned: options.theme_env_pinned,
            auto_resume_recent: options.auto_resume_recent,
            completion_input_seen: String::new(),
            completion_dirty: false,
            state_dir: options
                .state_dir
                .filter(|path| !path.as_os_str().is_empty()),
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
        };
        app.reapply_theme();
        app
    }

    fn save_state_effects(&self) -> Vec<Effect> {
        match &self.state_dir {
            Some(dir) => vec![Effect::Local {
                action: LocalAction::SaveState {
                    dir: dir.clone(),
                    state: self.persisted_state.clone(),
                },
            }],
            None => Vec::new(),
        }
    }

    fn queue_key(&self) -> String {
        self.session_id
            .clone()
            .unwrap_or_else(|| UNBOUND_QUEUE_KEY.to_owned())
    }

    fn sync_queue_state(&mut self) {
        let key = self.queue_key();
        let items: Vec<String> = self.queued.iter().cloned().collect();
        self.persisted_state.set_queue(&key, &items);
        if self
            .queue_edit
            .is_some_and(|index| index >= self.queued.len())
        {
            self.queue_edit = None;
        }
    }

    fn queue_save_effects(&mut self) -> Vec<Effect> {
        self.sync_queue_state();
        self.save_state_effects()
    }

    fn restore_queue_for(&mut self, session_id: &str) -> usize {
        let mut restored = self.persisted_state.queue_for(session_id);
        if restored.is_empty() {
            let unbound = self.persisted_state.queue_for(UNBOUND_QUEUE_KEY);
            if !unbound.is_empty() {
                restored = unbound;
                self.persisted_state.queues.remove(UNBOUND_QUEUE_KEY);
                self.persisted_state.set_queue(session_id, &restored);
            }
        }
        let count = restored.len();
        self.queued = restored.into_iter().collect();
        if count > 0 {
            self.append_system(format!(
                "Restored {count} queued message{} for this session.",
                if count == 1 { "" } else { "s" }
            ));
        }
        count
    }

    fn search_panel_effect(&mut self, query: String) -> Vec<Effect> {
        let query = query.trim().to_owned();
        let matches = search_transcript_matches(&self.transcript, self.streaming.as_ref(), &query);
        self.panel = Some(PanelState::TranscriptSearch(TranscriptSearchState {
            query,
            selected: 0,
            matches,
        }));
        self.set_notice("Search transcript (↑/↓ match · Enter jump · Esc close)");
        Vec::new()
    }

    fn open_help_panel(&mut self) -> Vec<Effect> {
        self.panel = Some(PanelState::Help);
        self.set_notice("Keys and local commands (Esc closes)");
        Vec::new()
    }

    fn open_session_list(&mut self, include_archived: bool) -> Vec<Effect> {
        self.open_session_list_filtered(include_archived, false)
    }

    fn open_session_list_filtered(
        &mut self,
        include_archived: bool,
        include_hidden: bool,
    ) -> Vec<Effect> {
        self.set_notice("Loading sessions…");
        let (tag, params) = if include_hidden {
            let mut params = json!({ "limit": 200, "include_hidden": true });
            if include_archived {
                params["include_archived"] = json!(true);
            }
            (RequestTag::ListSessionsHidden { include_archived }, params)
        } else if include_archived {
            (
                RequestTag::ListSessionsIncludeArchived,
                json!({ "limit": 200, "include_archived": true }),
            )
        } else {
            (RequestTag::ListSessions, json!({ "limit": 200 }))
        };
        vec![
            Effect::Request {
                tag,
                method: "session.list".to_owned(),
                params,
            },
            self.active_sessions_effect(true),
        ]
    }

    fn active_sessions_effect(&self, for_picker: bool) -> Effect {
        let mut params = Map::new();
        if let Some(session_id) = self.session_id.as_deref() {
            params.insert("current_session_id".to_owned(), json!(session_id));
        }
        Effect::Request {
            tag: RequestTag::ActiveSessions { for_picker },
            method: "session.active_list".to_owned(),
            params: Value::Object(params),
        }
    }

    pub fn session_title(&self) -> Option<&str> {
        if !self.session_info.title.trim().is_empty() {
            Some(self.session_info.title.as_str())
        } else {
            None
        }
    }

    pub fn branding(&self) -> SkinBranding {
        self.skin
            .as_ref()
            .map(Skin::effective_branding)
            .unwrap_or_default()
    }

    pub fn help_text(&self) -> String {
        help_text_with_header(self.branding().help_header_or_default())
    }

    pub fn apply_skin_value(&mut self, value: &Value) -> bool {
        let Some(skin) = Skin::from_value(value) else {
            return false;
        };
        if !skin.name.trim().is_empty() {
            self.skin_name = Some(skin.name.trim().to_owned());
        }
        self.skin = Some(skin);
        self.reapply_theme();
        true
    }

    fn resolve_theme(&self, name: ThemeName) -> Theme {
        let base = Theme::resolve_with_probe(
            name,
            self.probed_background.as_deref(),
            self.probed_foreground.as_deref(),
        );
        let themed = match &self.skin {
            Some(skin) => base.with_skin(skin),
            None => base,
        };
        crate::theme::normalize_for_ansi_light_terminal(
            themed,
            |key| std::env::var(key).ok(),
            themed.resolved == ThemeName::Light,
        )
    }

    fn reapply_theme(&mut self) {
        let name = self.theme.name;
        self.theme = self.resolve_theme(name);
    }

    fn set_theme_name(&mut self, name: ThemeName) {
        self.theme = self.resolve_theme(name);
    }

    /// Apply live OSC 10/11 probe answers. Exactly `#000000` is the unset
    /// default fingerprint and is distrusted; the foreground is the polarity
    /// tiebreaker for transparent profiles. Explicit env/theme pins still win
    /// inside theme resolution.
    pub fn apply_terminal_color_probe(
        &mut self,
        background: Option<String>,
        foreground: Option<String>,
    ) -> bool {
        let mut changed = false;
        if let Some(background) = background
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| value != "#000000" && crate::terminal::parse_osc_color(value).is_some())
            && self.probed_background.is_none()
        {
            self.probed_background = Some(background);
            changed = true;
        }
        if let Some(foreground) = foreground
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| crate::terminal::parse_osc_color(value).is_some())
            && self.probed_foreground.is_none()
        {
            self.probed_foreground = Some(foreground);
            changed = true;
        }
        if changed {
            self.reapply_theme();
        }
        changed
    }

    fn refresh_git_branch(&mut self) {
        let from_info = self.session_info.branch.trim();
        self.git_branch = if !from_info.is_empty() {
            Some(from_info.to_owned())
        } else {
            crate::dock::git_branch_for_dir(&self.session_info.cwd)
        };
    }

    pub fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some(text.into());
    }

    pub fn set_input(&mut self, text: impl Into<String>) {
        self.input = text.into();
        self.cursor = self.input.chars().count();
        self.palette_selected = 0;
        self.history_pos = None;
        self.completions.clear();
        self.completion_input_seen.clear();
        self.completion_replace_from = 0;
        self.paste_span = None;
        self.paste_tokens.clear();
    }

    fn push_assistant_entry(&mut self, text: String, tools: Vec<ToolTrace>, reasoning: String) {
        let index = self.transcript.len();
        if reasoning.trim().is_empty() {
            self.reasoning_by_entry.remove(&index);
        } else {
            self.reasoning_by_entry.insert(index, reasoning);
        }
        self.transcript.push(TranscriptEntry {
            role: Role::Assistant,
            text,
            tools,
        });
    }

    pub fn append_system(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !text.trim().is_empty() {
            self.transcript.push(TranscriptEntry::system(text));
            self.scroll_from_bottom = 0;
            self.focused_entry = None;
        }
    }

    pub fn append_error(&mut self, text: impl Into<String>) {
        self.transcript.push(TranscriptEntry::error(text));
        self.scroll_from_bottom = 0;
        self.focused_entry = None;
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

    /// Current OSC 7501 program status derived from blocking prompts, running
    /// turn state and the last turn outcome.
    pub fn program_status(&self) -> ProgramStatusReport {
        let blocking = self.visible_prompt().map(blocking_status_for_prompt);
        derive_program_status(self.running, blocking, self.turn_outcome.as_ref())
    }

    pub fn is_command_name_position(&self) -> bool {
        let trimmed = self.input.trim_start();
        if !trimmed.starts_with('/') || trimmed.contains('\n') {
            return false;
        }
        !trimmed[1..].chars().any(char::is_whitespace)
    }

    /// Slash palette matches for the current input when it is a single-line
    /// `/command` prefix (no whitespace yet), merging local commands, the
    /// gateway's `commands.catalog` (non-shadowed backend commands + skills)
    /// and `complete.slash` command-name items.
    pub fn palette_matches(&self) -> Vec<PaletteEntry> {
        if !self.is_command_name_position() {
            return Vec::new();
        }
        let trimmed = self.input.trim_start();
        let prefix = trimmed[1..].to_ascii_lowercase();
        let mut entries: Vec<PaletteEntry> =
            SLASH_COMMANDS.iter().map(PaletteEntry::from_def).collect();
        let mut known: BTreeSet<String> = BTreeSet::new();
        for entry in &entries {
            known.insert(entry.name.to_ascii_lowercase());
            for alias in entry.aliases.iter() {
                known.insert(alias.to_ascii_lowercase());
            }
        }
        if let Some(catalog) = &self.slash_catalog {
            for (key, description) in &catalog.pairs {
                let bare = SlashCatalog::bare_key(key);
                if bare.is_empty() || known.contains(&bare) || catalog.is_retired(&bare) {
                    continue;
                }
                if catalog
                    .command_for(&bare)
                    .is_some_and(|command| !command.slash_exec)
                {
                    continue;
                }
                let aliases: Vec<String> = catalog
                    .aliases_for(key)
                    .into_iter()
                    .filter(|alias| !known.contains(alias))
                    .collect();
                known.insert(bare.clone());
                for alias in &aliases {
                    known.insert(alias.clone());
                }
                let source = if catalog.is_skill(key, &bare) {
                    PaletteSource::Skill
                } else {
                    PaletteSource::Catalog
                };
                entries.push(PaletteEntry {
                    name: bare,
                    aliases: PaletteAliases::new(aliases),
                    args_hint: String::new(),
                    description: description.clone(),
                    source,
                });
            }
            // Tolerate gateways whose catalog lists skills only in `skills`.
            for key in catalog.skills.keys() {
                let bare = SlashCatalog::bare_key(key);
                if bare.is_empty() || known.contains(&bare) || catalog.is_retired(&bare) {
                    continue;
                }
                known.insert(bare.clone());
                entries.push(PaletteEntry {
                    name: bare,
                    aliases: PaletteAliases::default(),
                    args_hint: String::new(),
                    description: "Skill".to_owned(),
                    source: PaletteSource::Skill,
                });
            }
        }
        for item in &self.completions {
            let raw = if !item.text.trim().is_empty() {
                item.text.trim()
            } else {
                item.display.trim()
            };
            let raw = raw.trim_start_matches('/').trim();
            if raw.is_empty() {
                continue;
            }
            let key = raw.to_ascii_lowercase();
            if known.contains(&key) {
                continue;
            }
            known.insert(key);
            let description = if !item.meta.trim().is_empty() {
                item.meta.clone()
            } else if item.is_skill() {
                "skill".to_owned()
            } else {
                String::new()
            };
            entries.push(PaletteEntry {
                name: raw.to_owned(),
                aliases: PaletteAliases::default(),
                args_hint: String::new(),
                description,
                source: if item.is_skill() {
                    PaletteSource::Skill
                } else {
                    PaletteSource::Catalog
                },
            });
        }
        if prefix.is_empty() {
            return entries;
        }
        let mut ranked: Vec<(u8, usize, usize, PaletteEntry)> = entries
            .into_iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let (rank, score) = slash_match_rank(&entry, &prefix)?;
                Some((rank, score, index, entry))
            })
            .collect();
        ranked.sort_by_key(|(rank, score, index, _)| (*rank, *score, *index));
        ranked.into_iter().map(|(_, _, _, entry)| entry).collect()
    }

    pub fn palette_selected_entry(&self) -> Option<PaletteEntry> {
        let matches = self.palette_matches();
        if matches.is_empty() {
            return None;
        }
        let index = self.palette_selected.min(matches.len() - 1);
        matches.into_iter().nth(index)
    }

    /// The rows the palette overlay renders and navigates: command entries at
    /// the `/command` position, or remote `complete.slash`/`complete.path`
    /// items for argument, inline-skill and path completion.
    pub fn palette_rows(&self) -> Vec<PaletteRow> {
        if self.is_command_name_position() {
            return self
                .palette_matches()
                .into_iter()
                .map(PaletteRow::Entry)
                .collect();
        }
        self.completions
            .iter()
            .cloned()
            .map(PaletteRow::Item)
            .collect()
    }

    fn selected_completion_item(&self) -> Option<CompletionItem> {
        if self.completions.is_empty() || self.is_command_name_position() {
            return None;
        }
        let index = self.palette_selected.min(self.completions.len() - 1);
        self.completions.get(index).cloned()
    }

    /// Poll the shared host interactive registry when connected and no poll is already in
    /// flight. Bounded by the caller's ticker and disabled after an unsupported-method reply.
    pub fn poll_mcp_interactive(&mut self) -> Vec<Effect> {
        if !matches!(self.connection, ConnectionState::Connected)
            || self.mcp_poll_in_flight
            || !self.mcp_poll_supported
        {
            return Vec::new();
        }
        self.mcp_poll_in_flight = true;
        vec![Effect::Request {
            tag: RequestTag::McpInteractivePoll,
            method: "mcp.interactive.pending".to_owned(),
            params: json!({}),
        }]
    }

    fn remove_mcp_interactive_prompt(&mut self, id: &str) {
        self.prompts.retain(|prompt| {
            !matches!(
                &prompt.kind,
                PromptKind::McpInteractive(ui) if ui.request.id == id
            )
        });
    }

    fn sync_mcp_interactive_prompts(&mut self, value: &Value) {
        let requests = parse_pending_requests(value);
        let incoming: BTreeSet<String> =
            requests.iter().map(|request| request.id.clone()).collect();
        self.prompts.retain(|prompt| match &prompt.kind {
            PromptKind::McpInteractive(ui) => incoming.contains(&ui.request.id),
            _ => true,
        });
        let mut existing: BTreeSet<String> = self
            .prompts
            .iter()
            .filter_map(|prompt| match &prompt.kind {
                PromptKind::McpInteractive(ui) => Some(ui.request.id.clone()),
                _ => None,
            })
            .collect();
        let mut added = false;
        for request in requests {
            if !existing.insert(request.id.clone()) {
                continue;
            }
            // Never collide with an in-flight server-request prompt id.
            if self
                .prompts
                .iter()
                .any(|prompt| prompt.id == json!(request.id))
            {
                continue;
            }
            self.prompts.push(PendingPrompt {
                id: json!(request.id.clone()),
                session_id: None,
                kind: PromptKind::McpInteractive(McpInteractiveUi::new(request)),
            });
            added = true;
        }
        if added && self.notice.is_none() {
            self.set_notice("MCP request waiting");
        }
    }

    pub fn on_connected(&mut self, now_ms: u64) -> Vec<Effect> {
        self.connection = ConnectionState::Connected;
        self.connected_once = true;
        self.now_ms = now_ms;
        self.last_agent_poll_ms = None;
        self.last_stats_poll_ms = None;
        self.last_active_poll_ms = None;
        self.last_battery_poll_ms = None;
        self.mcp_poll_in_flight = false;
        self.mcp_poll_supported = true;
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
        effects.push(Effect::Request {
            tag: RequestTag::ConfigGetTheme,
            method: "config.get".to_owned(),
            params: json!({ "key": "theme" }),
        });
        effects.push(Effect::Request {
            tag: RequestTag::ConfigGetReasoning,
            method: "config.get".to_owned(),
            params: json!({ "key": "reasoning" }),
        });
        if self.battery_enabled {
            self.last_battery_poll_ms = Some(now_ms);
            effects.push(Self::battery_poll_effect());
        }
        if let Some(target) = self.pending_resume.take() {
            effects.push(self.resume_effect(target, false, true));
        } else if let Some(session_id) = self.session_id.clone() {
            effects.push(self.resume_effect(session_id, true, false));
        } else if self.auto_create {
            match self.auto_resume_recent {
                Some(true) => effects.push(self.most_recent_effect(true)),
                Some(false) => effects.push(self.create_session_effect(false)),
                None => effects.push(Effect::Request {
                    tag: RequestTag::AutoResumeConfig,
                    method: "config.get".to_owned(),
                    params: json!({ "key": "auto_resume_recent" }),
                }),
            }
        }
        effects
    }

    fn create_session_effect(&mut self, announce: bool) -> Effect {
        let title = self.initial_title.take();
        Effect::Request {
            tag: RequestTag::CreateSession {
                title: title.clone(),
                announce,
            },
            method: "session.create".to_owned(),
            params: self.create_params(title.as_deref()),
        }
    }

    fn most_recent_effect(&self, startup: bool) -> Effect {
        Effect::Request {
            tag: RequestTag::MostRecent { startup },
            method: "session.most_recent".to_owned(),
            params: json!({}),
        }
    }

    fn catalog_effect(&self, session_id: Option<&str>) -> Effect {
        let mut params = Map::new();
        if let Some(session_id) = session_id.map(str::trim).filter(|id| !id.is_empty()) {
            params.insert("session_id".to_owned(), json!(session_id));
        }
        Effect::Request {
            tag: RequestTag::Catalog {
                session_id: session_id.map(str::to_owned),
            },
            method: "commands.catalog".to_owned(),
            params: Value::Object(params),
        }
    }

    fn control_read_effect(session_id: &str) -> Effect {
        Effect::Request {
            tag: RequestTag::ControlRead {
                session_id: session_id.to_owned(),
            },
            method: "session.control.read".to_owned(),
            params: json!({ "session_id": session_id }),
        }
    }

    fn subagent_list_effect(session_id: &str) -> Effect {
        Effect::Request {
            tag: RequestTag::SubagentList {
                session_id: session_id.to_owned(),
            },
            method: "subagent.list".to_owned(),
            params: json!({ "session_id": session_id }),
        }
    }

    fn subagent_tail_effect(session_id: &str, subagent_id: &str) -> Effect {
        Effect::Request {
            tag: RequestTag::SubagentTail {
                session_id: session_id.to_owned(),
                subagent_id: subagent_id.to_owned(),
            },
            method: "subagent.tail".to_owned(),
            params: json!({ "session_id": session_id, "subagent_id": subagent_id }),
        }
    }

    fn subagent_steer_effect(session_id: &str, subagent_id: &str, text: &str) -> Effect {
        Effect::Request {
            tag: RequestTag::SubagentSteer {
                session_id: session_id.to_owned(),
                subagent_id: subagent_id.to_owned(),
                text: text.to_owned(),
            },
            method: "subagent.steer".to_owned(),
            params: json!({
                "session_id": session_id,
                "subagent_id": subagent_id,
                "text": text,
            }),
        }
    }

    fn subagent_interrupt_effect(session_id: &str, subagent_id: &str) -> Effect {
        Effect::Request {
            tag: RequestTag::SubagentInterrupt {
                session_id: session_id.to_owned(),
                subagent_id: subagent_id.to_owned(),
            },
            method: "subagent.interrupt".to_owned(),
            params: json!({ "session_id": session_id, "subagent_id": subagent_id }),
        }
    }

    fn session_stats_effect(session_id: &str) -> Effect {
        Effect::Request {
            tag: RequestTag::SessionStats {
                session_id: session_id.to_owned(),
            },
            method: "session.stats".to_owned(),
            params: json!({ "session_id": session_id }),
        }
    }

    fn battery_poll_effect() -> Effect {
        Effect::Request {
            tag: RequestTag::BatteryPoll,
            method: "system.battery".to_owned(),
            params: json!({}),
        }
    }

    pub const BATTERY_POLL_INTERVAL_MS: u64 = 30_000;

    /// Periodic client tick (called by the terminal loop's ticker; tests call
    /// it with explicit timestamps): advances the spinner/elapsed clock and
    /// refreshes `subagent.list` / `session.stats` on bounded intervals.
    pub fn on_tick(&mut self, now_ms: u64) -> Vec<Effect> {
        self.now_ms = now_ms;
        if !matches!(self.connection, ConnectionState::Connected) {
            return Vec::new();
        }
        let mut effects = Vec::new();
        if self.battery_enabled
            && self
                .last_battery_poll_ms
                .is_none_or(|last| now_ms.saturating_sub(last) >= Self::BATTERY_POLL_INTERVAL_MS)
        {
            self.last_battery_poll_ms = Some(now_ms);
            effects.push(Self::battery_poll_effect());
        }
        let Some(session_id) = self.session_id.clone() else {
            return effects;
        };
        if self
            .last_agent_poll_ms
            .is_none_or(|last| now_ms.saturating_sub(last) >= AGENT_POLL_INTERVAL_MS)
        {
            self.last_agent_poll_ms = Some(now_ms);
            effects.push(Self::subagent_list_effect(&session_id));
        }
        if self
            .last_stats_poll_ms
            .is_none_or(|last| now_ms.saturating_sub(last) >= STATS_POLL_INTERVAL_MS)
        {
            self.last_stats_poll_ms = Some(now_ms);
            effects.push(Self::session_stats_effect(&session_id));
        }
        if self
            .last_active_poll_ms
            .is_none_or(|last| now_ms.saturating_sub(last) >= STATS_POLL_INTERVAL_MS)
        {
            self.last_active_poll_ms = Some(now_ms);
            effects.push(self.active_sessions_effect(false));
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
        self.mcp_poll_in_flight = false;
        if !self.prompts.is_empty() {
            let removed = std::mem::take(&mut self.prompts);
            for prompt in removed {
                if let PromptKind::Clarify(clarify) = &prompt.kind {
                    let text = clarify
                        .prompt
                        .abandoned_text(&clarify.answers, "disconnected");
                    self.append_system(text);
                }
            }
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
        self.turn_outcome = Some(error_outcome(Some(reason)));
        if let Some(streaming) = self.streaming.take()
            && (!streaming.text.is_empty()
                || !streaming.tools.is_empty()
                || !streaming.reasoning.is_empty())
        {
            self.push_assistant_entry(streaming.text, streaming.tools, streaming.reasoning);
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
            skin,
        } = event
        {
            if let Some(epoch) = replay_epoch {
                self.replay_epoch = Some(epoch);
            }
            self.heartbeat = heartbeat;
            if let Some(skin) = skin {
                let visual = skin_notice_worthy(&skin);
                if self.apply_skin_value(&skin) && visual {
                    self.set_notice(format!(
                        "Theme skin: {}",
                        self.skin_name.as_deref().unwrap_or("default")
                    ));
                }
            }
            return Vec::new();
        }
        if let GatewayEvent::SkinChanged { skin } = event {
            if let Some(skin) = skin
                && self.apply_skin_value(&skin)
            {
                self.set_notice(format!(
                    "Theme skin: {}",
                    self.skin_name.as_deref().unwrap_or("default")
                ));
            }
            return Vec::new();
        }
        if let GatewayEvent::RequestCancel {
            id, method, reason, ..
        } = event
        {
            if let Some(index) = self.prompts.iter().position(|prompt| prompt.id == id) {
                let removed = self.prompts.remove(index);
                self.set_notice(format!("Prompt cancelled: {} ({})", method, reason));
                if let PromptKind::Clarify(clarify) = &removed.kind {
                    let reason_label = match reason.as_str() {
                        "timeout" | "timed_out" => "timed out",
                        "cancelled" | "canceled" => "cancelled",
                        "" => "cancelled",
                        other => other,
                    };
                    let text = clarify
                        .prompt
                        .abandoned_text(&clarify.answers, reason_label);
                    self.append_system(text);
                } else {
                    self.append_system(format!("Prompt cancelled: {method} ({reason})"));
                }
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
            GatewayEvent::Ready { .. } | GatewayEvent::SkinChanged { .. } => Vec::new(),
            GatewayEvent::MessageStart { .. } => {
                self.running = true;
                self.turn_outcome = None;
                if self.turn_started_ms.is_none() {
                    self.turn_started_ms = Some(self.now_ms);
                }
                if self.streaming.is_none() {
                    self.streaming = Some(StreamingTurn::default());
                }
                self.scroll_from_bottom = 0;
                self.focused_entry = None;
                Vec::new()
            }
            GatewayEvent::MessageDelta { text, .. } => {
                self.running = true;
                let streaming = self.streaming.get_or_insert_with(StreamingTurn::default);
                streaming.text.push_str(&text);
                self.scroll_from_bottom = 0;
                self.focused_entry = None;
                Vec::new()
            }
            GatewayEvent::ReasoningDelta { text, .. } => {
                self.running = true;
                let streaming = self.streaming.get_or_insert_with(StreamingTurn::default);
                streaming.reasoning.push_str(&text);
                self.scroll_from_bottom = 0;
                self.focused_entry = None;
                Vec::new()
            }
            GatewayEvent::ToolStart {
                tool_id,
                name,
                args,
                ..
            } => {
                self.running = true;
                self.focused_entry = None;
                let streaming = self.streaming.get_or_insert_with(StreamingTurn::default);
                if let Some(tool) = streaming
                    .tools
                    .iter_mut()
                    .find(|tool| tool.tool_id == tool_id)
                {
                    tool.name = name;
                    tool.status = ToolStatus::Running;
                    if args.is_some() {
                        tool.args = args;
                    }
                } else {
                    streaming.tools.push(ToolTrace {
                        tool_id,
                        name,
                        status: ToolStatus::Running,
                        detail: None,
                        args,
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
                todo,
                ..
            } => {
                self.flush_abandoned_clarify("timed out");
                if let Some(todo) = todo {
                    self.set_todo_snapshot(todo);
                }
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
                        args: None,
                    });
                }
                Vec::new()
            }
            GatewayEvent::MessageComplete {
                text,
                usage,
                context,
                status,
                error,
                recoverable,
                response_previewed,
                ..
            } => {
                self.flush_abandoned_clarify("timed out");
                self.complete_turn(
                    text,
                    usage,
                    context,
                    &status,
                    error,
                    recoverable,
                    response_previewed,
                )
            }
            GatewayEvent::RequestCancel { .. } => Vec::new(),
            GatewayEvent::McpProgress {
                progress,
                total,
                message,
                ..
            } => {
                if let Some(message) = message {
                    self.set_notice(format!("MCP: {message}"));
                } else if let Some(total) = total.filter(|total| *total > 0.0) {
                    self.set_notice(format!(
                        "MCP progress: {:.0}%",
                        (progress / total * 100.0).clamp(0.0, 100.0)
                    ));
                }
                Vec::new()
            }
            GatewayEvent::SessionInfo { info, .. } => {
                self.merge_session_info(info);
                Vec::new()
            }
            GatewayEvent::ControlUpdate { control, .. } => {
                self.control = Some(control);
                Vec::new()
            }
            GatewayEvent::TodoUpdated { todo, .. } => {
                self.set_todo_snapshot(todo);
                Vec::new()
            }
            GatewayEvent::SessionUsage {
                usage,
                prompt_cache,
                ..
            } => {
                self.merge_context(usage);
                if let Some(update) = prompt_cache {
                    self.prompt_cache_warm_until = update;
                }
                Vec::new()
            }
            GatewayEvent::StatusUpdate { kind, text, .. } => {
                if !text.trim().is_empty() {
                    let _ = kind;
                    self.push_activity(text.clone());
                    self.set_notice(text.clone());
                    self.append_system(text);
                }
                Vec::new()
            }
            GatewayEvent::Unknown { .. } => Vec::new(),
        }
    }

    fn set_todo_snapshot(&mut self, todo: TodoSnapshot) {
        if todo.todos.is_empty() && todo.revision == 0 {
            self.todos = None;
        } else {
            self.todos = Some(todo);
        }
    }

    fn merge_context(&mut self, usage: ContextUsage) {
        if !usage.present {
            return;
        }
        if let Some(current) = self.context.as_mut() {
            current.merge_from(usage);
        } else {
            self.context = Some(usage);
        }
    }

    fn push_activity(&mut self, text: String) {
        let text = truncate_chars(text.trim(), 160);
        if text.is_empty() {
            return;
        }
        if self.activity.back().is_some_and(|last| last == &text) {
            return;
        }
        self.activity.push_back(text);
        while self.activity.len() > ACTIVITY_LIMIT {
            self.activity.pop_front();
        }
    }

    fn flush_abandoned_clarify(&mut self, reason: &str) {
        let Some(index) = self.prompts.iter().position(|prompt| {
            (prompt.session_id.is_none()
                || self.session_id.is_none()
                || prompt.session_id == self.session_id)
                && matches!(&prompt.kind, PromptKind::Clarify(clarify) if !clarify.lock_in_flight)
        }) else {
            return;
        };
        let removed = self.prompts.remove(index);
        if let PromptKind::Clarify(clarify) = &removed.kind {
            let text = clarify.prompt.abandoned_text(&clarify.answers, reason);
            self.append_system(text);
        }
        if self.notice.is_some() {
            self.notice = None;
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
        if !info.branch.is_empty() {
            self.session_info.branch = info.branch;
        }
        if !info.release_date.is_empty() {
            self.session_info.release_date = info.release_date;
        }
        if info.update_behind.is_some() {
            self.session_info.update_behind = info.update_behind;
        }
        if info.mcp_connected > 0 {
            self.session_info.mcp_connected = info.mcp_connected;
        }
        self.refresh_git_branch();
    }

    #[allow(clippy::too_many_arguments)]
    fn complete_turn(
        &mut self,
        payload_text: String,
        usage: Option<UsageSummary>,
        context: Option<ContextUsage>,
        status: &str,
        error: Option<String>,
        recoverable: bool,
        response_previewed: bool,
    ) -> Vec<Effect> {
        self.running = false;
        self.turn_outcome = Some(completion_outcome(
            false,
            status,
            error.as_deref(),
            &payload_text,
            response_previewed,
        ));
        self.turn_started_ms = None;
        self.last_turn_ended_ms = Some(self.now_ms);
        if let Some(context) = context {
            self.merge_context(context);
        }
        let streaming = self.streaming.take().unwrap_or_default();
        let final_text = if payload_text.trim().is_empty() {
            streaming.text
        } else {
            payload_text
        };
        let tools = streaming.tools;
        let reasoning = streaming.reasoning;
        if let Some(usage) = usage {
            self.usage = Some(usage);
        }
        match status {
            "complete" => {
                if !final_text.trim().is_empty()
                    || !tools.is_empty()
                    || !reasoning.trim().is_empty()
                {
                    self.push_assistant_entry(final_text, tools, reasoning);
                }
            }
            "interrupted" => {
                if !final_text.trim().is_empty()
                    || !tools.is_empty()
                    || !reasoning.trim().is_empty()
                {
                    self.push_assistant_entry(final_text, tools, reasoning);
                }
                self.append_system("Turn interrupted.");
            }
            other => {
                if !final_text.trim().is_empty()
                    || !tools.is_empty()
                    || !reasoning.trim().is_empty()
                {
                    self.push_assistant_entry(final_text, tools, reasoning);
                }
                let detail = error.unwrap_or_else(|| format!("turn ended with status {other}"));
                let suffix = if recoverable { " (recoverable)" } else { "" };
                self.append_error(format!("Turn failed: {detail}{suffix}"));
            }
        }
        self.scroll_from_bottom = 0;
        self.focused_entry = None;
        self.notice = None;
        let mut effects = Vec::new();
        if let Some(next) = self.queued.pop_front() {
            if self.queue_edit == Some(0) {
                self.queue_edit = None;
            }
            self.set_notice(format!(
                "Sending queued message ({} left)",
                self.queued.len()
            ));
            self.sync_queue_state();
            effects.extend(self.submit_prompt(next));
            effects.extend(self.save_state_effects());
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
                        page: 0,
                        telling: false,
                        instruction: String::new(),
                        tell_in_flight: false,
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
                        stage: if prompt.save_login {
                            ValueStage::SaveLoginIdentifier
                        } else {
                            ValueStage::Single
                        },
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
                Ok(value) => {
                    self.clarify_lock_supported = value
                        .get("canonical_clarify_batch")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    Vec::new()
                }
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
                Ok(value) => self.apply_session_list(&value, false, false, false),
                Err(error) => {
                    self.append_error(format!("failed to list sessions: {error}"));
                    Vec::new()
                }
            },
            RequestTag::ListSessionsIncludeArchived => match result {
                Ok(value) => self.apply_session_list(&value, true, false, true),
                Err(error) => {
                    self.append_error(format!("failed to list sessions: {error}"));
                    Vec::new()
                }
            },
            RequestTag::ListSessionsHidden { include_archived } => match result {
                Ok(value) => self.apply_session_list(&value, include_archived, true, true),
                Err(error) => {
                    self.append_error(format!("failed to list sessions: {error}"));
                    Vec::new()
                }
            },
            RequestTag::ActiveSessions { .. } => {
                if let Ok(value) = result {
                    let live = parse_active_sessions(&value);
                    self.active_sessions = live.clone();
                    if let Some(picker) = self.overlay.as_mut() {
                        Self::merge_live_rows(&mut picker.rows, &live);
                        let visible = picker.visible_indices().len();
                        picker.selected = picker.selected.min(visible.saturating_sub(1));
                    }
                }
                Vec::new()
            }
            RequestTag::Title { session_id, title } => match result {
                Ok(value) => {
                    let next = value
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .or(title);
                    if self.session_id.as_deref() == Some(session_id.as_str()) {
                        self.session_info.title = next.clone().unwrap_or_default();
                    }
                    if let Some(picker) = self.overlay.as_mut()
                        && let Some(next) = next.as_deref()
                        && let Some(row) = picker.rows.iter_mut().find(|row| row.id == session_id)
                    {
                        row.title = next.to_owned();
                    }
                    let notice = match next {
                        Some(title) => format!("Session title set to {title}."),
                        None => "Current session has no title.".to_owned(),
                    };
                    self.append_system(notice.clone());
                    self.set_notice(notice);
                    Vec::new()
                }
                Err(error) => {
                    self.append_error(format!("/title failed: {error}"));
                    self.set_notice("Title change failed");
                    Vec::new()
                }
            },
            RequestTag::Undo { session_id } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        let removed = value.get("removed").and_then(Value::as_u64).unwrap_or(0);
                        if removed == 0 {
                            self.append_system("Nothing to undo.");
                            self.set_notice("Nothing to undo");
                            return Vec::new();
                        }
                        let prefill = value
                            .get("prefill")
                            .and_then(Value::as_str)
                            .filter(|text| !text.trim().is_empty())
                            .map(str::to_owned)
                            .or_else(|| {
                                self.transcript
                                    .iter()
                                    .rev()
                                    .find(|entry| entry.role == Role::User)
                                    .map(|entry| entry.text.clone())
                            });
                        self.trim_last_exchange();
                        if let Some(prefill) = prefill {
                            self.set_input(prefill);
                        }
                        let notice = format!(
                            "↶ Undid 1 turn ({removed} message(s)). Edit and resubmit, or send a new message."
                        );
                        self.append_system(notice.clone());
                        if let Some(hint) = value
                            .get("undo_hint")
                            .and_then(|hint| hint.get("text"))
                            .and_then(Value::as_str)
                            .filter(|text| !text.trim().is_empty())
                        {
                            self.append_system(hint.to_owned());
                        }
                        self.set_notice(notice);
                        Vec::new()
                    }
                    Err(error) => {
                        self.append_error(format!("/undo failed: {error}"));
                        self.set_notice("/undo not available on this backend");
                        Vec::new()
                    }
                }
            }
            RequestTag::RewindTurns { session_id, turns } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        let removed = value
                            .get("removed")
                            .and_then(Value::as_u64)
                            .or_else(|| value.get("turns_undone").and_then(Value::as_u64))
                            .unwrap_or(0);
                        for _ in 0..turns {
                            self.trim_last_exchange();
                        }
                        let noun = if turns == 1 { "turn" } else { "turns" };
                        let notice = format!("↶ Undid {turns} {noun} ({removed} message(s)).");
                        self.append_system(notice.clone());
                        self.set_notice(notice);
                        Vec::new()
                    }
                    Err(error) => {
                        self.append_error(format!("/undo failed: {error}"));
                        self.set_notice("/undo not available on this backend");
                        Vec::new()
                    }
                }
            }
            RequestTag::Compress {
                session_id,
                focus_topic,
                preview,
                keep_turns,
                here,
            } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                let _ = (focus_topic, keep_turns, here);
                match result {
                    Ok(value) => {
                        let mut lines = Vec::new();
                        if let Some(preview_lines) =
                            value.get("preview_lines").and_then(Value::as_array)
                        {
                            for line in preview_lines.iter().filter_map(Value::as_str) {
                                if !line.trim().is_empty() {
                                    lines.push(line.trim_end().to_owned());
                                }
                            }
                        }
                        if let Some(summary) = value.get("summary")
                            && lines.is_empty()
                        {
                            let headline = summary
                                .get("headline")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .trim();
                            if !headline.is_empty() {
                                let noop = summary
                                    .get("noop")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                lines.push(if noop {
                                    headline.to_owned()
                                } else {
                                    format!("✓ {headline}")
                                });
                            }
                            if let Some(token_line) = summary
                                .get("token_line")
                                .and_then(Value::as_str)
                                .filter(|text| !text.trim().is_empty())
                            {
                                lines.push(format!("  {}", token_line.trim()));
                            }
                            if let Some(note) = summary
                                .get("note")
                                .and_then(Value::as_str)
                                .filter(|text| !text.trim().is_empty())
                            {
                                lines.push(format!("  {}", note.trim()));
                            }
                        }
                        if let Some(messages) = value.get("messages")
                            && let Some(messages) = messages.as_array()
                            && value.get("info").is_some()
                        {
                            let wrapped = json!({ "messages": messages });
                            let history = parse_session_history(&wrapped);
                            let (transcript, reasoning) =
                                transcript_with_reasoning(&history.messages);
                            self.transcript = transcript;
                            self.reasoning_by_entry = reasoning;
                            if let Some(info) = value.get("info") {
                                self.merge_session_info(SessionInfo::from_value(info));
                            }
                        }
                        if let Some(usage) = value.get("usage") {
                            self.usage = Some(UsageSummary::from_value(usage).unwrap_or_default());
                        }
                        let removed = value.get("removed").and_then(Value::as_u64).unwrap_or(0);
                        if lines.is_empty() {
                            if let Some(message) = value
                                .get("message")
                                .or_else(|| value.get("output"))
                                .and_then(Value::as_str)
                                .filter(|text| !text.trim().is_empty())
                            {
                                lines.push(message.trim().to_owned());
                            } else if preview {
                                lines.push(format!(
                                    "Compression preview: {removed} message(s) would be removed."
                                ));
                            } else if removed > 0 {
                                lines.push(format!(
                                    "✓ Compressed {removed} message(s) out of context."
                                ));
                            } else {
                                lines.push("Nothing to compress.".to_owned());
                            }
                        }
                        let text = lines.join("\n");
                        self.append_system(text.clone());
                        self.set_notice(
                            text.lines().next().unwrap_or("Compression done").to_owned(),
                        );
                        Vec::new()
                    }
                    Err(error) => {
                        self.append_error(format!("/compress failed: {error}"));
                        self.set_notice("/compress not available on this backend");
                        Vec::new()
                    }
                }
            }
            RequestTag::BranchSession { session_id, name } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        let child = value
                            .get("session_id")
                            .or_else(|| value.get("branched_session_id"))
                            .and_then(Value::as_str)
                            .filter(|id| !id.trim().is_empty())
                            .map(str::to_owned);
                        let Some(child) = child else {
                            self.append_error("branch failed: response carried no session_id");
                            self.set_notice("Branch failed");
                            return Vec::new();
                        };
                        let title = value
                            .get("title")
                            .and_then(Value::as_str)
                            .filter(|title| !title.trim().is_empty())
                            .unwrap_or(if name.trim().is_empty() {
                                "branch"
                            } else {
                                name.trim()
                            });
                        let count = value
                            .get("message_count")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        self.append_system(format!(
                            "⑂ Branched to {title} ({count} message(s) copied)"
                        ));
                        self.set_notice("Switching to branch…");
                        vec![self.resume_effect(child, false, true)]
                    }
                    Err(error) => {
                        self.append_error(format!("/branch failed: {error}"));
                        self.set_notice("/branch not available on this backend");
                        Vec::new()
                    }
                }
            }
            RequestTag::SetSessionHidden { session_id, hidden } => match result {
                Ok(value) => {
                    let hidden = value
                        .get("hidden")
                        .and_then(Value::as_bool)
                        .unwrap_or(hidden);
                    if let Some(picker) = self.overlay.as_mut() {
                        if let Some(row) = picker.rows.iter_mut().find(|row| row.id == session_id) {
                            row.hidden = hidden;
                            picker.marked.remove(&session_id);
                        }
                        let visible = picker.visible_indices().len();
                        picker.selected = picker.selected.min(visible.saturating_sub(1));
                        picker.status = Some(format!(
                            "{} {}",
                            if hidden { "Hidden" } else { "Unhidden" },
                            short_id(&session_id)
                        ));
                    }
                    if let Some(row) = self
                        .active_sessions
                        .iter_mut()
                        .find(|row| row.id == session_id)
                    {
                        row.hidden = hidden;
                    }
                    self.set_notice(format!(
                        "{} session {}",
                        if hidden { "Hidden" } else { "Unhidden" },
                        short_id(&session_id)
                    ));
                    Vec::new()
                }
                Err(error) => {
                    if let Some(picker) = self.overlay.as_mut() {
                        picker.status = Some(format!("Hidden toggle failed: {error}"));
                    }
                    self.append_error(format!("session.set_hidden failed: {error}"));
                    Vec::new()
                }
            },
            RequestTag::ClosePickerLive { session_id } => match result {
                Ok(value) => {
                    let closed = value
                        .get("closed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if closed && self.session_id.as_deref() == Some(session_id.as_str()) {
                        self.overlay = None;
                        self.active_sessions.retain(|row| row.id != session_id);
                        self.set_notice("Closed current live session; starting a new session…");
                        return self.start_new_session(None);
                    }
                    if let Some(picker) = self.overlay.as_mut() {
                        if closed {
                            picker.rows.retain(|row| row.id != session_id);
                            picker.marked.remove(&session_id);
                        }
                        picker.status = Some(if closed {
                            format!("Closed live session {}", short_id(&session_id))
                        } else {
                            "Session was not live or already closed".to_owned()
                        });
                    }
                    if closed {
                        self.active_sessions.retain(|row| row.id != session_id);
                        self.set_notice(format!("Closed live session {}", short_id(&session_id)));
                        if let Some(messages) = value.get("messages").and_then(Value::as_array) {
                            for message in messages.iter().filter_map(Value::as_str) {
                                self.append_system(message.to_owned());
                            }
                        }
                    }
                    Vec::new()
                }
                Err(error) => {
                    if let Some(picker) = self.overlay.as_mut() {
                        picker.status = Some(format!("Close failed: {error}"));
                    }
                    self.append_error(format!("session.close failed: {error}"));
                    Vec::new()
                }
            },
            RequestTag::RenameSession { session_id, title } => match result {
                Ok(value) => {
                    let title = value
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|title| !title.trim().is_empty())
                        .map(str::to_owned)
                        .unwrap_or(title);
                    if let Some(picker) = self.overlay.as_mut() {
                        if let Some(row) = picker.rows.iter_mut().find(|row| row.id == session_id) {
                            row.title = title.clone();
                        }
                        picker.status = Some(format!("Renamed to {title}"));
                    }
                    if self.session_id.as_deref() == Some(session_id.as_str()) {
                        self.session_info.title = title.clone();
                    }
                    self.set_notice(format!("Renamed session {}", short_id(&session_id)));
                    Vec::new()
                }
                Err(error) => {
                    if let Some(picker) = self.overlay.as_mut() {
                        picker.status = Some(format!("Rename failed: {error}"));
                    }
                    self.append_error(format!("session.title failed: {error}"));
                    Vec::new()
                }
            },
            RequestTag::ArchiveSession {
                session_id,
                archived,
            } => match result {
                Ok(value) => {
                    let archived = value
                        .get("archived")
                        .and_then(Value::as_bool)
                        .unwrap_or(archived);
                    if let Some(picker) = self.overlay.as_mut() {
                        if let Some(row) = picker.rows.iter_mut().find(|row| row.id == session_id) {
                            row.archived = archived;
                        }
                        let visible = picker.visible_indices().len();
                        picker.selected = picker.selected.min(visible.saturating_sub(1));
                        picker.status = Some(format!(
                            "{} {}",
                            if archived { "Archived" } else { "Unarchived" },
                            short_id(&session_id)
                        ));
                    }
                    self.set_notice(format!(
                        "{} session {}",
                        if archived { "Archived" } else { "Unarchived" },
                        short_id(&session_id)
                    ));
                    Vec::new()
                }
                Err(error) => {
                    if let Some(picker) = self.overlay.as_mut() {
                        picker.status = Some(format!("Archive failed: {error}"));
                    }
                    self.append_error(format!("session.archive failed: {error}"));
                    Vec::new()
                }
            },
            RequestTag::DeleteSession { session_id } => match result {
                Ok(_) => {
                    if let Some(picker) = self.overlay.as_mut() {
                        picker.rows.retain(|row| row.id != session_id);
                        picker.marked.remove(&session_id);
                        let visible = picker.visible_indices().len();
                        picker.selected = picker.selected.min(visible.saturating_sub(1));
                        picker.status = Some(format!("Deleted {}", short_id(&session_id)));
                    }
                    self.set_notice(format!("Deleted session {}", short_id(&session_id)));
                    Vec::new()
                }
                Err(error) => {
                    if let Some(picker) = self.overlay.as_mut() {
                        picker.status = Some(format!("Delete failed: {error}"));
                    }
                    self.append_error(format!("session.delete failed: {error}"));
                    Vec::new()
                }
            },
            RequestTag::ExportSessionHistory { session_id, title } => match result {
                Ok(value) => {
                    let history = parse_session_history(&value);
                    let entries = transcript_from_messages(&history.messages);
                    let label = if title.trim().is_empty() {
                        None
                    } else {
                        Some(title.as_str())
                    };
                    let content =
                        markdown_transcript(label, Some(&session_id), None, &entries, None);
                    let path = self.export_path_for(Some(&session_id));
                    self.set_notice(format!(
                        "Exported session {} to {path}",
                        short_id(&session_id)
                    ));
                    self.append_system(format!(
                        "Exported session {} ({} messages) to {path}.",
                        short_id(&session_id),
                        history.messages.len()
                    ));
                    vec![Effect::Local {
                        action: LocalAction::WriteFile { path, content },
                    }]
                }
                Err(error) => {
                    self.append_error(format!("session.history export failed: {error}"));
                    self.set_notice("Session export failed");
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
            RequestTag::Submit {
                session_id,
                text,
                display,
            } => {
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
                        if let Some(display) = display.as_deref() {
                            self.remove_optimistic_user(display);
                        }
                        self.remove_optimistic_user(&text);
                        if error.code == 4009 {
                            self.queued.push_back(text);
                            self.set_notice(format!(
                                "Session busy; queued message ({} queued)",
                                self.queued.len()
                            ));
                            return self.queue_save_effects();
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
                        if value.get("type").and_then(Value::as_str) == Some("alias")
                            && let Some(target) = value
                                .get("target")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|target| !target.is_empty())
                        {
                            let mut parts = command.splitn(2, char::is_whitespace);
                            let original = parts.next().unwrap_or_default();
                            let arg = parts.next().unwrap_or_default().trim();
                            if target
                                .trim_start_matches('/')
                                .eq_ignore_ascii_case(original)
                            {
                                self.append_error(format!("alias loop: /{original} → /{target}"));
                                return Vec::new();
                            }
                            let text = if arg.is_empty() {
                                format!("/{target}")
                            } else {
                                format!("/{target} {arg}")
                            };
                            return self.handle_slash(&text);
                        }
                        self.apply_slash_payload(&value)
                    }
                    Err(error) if should_fallback_to_dispatch(&error) => {
                        let body = command.trim_start_matches('/');
                        let mut parts = body.splitn(2, char::is_whitespace);
                        let name = parts.next().unwrap_or_default().trim().to_owned();
                        let arg = parts.next().unwrap_or_default().trim().to_owned();
                        if name.is_empty() {
                            self.append_error(format!("/{command} failed: {error}"));
                            self.set_notice(format!("/{command} not available on this backend"));
                            return Vec::new();
                        }
                        let mut params = Map::new();
                        params.insert("name".to_owned(), json!(name));
                        params.insert("arg".to_owned(), json!(arg));
                        if !session_id.is_empty() {
                            params.insert("session_id".to_owned(), json!(session_id));
                        }
                        vec![Effect::Request {
                            tag: RequestTag::CommandDispatch {
                                session_id,
                                name,
                                arg,
                            },
                            method: "command.dispatch".to_owned(),
                            params: Value::Object(params),
                        }]
                    }
                    Err(error) => {
                        self.append_error(format!("/{command} failed: {error}"));
                        self.set_notice(format!("/{command} not available on this backend"));
                        Vec::new()
                    }
                }
            }
            RequestTag::CommandDispatch {
                session_id,
                name,
                arg,
            } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        if value.get("type").and_then(Value::as_str) == Some("alias")
                            && let Some(target) = value
                                .get("target")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|target| !target.is_empty())
                        {
                            if target.trim_start_matches('/').eq_ignore_ascii_case(&name) {
                                self.append_error(format!("alias loop: /{name} → /{target}"));
                                return Vec::new();
                            }
                            let text = if arg.trim().is_empty() {
                                format!("/{target}")
                            } else {
                                format!("/{target} {}", arg.trim())
                            };
                            return self.handle_slash(&text);
                        }
                        self.apply_slash_payload(&value)
                    }
                    Err(error) => {
                        self.append_error(format!("/{name} failed: {error}"));
                        self.set_notice(format!("/{name} not available on this backend"));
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
                            return self.queue_save_effects();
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
                            self.sync_queue_state();
                        } else {
                            self.set_notice("Steer failed");
                        }
                        self.append_error(format!("session.steer failed: {error}"));
                        if requeue_on_reject {
                            return self.save_state_effects();
                        }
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
            RequestTag::ApprovalTell {
                session_id,
                prompt_id,
                text,
            } => {
                let Some(index) = self
                    .prompts
                    .iter()
                    .position(|prompt| prompt.id == prompt_id)
                else {
                    return Vec::new();
                };
                let removed = self.prompts.remove(index);
                self.record_approval_decision(&removed, "deny");
                let _ = &session_id;
                let mut effects = Vec::new();
                match result {
                    Ok(value) => {
                        let status = value
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("queued");
                        if matches!(status, "queued" | "redirected" | "steered") {
                            self.append_system(format!(
                                "Steer {}: {}",
                                if status == "queued" { "queued" } else { "sent" },
                                truncate_chars(&text, 80)
                            ));
                            self.set_notice("Steer sent; approval denied");
                        } else {
                            self.queued.push_back(text.clone());
                            self.append_system(
                                "Steer rejected; instruction kept in queue. Approval denied.",
                            );
                            self.set_notice(format!(
                                "Queued instruction ({} queued); approval denied",
                                self.queued.len()
                            ));
                            effects.extend(self.queue_save_effects());
                        }
                    }
                    Err(error) => {
                        self.queued.push_back(text.clone());
                        self.append_error(format!("session.steer failed: {error}"));
                        self.append_system(
                            "Steer failed; instruction kept in queue. Approval denied.",
                        );
                        self.set_notice(format!(
                            "Queued instruction ({} queued); approval denied",
                            self.queued.len()
                        ));
                        effects.extend(self.queue_save_effects());
                    }
                }
                effects.push(Effect::Respond {
                    id: prompt_id,
                    result: json!({"choice": "deny"}),
                });
                effects
            }
            RequestTag::ClarifyLock {
                prompt_id,
                question_id,
                answer,
            } => {
                let Some(index) = self
                    .prompts
                    .iter()
                    .position(|prompt| prompt.id == prompt_id)
                else {
                    return Vec::new();
                };
                if let PromptKind::Clarify(clarify) = &mut self.prompts[index].kind {
                    clarify.lock_in_flight = false;
                }
                let _ = (&question_id, &answer);
                match result {
                    Ok(value) => {
                        let status = value
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if status == "expired" {
                            let removed = self.prompts.remove(index);
                            if let PromptKind::Clarify(clarify) = &removed.kind {
                                let text =
                                    clarify.prompt.abandoned_text(&clarify.answers, "expired");
                                self.append_system(text);
                            }
                            self.set_notice("Clarify request expired");
                            return Vec::new();
                        }
                        let remaining = value
                            .get("remaining")
                            .and_then(Value::as_array)
                            .map_or(0, Vec::len);
                        if remaining == 0 {
                            let removed = self.prompts.remove(index);
                            if let PromptKind::Clarify(clarify) = &removed.kind {
                                let text = clarify.prompt.settled_text(&clarify.answers);
                                self.append_system(text);
                            }
                            self.set_notice("Clarify submitted");
                        } else {
                            self.set_notice(format!("Clarify saved · {remaining} remaining"));
                        }
                        Vec::new()
                    }
                    Err(error) if error.code == -32601 => {
                        self.clarify_lock_supported = false;
                        let removed = self.prompts.remove(index);
                        let result = match &removed.kind {
                            PromptKind::Clarify(clarify) => clarify.submitted_value(),
                            _ => json!({"answers": {}, "outcome": "cancelled"}),
                        };
                        self.notice = None;
                        vec![Effect::Respond {
                            id: removed.id,
                            result,
                        }]
                    }
                    Err(error) => {
                        self.append_error(format!("clarify.lock failed: {error}"));
                        self.set_notice("Clarify answer not saved");
                        Vec::new()
                    }
                }
            }
            RequestTag::Catalog { session_id } => match result {
                Ok(value) => {
                    if session_id
                        .as_deref()
                        .is_some_and(|session_id| self.session_id.as_deref() != Some(session_id))
                    {
                        return Vec::new();
                    }
                    let catalog = SlashCatalog::from_value(&value);
                    if !catalog.warning.trim().is_empty() {
                        self.set_notice(format!(
                            "Catalog: {}",
                            truncate_chars(catalog.warning.trim(), 120)
                        ));
                    }
                    self.slash_catalog = Some(catalog);
                    Vec::new()
                }
                Err(_) => Vec::new(),
            },
            RequestTag::CompleteSlash {
                input,
                replace_from,
                skills_only,
            } => {
                if self.input != input {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        let parsed = parse_completion_result(&value);
                        let mut items = parsed.items;
                        if skills_only {
                            items.retain(|item| item.is_skill());
                        }
                        items.truncate(30);
                        self.completions = items;
                        self.completion_replace_from = if skills_only {
                            replace_from
                        } else {
                            parsed
                                .replace_from
                                .map(|chars| byte_offset_for_char_index(&input, chars))
                                .unwrap_or(replace_from)
                        };
                        self.palette_selected = 0;
                        Vec::new()
                    }
                    Err(_) => {
                        self.completions.clear();
                        Vec::new()
                    }
                }
            }
            RequestTag::CompletePath {
                input,
                replace_from,
            } => {
                if self.input != input {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        let parsed = parse_completion_result(&value);
                        self.completions = parsed.items;
                        self.completions.truncate(30);
                        self.completion_replace_from = replace_from;
                        self.palette_selected = 0;
                        Vec::new()
                    }
                    Err(_) => {
                        self.completions.clear();
                        Vec::new()
                    }
                }
            }
            RequestTag::ConfigGetReasoning => match result {
                Ok(value) => {
                    if let Some(full) = value
                        .get("reasoning_full")
                        .or_else(|| value.get("full"))
                        .and_then(Value::as_bool)
                    {
                        self.reasoning_full = full;
                    }
                    Vec::new()
                }
                Err(_) => Vec::new(),
            },
            RequestTag::ConfigSetReasoning { value } => match result {
                Ok(_) => {
                    if value == "full" {
                        self.reasoning_full = true;
                    } else if value == "clamp" {
                        self.reasoning_full = false;
                    }
                    let label = if matches!(value.as_str(), "full" | "clamp") {
                        "detail"
                    } else {
                        "display"
                    };
                    let notice = format!("Reasoning {label}: {value}");
                    self.set_notice(notice.clone());
                    self.append_system(notice);
                    Vec::new()
                }
                Err(error) => {
                    self.append_error(format!("config.set reasoning failed: {error}"));
                    self.set_notice("Reasoning update failed");
                    Vec::new()
                }
            },
            RequestTag::ConfigGetTheme => match result {
                Ok(value) => {
                    self.theme_sync_available = true;
                    let value_word = value
                        .get("value")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| "auto".to_owned());
                    let configured = value
                        .get("configured")
                        .and_then(Value::as_bool)
                        .unwrap_or_else(|| {
                            matches!(
                                value_word.trim().to_ascii_lowercase().as_str(),
                                "light" | "dark"
                            )
                        });
                    if configured
                        && !self.theme_env_pinned
                        && let Some(name) = ThemeName::parse(&value_word)
                    {
                        self.set_theme_name(name);
                        self.persisted_state.set_theme(name);
                        return self.save_state_effects();
                    }
                    Vec::new()
                }
                Err(_) => Vec::new(),
            },
            RequestTag::ConfigSetTheme { theme } => match result {
                Ok(_) => {
                    self.set_notice(format!("Theme synced: {theme}"));
                    Vec::new()
                }
                Err(error) => {
                    self.append_system(format!("Theme config sync failed: {error}"));
                    Vec::new()
                }
            },
            RequestTag::ConfigGetSkin => match result {
                Ok(value) => {
                    let skin = value
                        .get("value")
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                        .unwrap_or("default")
                        .to_owned();
                    self.skin_name = Some(skin.clone());
                    if let Some(payload) = value.get("skin") {
                        self.apply_skin_value(payload);
                    }
                    let notice = format!("Skin: {skin}");
                    self.append_system(notice.clone());
                    self.set_notice(notice);
                    Vec::new()
                }
                Err(error) => {
                    self.append_error(format!("config.get skin failed: {error}"));
                    self.set_notice("Skin lookup failed");
                    Vec::new()
                }
            },
            RequestTag::ConfigSetSkin { skin } => match result {
                Ok(value) => {
                    let next = value
                        .get("value")
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                        .map(str::to_owned)
                        .unwrap_or(skin);
                    self.skin_name = Some(next.clone());
                    if let Some(payload) = value.get("skin") {
                        self.apply_skin_value(payload);
                    }
                    let notice = format!("Skin → {next}");
                    self.append_system(notice.clone());
                    self.set_notice(notice);
                    Vec::new()
                }
                Err(error) => {
                    self.append_error(format!("config.set skin failed: {error}"));
                    self.set_notice("Skin switch failed");
                    Vec::new()
                }
            },
            RequestTag::ConfigGetPersonality => match result {
                Ok(value) => {
                    let personality = value
                        .get("value")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .unwrap_or("none")
                        .to_owned();
                    let notice = format!("Personality: {personality}");
                    self.append_system(notice.clone());
                    self.set_notice(notice);
                    Vec::new()
                }
                Err(error) => {
                    self.append_error(format!("config.get personality failed: {error}"));
                    self.set_notice("Personality lookup failed");
                    Vec::new()
                }
            },
            RequestTag::ConfigSetPersonality { name } => match result {
                Ok(value) => {
                    let next = value
                        .get("value")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .unwrap_or(if name.trim().is_empty() {
                            "none"
                        } else {
                            name.trim()
                        })
                        .to_owned();
                    let notice = format!("Personality set to {next}.");
                    self.append_system(notice.clone());
                    self.set_notice(format!("Personality: {next}"));
                    Vec::new()
                }
                Err(error) => {
                    self.append_error(format!("config.set personality failed: {error}"));
                    self.set_notice("Personality change failed");
                    Vec::new()
                }
            },
            RequestTag::AutoResumeConfig => match result {
                Ok(value) if value.get("value").and_then(Value::as_bool).unwrap_or(false) => {
                    vec![self.most_recent_effect(true)]
                }
                _ => vec![self.create_session_effect(false)],
            },
            RequestTag::MostRecent { startup } => {
                let target = result
                    .as_ref()
                    .ok()
                    .and_then(|value| value.get("session_id").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|session_id| !session_id.is_empty())
                    .map(str::to_owned);
                if let Some(target) = target {
                    self.set_notice(format!(
                        "Resuming most recent session {}…",
                        short_id(&target)
                    ));
                    vec![self.resume_effect(target, false, true)]
                } else if startup {
                    vec![self.create_session_effect(false)]
                } else {
                    match result {
                        Ok(_) => {
                            self.append_system("No recent session to resume.");
                            self.set_notice("No recent session");
                        }
                        Err(error) => {
                            self.append_error(format!("session.most_recent failed: {error}"));
                            self.set_notice("Recent session lookup failed");
                        }
                    }
                    Vec::new()
                }
            }
            RequestTag::ControlRead { session_id } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                if let Ok(value) = result {
                    self.control = Some(parse_control_snapshot(&value));
                }
                Vec::new()
            }
            RequestTag::SubagentList { session_id } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                if let Ok(value) = result {
                    self.subagents = parse_subagent_list(&value);
                    if let Some(PanelState::Agents(panel)) = self.panel.as_mut() {
                        let len = self.subagents.len();
                        panel.selected = panel.selected.min(len.saturating_sub(1));
                    }
                } else if let Err(error) = result
                    && let Some(PanelState::Agents(panel)) = self.panel.as_mut()
                {
                    panel.status = Some(format!("Roster refresh failed: {error}"));
                }
                Vec::new()
            }
            RequestTag::SubagentTail {
                session_id,
                subagent_id,
            } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                let tail = match result {
                    Ok(value) => {
                        let parsed = parse_subagent_tail(&value);
                        SubagentTailView {
                            subagent_id: if parsed.subagent_id.is_empty() {
                                subagent_id
                            } else {
                                parsed.subagent_id
                            },
                            available: parsed.available,
                            text: parsed.text,
                            truncated: parsed.truncated,
                            loading: false,
                            scroll: 0,
                        }
                    }
                    Err(error) => SubagentTailView {
                        subagent_id,
                        available: false,
                        text: format!("Transcript unavailable: {error}"),
                        truncated: false,
                        loading: false,
                        scroll: 0,
                    },
                };
                if let Some(PanelState::Agents(panel)) = self.panel.as_mut()
                    && panel
                        .tail
                        .as_ref()
                        .is_none_or(|current| current.subagent_id == tail.subagent_id)
                {
                    panel.tail = Some(tail);
                }
                Vec::new()
            }
            RequestTag::SubagentSteer {
                session_id,
                subagent_id,
                text,
            } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                let mut effects = Vec::new();
                let mut refresh = false;
                match result {
                    Ok(value) => {
                        let status = value
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("rejected");
                        let accepted = status == "queued";
                        if accepted {
                            self.append_system(format!(
                                "Steer queued for agent {}: {}",
                                short_agent_id_label(&subagent_id, &self.subagents),
                                truncate_chars(&text, 80)
                            ));
                            self.set_notice(format!(
                                "Steer queued for {}",
                                short_agent_id_label(&subagent_id, &self.subagents)
                            ));
                        } else {
                            self.set_notice("Subagent is not accepting steering");
                        }
                        if let Some(PanelState::Agents(panel)) = self.panel.as_mut() {
                            if let Some(editor) = panel.steer.as_mut() {
                                editor.in_flight = false;
                                if accepted {
                                    panel.steer = None;
                                }
                            }
                            panel.status = Some(if accepted {
                                format!("Steer queued for {subagent_id}")
                            } else {
                                "Agent rejected the steer (not accepting)".to_owned()
                            });
                        }
                        refresh = accepted;
                    }
                    Err(error) => {
                        self.append_error(format!("subagent.steer failed: {error}"));
                        self.set_notice("Subagent steer failed");
                        if let Some(PanelState::Agents(panel)) = self.panel.as_mut() {
                            if let Some(editor) = panel.steer.as_mut() {
                                editor.in_flight = false;
                            }
                            panel.status = Some(format!("Steer failed: {error}"));
                        }
                    }
                }
                if refresh {
                    effects.push(Self::subagent_list_effect(&session_id));
                }
                effects
            }
            RequestTag::SubagentInterrupt {
                session_id,
                subagent_id,
            } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                match result {
                    Ok(value) => {
                        let found = value.get("found").and_then(Value::as_bool).unwrap_or(false);
                        let label = short_agent_id_label(&subagent_id, &self.subagents);
                        let message = if found {
                            format!("Interrupted agent {label}")
                        } else {
                            format!("Agent {label} not found or already finished")
                        };
                        self.set_notice(message.clone());
                        if let Some(PanelState::Agents(panel)) = self.panel.as_mut() {
                            panel.status = Some(message);
                        }
                    }
                    Err(error) => {
                        self.append_error(format!("subagent.interrupt failed: {error}"));
                        self.set_notice("Subagent interrupt failed");
                        if let Some(PanelState::Agents(panel)) = self.panel.as_mut() {
                            panel.status = Some(format!("Interrupt failed: {error}"));
                        }
                    }
                }
                vec![Self::subagent_list_effect(&session_id)]
            }
            RequestTag::SessionStats { session_id } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return Vec::new();
                }
                if let Ok(value) = result {
                    if let Some(usage) = parse_context_usage(&value) {
                        self.merge_context(usage);
                    }
                    if let Some(update) = parse_prompt_cache_update(&value) {
                        self.prompt_cache_warm_until = update;
                    }
                }
                Vec::new()
            }
            RequestTag::BatteryPoll => {
                if let Ok(value) = result {
                    self.battery = parse_battery_info(&value);
                }
                Vec::new()
            }
            RequestTag::BatteryStatus { enabled } => {
                let state = if enabled { "on" } else { "off" };
                let message = match result {
                    Ok(value) => match parse_battery_info(&value)
                        .filter(|info| info.available && info.percent.is_some())
                    {
                        Some(info) => {
                            let icon = if info.plugged == Some(true) {
                                "⚡"
                            } else {
                                "🔋"
                            };
                            format!(
                                "battery indicator {state} — currently {icon} {}%",
                                info.percent.unwrap_or(0)
                            )
                        }
                        None => format!(
                            "battery indicator {state} — no battery detected on this machine"
                        ),
                    },
                    Err(_) => format!("battery indicator {state}"),
                };
                self.set_notice(message.clone());
                self.append_system(message);
                Vec::new()
            }
            RequestTag::ConfigGetIndicator => {
                let style = result
                    .as_ref()
                    .ok()
                    .and_then(|value| value.get("value").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|value| IndicatorStyle::parse(value).is_some())
                    .map(|value| IndicatorStyle::parse(value).unwrap_or_default())
                    .unwrap_or(self.indicator_style);
                self.indicator_style = style;
                self.persisted_state.set_indicator(style.label());
                let notice = format!("indicator: {}", style.label());
                self.set_notice(notice.clone());
                self.append_system(notice);
                self.save_state_effects()
            }
            RequestTag::ConfigSetIndicator { .. } | RequestTag::ConfigSetBattery { .. } => {
                Vec::new()
            }
            RequestTag::SessionExport {
                session_id,
                format,
                redact: _,
                filename,
            } => match result {
                Ok(value) => {
                    let Some(content) = value.get("content").and_then(Value::as_str) else {
                        self.append_error("failed to save: export returned no content");
                        self.set_notice("failed to save");
                        return Vec::new();
                    };
                    let payload_filename = value
                        .get("filename")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let cwd = if !self.session_info.cwd.trim().is_empty() {
                        self.session_info.cwd.trim().to_owned()
                    } else {
                        self.initial_cwd.clone().unwrap_or_default()
                    };
                    let path = crate::save::resolve_save_destination(
                        payload_filename,
                        &format,
                        filename.as_deref(),
                        &cwd,
                        self.state_dir.as_deref(),
                        |key| std::env::var(key).ok(),
                    )
                    .to_string_lossy()
                    .into_owned();
                    let notice = format!("conversation saved to: {path}");
                    self.set_notice(notice.clone());
                    self.append_system(notice);
                    let _ = session_id;
                    vec![Effect::Local {
                        action: LocalAction::WriteSaveFile {
                            path,
                            content: content.to_owned(),
                        },
                    }]
                }
                Err(error) => {
                    self.append_error(format!("failed to save: {error}"));
                    self.set_notice("failed to save");
                    Vec::new()
                }
            },
            RequestTag::McpInteractivePoll => {
                self.mcp_poll_in_flight = false;
                match result {
                    Ok(value) => {
                        self.sync_mcp_interactive_prompts(&value);
                    }
                    Err(error) => {
                        if error.code == -32601 {
                            self.mcp_poll_supported = false;
                        }
                    }
                }
                Vec::new()
            }
            RequestTag::McpInteractiveRespond { id, result: _ } => {
                match result {
                    Ok(_) => {
                        self.remove_mcp_interactive_prompt(&id);
                        if self.notice.as_deref() == Some("MCP request waiting") {
                            self.notice = None;
                        }
                    }
                    Err(error) => {
                        self.set_notice(format!("MCP request failed: {error}"));
                    }
                }
                Vec::new()
            }
            RequestTag::McpInteractiveCancel { id } => {
                if let Err(error) = result {
                    self.set_notice(format!("MCP cancel failed: {error}"));
                }
                self.remove_mcp_interactive_prompt(&id);
                Vec::new()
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
        self.refresh_git_branch();
        if self.session_info.title.is_empty() {
            // Keep whatever title came back; `/new [title]` is reflected by the
            // gateway when it assigns one, otherwise the footer falls back to id.
        }
        let (transcript, reasoning) = transcript_with_reasoning(&created.messages);
        self.transcript = transcript;
        self.reasoning_by_entry = reasoning;
        self.streaming = None;
        self.running = false;
        self.turn_outcome = None;
        self.last_seq = 0;
        self.usage = None;
        self.queued.clear();
        self.focused_entry = None;
        let restored = self.restore_queue_for(&created.session_id);
        self.overlay = None;
        self.panel = None;
        self.recovery_attempts.clear();
        self.control = None;
        self.subagents.clear();
        self.approval_history.clear();
        self.todos = created.todo_state;
        self.context = None;
        self.activity.clear();
        self.queue_edit = None;
        self.paste_span = None;
        self.paste_tokens.clear();
        self.turn_started_ms = None;
        self.last_turn_ended_ms = None;
        self.prompt_cache_warm_until = None;
        self.last_agent_poll_ms = Some(self.now_ms);
        self.last_stats_poll_ms = Some(self.now_ms);
        if announce {
            self.append_system(format!("Started session {}", short_id(&created.session_id)));
        }
        if restored > 0 {
            self.set_notice(format!(
                "Session ready · restored {restored} queued message{}",
                if restored == 1 { "" } else { "s" }
            ));
        } else {
            self.set_notice("Session ready");
        }
        let mut effects = vec![
            self.catalog_effect(Some(&created.session_id)),
            Self::control_read_effect(&created.session_id),
            Self::subagent_list_effect(&created.session_id),
            Self::session_stats_effect(&created.session_id),
        ];
        effects.extend(self.save_state_effects());
        effects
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
            effects.push(self.catalog_effect(Some(&sid)));
            effects.push(Self::control_read_effect(&sid));
            effects.push(Self::subagent_list_effect(&sid));
            effects.push(Self::session_stats_effect(&sid));
            return effects;
        }
        let sid = snapshot.session_id.clone();
        let was_running = snapshot.running;
        self.session_id = Some(sid.clone());
        self.recovery_target = Some(sid.clone());
        self.merge_session_info(snapshot.info);
        let (transcript, reasoning) = transcript_with_reasoning(&snapshot.messages);
        self.transcript = transcript;
        self.reasoning_by_entry = reasoning;
        self.streaming = None;
        self.running = was_running;
        self.turn_outcome = None;
        self.last_seq = 0;
        self.recovery_attempts.clear();
        self.focused_entry = None;
        self.control = None;
        self.subagents.clear();
        self.approval_history.clear();
        self.todos = snapshot.todo_state;
        self.context = None;
        self.activity.clear();
        self.queue_edit = None;
        self.paste_span = None;
        self.paste_tokens.clear();
        self.turn_started_ms = None;
        self.last_turn_ended_ms = None;
        self.prompt_cache_warm_until = None;
        self.last_agent_poll_ms = Some(self.now_ms);
        self.last_stats_poll_ms = Some(self.now_ms);
        let restored = self.restore_queue_for(&sid);
        if announce {
            let title = self
                .session_title()
                .map(|title| format!(" · {title}"))
                .unwrap_or_default();
            self.append_system(format!("Resumed session {}{}", short_id(&sid), title));
        }
        if restored > 0 {
            self.set_notice(format!(
                "Session resumed · restored {restored} queued message{}",
                if restored == 1 { "" } else { "s" }
            ));
        } else {
            self.set_notice("Session resumed");
        }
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
        effects.push(self.catalog_effect(Some(&sid)));
        effects.push(Self::control_read_effect(&sid));
        effects.push(Self::subagent_list_effect(&sid));
        effects.push(Self::session_stats_effect(&sid));
        effects.extend(self.save_state_effects());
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
                self.reasoning_by_entry.clear();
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
        self.submit_prompt_with_display(text, None)
    }

    pub fn submit_prompt_with_display(
        &mut self,
        text: String,
        display: Option<String>,
    ) -> Vec<Effect> {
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
            return self.queue_save_effects();
        }
        let visible = match display.as_deref() {
            Some(text) if !text.trim().is_empty() => text.to_owned(),
            _ => text.clone(),
        };
        self.transcript.push(TranscriptEntry::user(visible));
        self.scroll_from_bottom = 0;
        self.focused_entry = None;
        self.set_notice("Sending prompt…");
        vec![Effect::Request {
            tag: RequestTag::Submit {
                session_id: session_id.clone(),
                text: text.clone(),
                display,
            },
            method: "prompt.submit".to_owned(),
            params: json!({ "session_id": session_id, "text": text }),
        }]
    }

    fn trim_last_exchange(&mut self) {
        let Some(user_index) = self
            .transcript
            .iter()
            .rposition(|entry| entry.role == Role::User)
        else {
            return;
        };
        self.transcript.truncate(user_index);
        self.reasoning_by_entry
            .retain(|index, _| *index < user_index);
        self.scroll_from_bottom = 0;
        self.focused_entry = None;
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
        let effects = self.handle_chat_key(key);
        if self.completion_dirty {
            self.completion_dirty = false;
            let mut effects = effects;
            effects.extend(self.refresh_completion_effects());
            effects
        } else {
            effects
        }
    }

    fn refresh_completion_effects(&mut self) -> Vec<Effect> {
        if self.input == self.completion_input_seen {
            return Vec::new();
        }
        self.completion_input_seen = self.input.clone();
        self.completions.clear();
        self.completion_replace_from = 0;
        self.palette_selected = 0;
        let Some(request) = completion_request_for_input(&self.input) else {
            return Vec::new();
        };
        let session_id = self.session_id.clone();
        let cwd = if !self.session_info.cwd.trim().is_empty() {
            Some(self.session_info.cwd.clone())
        } else {
            self.initial_cwd.clone()
        };
        let params = request.params(session_id.as_deref(), cwd.as_deref());
        let method = request.method().to_owned();
        let input = self.input.clone();
        let tag = match request {
            CompletionRequest::Slash {
                replace_from,
                skills_only,
                ..
            } => RequestTag::CompleteSlash {
                input,
                replace_from,
                skills_only,
            },
            CompletionRequest::Path { replace_from, .. } => RequestTag::CompletePath {
                input,
                replace_from,
            },
        };
        vec![Effect::Request {
            tag,
            method,
            params,
        }]
    }

    fn handle_prompt_key(&mut self, index: usize, key: KeyEvent) -> Vec<Effect> {
        if let PromptKind::McpInteractive(ui) = &self.prompts[index].kind {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let request_id = ui.request.id.clone();
            let accept = ui.accept_result();
            let decline = ui.decline_result();
            let cancel = ui.cancel_result();
            let respond = |id: &str, result: Value| Effect::Request {
                tag: RequestTag::McpInteractiveRespond {
                    id: id.to_owned(),
                    result: result.clone(),
                },
                method: "mcp.interactive.respond".to_owned(),
                params: json!({"id": id, "result": result}),
            };
            let cancel_effect = |id: &str| Effect::Request {
                tag: RequestTag::McpInteractiveCancel { id: id.to_owned() },
                method: "mcp.interactive.cancel".to_owned(),
                params: json!({"id": id}),
            };
            let dismiss = |app: &mut Self| {
                app.prompts.remove(index);
                if app.notice.as_deref() == Some("MCP request waiting") {
                    app.notice = None;
                }
            };
            match key.code {
                KeyCode::Enter | KeyCode::Char('a' | 'A') if !ctrl => {
                    if let Some(result) = accept {
                        dismiss(self);
                        return vec![respond(&request_id, result)];
                    }
                    self.set_notice("This MCP request needs the full surface; decline or cancel");
                    return Vec::new();
                }
                KeyCode::Esc | KeyCode::Char('d' | 'D') if !ctrl => {
                    dismiss(self);
                    return vec![match decline {
                        Some(result) => respond(&request_id, result),
                        None => cancel_effect(&request_id),
                    }];
                }
                KeyCode::Char('c' | 'C') => {
                    dismiss(self);
                    return vec![match cancel {
                        Some(result) => respond(&request_id, result),
                        None => cancel_effect(&request_id),
                    }];
                }
                _ => return Vec::new(),
            }
        }
        if matches!(self.prompts[index].kind, PromptKind::Approval(_)) {
            let action = match &mut self.prompts[index].kind {
                PromptKind::Approval(approval) => approval.handle_key(&key),
                _ => ApprovalAction::None,
            };
            match action {
                ApprovalAction::None => Vec::new(),
                ApprovalAction::Respond(result) => {
                    let choice = result
                        .get("choice")
                        .and_then(Value::as_str)
                        .unwrap_or("deny")
                        .to_owned();
                    let removed = self.prompts.remove(index);
                    self.record_approval_decision(&removed, &choice);
                    self.notice = None;
                    vec![Effect::Respond {
                        id: removed.id,
                        result,
                    }]
                }
                ApprovalAction::Tell(text) => {
                    let session_id = self.prompts[index]
                        .session_id
                        .clone()
                        .or_else(|| self.session_id.clone())
                        .unwrap_or_default();
                    if session_id.is_empty() {
                        let removed = self.prompts.remove(index);
                        self.record_approval_decision(&removed, "deny");
                        return vec![Effect::Respond {
                            id: removed.id,
                            result: json!({"choice": "deny"}),
                        }];
                    }
                    if let PromptKind::Approval(approval) = &mut self.prompts[index].kind {
                        approval.tell_in_flight = true;
                        approval.telling = false;
                        approval.instruction.clear();
                    }
                    self.set_notice("Steering instruction; denial follows…");
                    let prompt_id = self.prompts[index].id.clone();
                    vec![Effect::Request {
                        tag: RequestTag::ApprovalTell {
                            session_id: session_id.clone(),
                            prompt_id,
                            text: text.clone(),
                        },
                        method: "session.steer".to_owned(),
                        params: json!({ "session_id": session_id, "text": text }),
                    }]
                }
            }
        } else if matches!(self.prompts[index].kind, PromptKind::Clarify(_))
            && self.clarify_lock_supported
            && self.prompts[index].id.as_str().is_some()
        {
            let prompt_id = self.prompts[index].id.clone();
            if let PromptKind::Clarify(clarify) = &self.prompts[index].kind
                && clarify.lock_in_flight
            {
                return Vec::new();
            }
            let (result, pending_lock) = match &mut self.prompts[index].kind {
                PromptKind::Clarify(clarify) => {
                    let result = clarify.handle_key(&key);
                    (result, clarify.last_lock.take())
                }
                _ => (None, None),
            };
            let is_cancel = result.as_ref().is_some_and(|value| {
                value.get("outcome").and_then(Value::as_str) == Some("cancelled")
            });
            if is_cancel {
                let removed = self.prompts.remove(index);
                if let PromptKind::Clarify(clarify) = &removed.kind {
                    let text = clarify.prompt.abandoned_text(&clarify.answers, "cancelled");
                    self.append_system(text);
                }
                self.notice = None;
                return vec![Effect::Respond {
                    id: removed.id,
                    result: result.unwrap_or_else(ClarifyUi::cancel_value),
                }];
            }
            if let Some((question_id, answer)) = pending_lock {
                if let PromptKind::Clarify(clarify) = &mut self.prompts[index].kind {
                    clarify.lock_in_flight = true;
                }
                self.set_notice("Saving clarify answer…");
                let params = json!({
                    "request_id": prompt_id,
                    "question_id": question_id,
                    "answer": if answer.trim().is_empty() { Value::Null } else { json!(answer.clone()) },
                });
                return vec![Effect::Request {
                    tag: RequestTag::ClarifyLock {
                        prompt_id,
                        question_id,
                        answer,
                    },
                    method: "clarify.lock".to_owned(),
                    params,
                }];
            }
            if let Some(result) = result {
                let removed = self.prompts.remove(index);
                if let PromptKind::Clarify(clarify) = &removed.kind {
                    if result.get("outcome").and_then(Value::as_str) == Some("cancelled") {
                        let text = clarify.prompt.abandoned_text(&clarify.answers, "cancelled");
                        self.append_system(text);
                    } else {
                        let text = clarify.prompt.settled_text(&clarify.answers);
                        self.append_system(text);
                    }
                }
                self.notice = None;
                return vec![Effect::Respond {
                    id: removed.id,
                    result,
                }];
            }
            Vec::new()
        } else {
            let reply = match &mut self.prompts[index].kind {
                PromptKind::Clarify(clarify) => clarify.handle_key(&key),
                PromptKind::Value(value_prompt) => value_prompt.handle_key(&key),
                PromptKind::Approval(_) | PromptKind::McpInteractive(_) => None,
            };
            match reply {
                Some(result) => {
                    let removed = self.prompts.remove(index);
                    if let PromptKind::Clarify(clarify) = &removed.kind {
                        if result.get("outcome").and_then(Value::as_str) == Some("cancelled") {
                            let text = clarify.prompt.abandoned_text(&clarify.answers, "cancelled");
                            self.append_system(text);
                        } else {
                            let text = clarify.prompt.settled_text(&clarify.answers);
                            self.append_system(text);
                        }
                    }
                    self.notice = None;
                    vec![Effect::Respond {
                        id: removed.id,
                        result,
                    }]
                }
                None => Vec::new(),
            }
        }
    }

    fn record_approval_decision(&mut self, prompt: &PendingPrompt, choice: &str) {
        let PromptKind::Approval(approval) = &prompt.kind else {
            return;
        };
        self.approval_history.push_back(ApprovalDecision {
            command: truncate_chars(&approval.prompt.display_detail(), 120),
            description: approval.prompt.description.clone(),
            choice: choice.to_owned(),
        });
        while self.approval_history.len() > APPROVAL_HISTORY_LIMIT {
            self.approval_history.pop_front();
        }
    }

    fn merge_live_rows(rows: &mut Vec<SessionRow>, live: &[SessionRow]) {
        let live_ids: BTreeSet<String> = live.iter().map(|row| row.id.clone()).collect();
        rows.retain(|row| !row.live && !live_ids.contains(&row.id));
        let mut merged = live.to_vec();
        merged.append(rows);
        *rows = merged;
    }

    fn apply_session_list(
        &mut self,
        value: &Value,
        include_archived: bool,
        include_hidden: bool,
        preserve: bool,
    ) -> Vec<Effect> {
        let mut rows = parse_session_list(value);
        let existing_live: Vec<SessionRow> = self
            .overlay
            .as_ref()
            .map(|picker| picker.rows.iter().filter(|row| row.live).cloned().collect())
            .unwrap_or_default();
        let live_source = if existing_live.is_empty() {
            &self.active_sessions
        } else {
            &existing_live
        };
        if !live_source.is_empty() {
            Self::merge_live_rows(&mut rows, live_source);
        }
        if preserve {
            if let Some(picker) = self.overlay.as_mut() {
                let known: BTreeSet<String> = rows.iter().map(|row| row.id.clone()).collect();
                picker.marked.retain(|id| known.contains(id));
                picker.rows = rows;
                picker.include_archived = include_archived;
                picker.include_hidden = include_hidden;
                let visible = picker.visible_indices().len();
                picker.selected = picker.selected.min(visible.saturating_sub(1));
                picker.status = None;
            } else {
                self.overlay = Some(SessionPickerState {
                    rows,
                    include_archived,
                    include_hidden,
                    ..Default::default()
                });
            }
        } else {
            self.overlay = Some(SessionPickerState {
                rows,
                include_archived,
                include_hidden,
                ..Default::default()
            });
        }
        self.set_notice(
            "Pick a session (Enter resume/switch · / search · r rename · a archive · H hide · h hidden · g group · c close live · d delete · e export · n new · Esc cancel)",
        );
        Vec::new()
    }

    fn handle_picker_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.overlay.is_none() {
            return Vec::new();
        }
        if let Some(picker) = self.overlay.as_mut()
            && let PickerEditor::Rename { input } = &mut picker.editor
        {
            match key.code {
                KeyCode::Esc => {
                    picker.editor = PickerEditor::None;
                    picker.status = None;
                    return Vec::new();
                }
                KeyCode::Backspace => {
                    input.pop();
                    return Vec::new();
                }
                KeyCode::Char(ch) if !ctrl => {
                    input.push(ch);
                    return Vec::new();
                }
                KeyCode::Enter => {
                    let title = input.trim().to_owned();
                    if title.is_empty() {
                        picker.status = Some("Title cannot be empty".to_owned());
                        return Vec::new();
                    }
                    let target = picker.selected_row().map(|row| row.id.clone());
                    picker.editor = PickerEditor::None;
                    if let Some(session_id) = target {
                        picker.status = Some(format!("Renaming {}…", short_id(&session_id)));
                        return vec![Effect::Request {
                            tag: RequestTag::RenameSession {
                                session_id: session_id.clone(),
                                title: title.clone(),
                            },
                            method: "session.title".to_owned(),
                            params: json!({ "session_id": session_id, "title": title }),
                        }];
                    }
                    return Vec::new();
                }
                _ => return Vec::new(),
            }
        }
        if let Some(picker) = self.overlay.as_mut()
            && picker.search_mode
        {
            match key.code {
                KeyCode::Esc => {
                    picker.search_mode = false;
                    picker.query.clear();
                    picker.selected = 0;
                    picker.status = None;
                    return Vec::new();
                }
                KeyCode::Enter => {
                    picker.search_mode = false;
                    picker.selected = 0;
                    return Vec::new();
                }
                KeyCode::Up => {
                    if picker.selected > 0 {
                        picker.selected -= 1;
                    }
                    return Vec::new();
                }
                KeyCode::Down => {
                    let len = picker.visible_indices().len();
                    if picker.selected + 1 < len {
                        picker.selected += 1;
                    }
                    return Vec::new();
                }
                KeyCode::Backspace => {
                    picker.query.pop();
                    picker.selected = 0;
                    return Vec::new();
                }
                KeyCode::Char(ch) if !ctrl => {
                    picker.query.push(ch);
                    picker.selected = 0;
                    return Vec::new();
                }
                _ => return Vec::new(),
            }
        }
        if let Some(picker) = self.overlay.as_mut()
            && picker.confirm_delete
        {
            picker.confirm_delete = false;
            if matches!(key.code, KeyCode::Char('d' | 'D')) {
                let targets = picker.marked_or_selected_rows();
                if targets.is_empty() {
                    picker.status = None;
                    return Vec::new();
                }
                let mut effects = Vec::new();
                for row in &targets {
                    effects.push(Effect::Request {
                        tag: RequestTag::DeleteSession {
                            session_id: row.id.clone(),
                        },
                        method: "session.delete".to_owned(),
                        params: json!({ "session_id": row.id }),
                    });
                }
                picker.marked.clear();
                picker.status = Some(format!(
                    "Deleting {} session{}…",
                    targets.len(),
                    if targets.len() == 1 { "" } else { "s" }
                ));
                return effects;
            }
            return Vec::new();
        }
        if key.code == KeyCode::Esc || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C'))) {
            self.overlay = None;
            self.notice = None;
            return Vec::new();
        }
        let mut start_new = false;
        let mut resume_target: Option<String> = None;
        let mut rename_start = false;
        let mut reload_list = false;
        let mut close_live: Option<String> = None;
        let mut effects: Vec<Effect> = Vec::new();
        {
            let Some(picker) = self.overlay.as_mut() else {
                return Vec::new();
            };
            match key.code {
                KeyCode::Up => {
                    if picker.selected > 0 {
                        picker.selected -= 1;
                    }
                }
                KeyCode::Down => {
                    let len = picker.visible_indices().len();
                    if picker.selected + 1 < len {
                        picker.selected += 1;
                    }
                }
                KeyCode::Home => picker.selected = 0,
                KeyCode::End => {
                    let len = picker.visible_indices().len();
                    picker.selected = len.saturating_sub(1);
                }
                KeyCode::Char('n' | 'N') if !ctrl => start_new = true,
                KeyCode::Char('/') => {
                    picker.search_mode = true;
                    picker.status = None;
                }
                KeyCode::Char(' ') => {
                    if let Some(row) = picker.selected_row() {
                        let id = row.id.clone();
                        if !picker.marked.remove(&id) {
                            picker.marked.insert(id);
                        }
                    }
                }
                KeyCode::Char('a') if ctrl => {
                    let visible: Vec<String> = picker
                        .visible_indices()
                        .into_iter()
                        .filter_map(|index| picker.rows.get(index))
                        .map(|row| row.id.clone())
                        .collect();
                    let all_marked =
                        !visible.is_empty() && visible.iter().all(|id| picker.marked.contains(id));
                    if all_marked {
                        picker.marked.clear();
                        picker.status = Some("Cleared marks".to_owned());
                    } else {
                        picker.marked.extend(visible);
                        picker.status = Some(format!("Marked {} session(s)", picker.marked.len()));
                    }
                }
                KeyCode::Char('r' | 'R') if !ctrl => {
                    rename_start = true;
                }
                KeyCode::Char('h') if !ctrl => {
                    picker.include_hidden = !picker.include_hidden;
                    picker.selected = 0;
                    picker.status = Some(if picker.include_hidden {
                        "Loading hidden sessions…".to_owned()
                    } else {
                        "Hidden sessions hidden".to_owned()
                    });
                    reload_list = true;
                }
                KeyCode::Char('H') if !ctrl => {
                    let targets = picker.marked_or_selected_rows();
                    if targets.is_empty() {
                        picker.status = Some("No session selected".to_owned());
                    } else {
                        let hide = targets.iter().any(|row| !row.hidden);
                        for row in &targets {
                            effects.push(Effect::Request {
                                tag: RequestTag::SetSessionHidden {
                                    session_id: row.id.clone(),
                                    hidden: hide,
                                },
                                method: "session.set_hidden".to_owned(),
                                params: json!({ "session_id": row.id, "hidden": hide }),
                            });
                        }
                        picker.marked.clear();
                        picker.status = Some(format!(
                            "{} {} session{}…",
                            if hide { "Hiding" } else { "Unhiding" },
                            targets.len(),
                            if targets.len() == 1 { "" } else { "s" }
                        ));
                    }
                }
                KeyCode::Char('g') if !ctrl => {
                    picker.group_lineage = !picker.group_lineage;
                    picker.selected = 0;
                    picker.status = Some(if picker.group_lineage {
                        "Lineage grouping on".to_owned()
                    } else {
                        "Lineage grouping off".to_owned()
                    });
                }
                KeyCode::Char('c') if !ctrl => {
                    if let Some(row) = picker.selected_row()
                        && row.live
                    {
                        let id = row.id.clone();
                        picker.status = Some(format!("Closing live session {}…", short_id(&id)));
                        close_live = Some(id);
                    } else {
                        picker.status = Some("Select a live session to close".to_owned());
                    }
                }
                KeyCode::Char('d' | 'D') if ctrl => {
                    if let Some(row) = picker.selected_row()
                        && row.live
                    {
                        let id = row.id.clone();
                        picker.status = Some(format!("Closing live session {}…", short_id(&id)));
                        close_live = Some(id);
                    } else {
                        picker.status = Some("Select a live session to close".to_owned());
                    }
                }
                KeyCode::Char('a' | 'A') if !ctrl => {
                    let targets: Vec<SessionRow> = picker
                        .marked_or_selected_rows()
                        .into_iter()
                        .filter(|row| !row.archived)
                        .collect();
                    if targets.is_empty() {
                        picker.status = Some("No unarchived session selected".to_owned());
                    } else {
                        for row in &targets {
                            effects.push(Effect::Request {
                                tag: RequestTag::ArchiveSession {
                                    session_id: row.id.clone(),
                                    archived: true,
                                },
                                method: "session.archive".to_owned(),
                                params: json!({ "session_id": row.id, "archived": true }),
                            });
                        }
                        picker.marked.clear();
                        picker.status = Some(format!(
                            "Archiving {} session{}…",
                            targets.len(),
                            if targets.len() == 1 { "" } else { "s" }
                        ));
                    }
                }
                KeyCode::Char('u' | 'U') if !ctrl => {
                    let targets: Vec<SessionRow> = picker
                        .marked_or_selected_rows()
                        .into_iter()
                        .filter(|row| row.archived)
                        .collect();
                    if targets.is_empty() {
                        picker.status = Some("No archived session selected".to_owned());
                    } else {
                        for row in &targets {
                            effects.push(Effect::Request {
                                tag: RequestTag::ArchiveSession {
                                    session_id: row.id.clone(),
                                    archived: false,
                                },
                                method: "session.archive".to_owned(),
                                params: json!({ "session_id": row.id, "archived": false }),
                            });
                        }
                        picker.marked.clear();
                        picker.status = Some(format!(
                            "Unarchiving {} session{}…",
                            targets.len(),
                            if targets.len() == 1 { "" } else { "s" }
                        ));
                    }
                }
                KeyCode::Char('o' | 'O') if !ctrl => {
                    picker.include_archived = !picker.include_archived;
                    picker.selected = 0;
                    picker.status = Some(if picker.include_archived {
                        "Loading archived sessions…".to_owned()
                    } else {
                        "Showing active sessions".to_owned()
                    });
                    reload_list = true;
                }
                KeyCode::Char('d' | 'D') if !ctrl => {
                    let targets = picker.marked_or_selected_rows();
                    if targets.is_empty() {
                        picker.status = Some("No session selected".to_owned());
                    } else {
                        picker.confirm_delete = true;
                        picker.status = Some(format!(
                            "Press d again to delete {} session{}",
                            targets.len(),
                            if targets.len() == 1 { "" } else { "s" }
                        ));
                    }
                }
                KeyCode::Char('e' | 'E') if !ctrl => {
                    let targets = picker.marked_or_selected_rows();
                    if targets.is_empty() {
                        picker.status = Some("No session selected".to_owned());
                    } else {
                        for row in &targets {
                            effects.push(Effect::Request {
                                tag: RequestTag::ExportSessionHistory {
                                    session_id: row.id.clone(),
                                    title: row.title.clone(),
                                },
                                method: "session.history".to_owned(),
                                params: json!({ "session_id": row.id }),
                            });
                        }
                        picker.status = Some(format!(
                            "Exporting {} session{}…",
                            targets.len(),
                            if targets.len() == 1 { "" } else { "s" }
                        ));
                    }
                }
                KeyCode::Char(digit @ '1'..='9') => {
                    let index = digit as usize - '1' as usize;
                    let visible = picker.visible_indices();
                    if let Some(row_index) = visible.get(index)
                        && let Some(row) = picker.rows.get(*row_index)
                    {
                        picker.selected = index;
                        resume_target = Some(row.id.clone());
                    }
                }
                KeyCode::Enter => {
                    if let Some(row) = picker.selected_row() {
                        resume_target = Some(row.id.clone());
                    }
                }
                _ => {}
            }
        }
        if start_new {
            self.overlay = None;
            self.notice = None;
            return self.start_new_session(None);
        }
        if rename_start {
            if let Some(picker) = self.overlay.as_mut() {
                let title = picker.selected_row().map(|row| row.title.clone());
                if let Some(title) = title {
                    picker.editor = PickerEditor::Rename { input: title };
                    picker.status = Some("Edit title (Enter save · Esc cancel)".to_owned());
                }
            }
            return Vec::new();
        }
        if let Some(target) = resume_target {
            self.overlay = None;
            self.notice = Some(format!("Resuming {}…", short_id(&target)));
            return vec![self.resume_effect(target, false, true)];
        }
        if let Some(session_id) = close_live {
            return vec![Effect::Request {
                tag: RequestTag::ClosePickerLive {
                    session_id: session_id.clone(),
                },
                method: "session.close".to_owned(),
                params: json!({ "session_id": session_id }),
            }];
        }
        if reload_list {
            let (include_archived, include_hidden) = self
                .overlay
                .as_ref()
                .map(|picker| (picker.include_archived, picker.include_hidden))
                .unwrap_or((false, false));
            effects.extend(self.open_session_list_filtered(include_archived, include_hidden));
            return effects;
        }
        if !effects.is_empty() {
            return effects;
        }
        Vec::new()
    }

    fn handle_panel_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if matches!(self.panel, Some(PanelState::Help)) {
            if key.code == KeyCode::Esc
                || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C')))
                || key.code == KeyCode::Enter
            {
                self.panel = None;
                self.notice = None;
            }
            return Vec::new();
        }
        if matches!(self.panel, Some(PanelState::TranscriptSearch(_))) {
            if key.code == KeyCode::Esc || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C'))) {
                self.panel = None;
                self.notice = None;
                return Vec::new();
            }
            let mut query_changed = false;
            let mut jump: Option<usize> = None;
            if let Some(PanelState::TranscriptSearch(search)) = self.panel.as_mut() {
                match key.code {
                    KeyCode::Up => {
                        if search.selected > 0 {
                            search.selected -= 1;
                        }
                    }
                    KeyCode::Down => {
                        if search.selected + 1 < search.matches.len() {
                            search.selected += 1;
                        }
                    }
                    KeyCode::Home => search.selected = 0,
                    KeyCode::End => {
                        search.selected = search.matches.len().saturating_sub(1);
                    }
                    KeyCode::Backspace => {
                        search.query.pop();
                        search.selected = 0;
                        query_changed = true;
                    }
                    KeyCode::Char(ch) if !ctrl => {
                        search.query.push(ch);
                        search.selected = 0;
                        query_changed = true;
                    }
                    KeyCode::Enter => {
                        jump = search
                            .matches
                            .get(search.selected.min(search.matches.len().saturating_sub(1)))
                            .copied();
                    }
                    _ => {}
                }
            }
            if query_changed {
                let query = match self.panel.as_ref() {
                    Some(PanelState::TranscriptSearch(search)) => search.query.clone(),
                    _ => String::new(),
                };
                let matches =
                    search_transcript_matches(&self.transcript, self.streaming.as_ref(), &query);
                if let Some(PanelState::TranscriptSearch(search)) = self.panel.as_mut() {
                    search.matches = matches;
                }
            }
            if let Some(entry_index) = jump {
                self.panel = None;
                if entry_index < self.transcript.len() {
                    self.focused_entry = Some(entry_index);
                    self.scroll_from_bottom = 0;
                    self.set_notice(format!(
                        "Jumped to entry {}/{}",
                        entry_index + 1,
                        self.transcript.len()
                    ));
                } else if self.streaming.is_some() && entry_index == self.transcript.len() {
                    self.focused_entry = None;
                    self.scroll_from_bottom = 0;
                    self.set_notice("Jumped to live turn");
                } else {
                    self.notice = None;
                }
            }
            return Vec::new();
        }
        if matches!(self.panel, Some(PanelState::Agents(_))) {
            return self.handle_agents_panel_key(key);
        }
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

    fn open_agents_panel(&mut self) -> Vec<Effect> {
        self.panel = Some(PanelState::Agents(AgentsPanelState::default()));
        self.set_notice(
            "Agents (↑/↓ select · Enter/t tail · s steer · x interrupt · X all · r refresh · Esc close)",
        );
        self.session_id
            .clone()
            .map(|session_id| Self::subagent_list_effect(&session_id))
            .into_iter()
            .collect()
    }

    pub fn selected_subagent(&self) -> Option<&SubagentEntry> {
        let Some(PanelState::Agents(panel)) = self.panel.as_ref() else {
            return None;
        };
        self.subagents
            .get(panel.selected.min(self.subagents.len().saturating_sub(1)))
    }

    fn handle_agents_panel_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(session_id) = self.session_id.clone() else {
            if key.code == KeyCode::Esc {
                self.panel = None;
                self.notice = None;
            }
            return Vec::new();
        };
        let Some(PanelState::Agents(panel)) = self.panel.as_mut() else {
            return Vec::new();
        };
        // Steer editor subview.
        if let Some(editor) = panel.steer.as_mut() {
            if editor.in_flight {
                return Vec::new();
            }
            if key.code == KeyCode::Esc || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C'))) {
                let subagent_id = editor.subagent_id.clone();
                panel.steer = None;
                panel.status = Some(format!("Steer cancelled for {subagent_id}"));
                return Vec::new();
            }
            match key.code {
                KeyCode::Enter => {
                    let text = editor.input.trim().to_owned();
                    if text.is_empty() {
                        panel.status = Some("Steer instruction cannot be empty".to_owned());
                        return Vec::new();
                    }
                    editor.in_flight = true;
                    let subagent_id = editor.subagent_id.clone();
                    panel.status = Some(format!("Sending steer to {subagent_id}…"));
                    return vec![Self::subagent_steer_effect(
                        &session_id,
                        &subagent_id,
                        &text,
                    )];
                }
                KeyCode::Backspace => {
                    editor.input.pop();
                }
                KeyCode::Char(ch) if !ctrl => editor.input.push(ch),
                _ => {}
            }
            return Vec::new();
        }
        // Tail viewer subview.
        if let Some(tail) = panel.tail.as_mut() {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => {
                    panel.tail = None;
                    panel.status = None;
                }
                KeyCode::Char('t') if !ctrl => {
                    panel.tail = None;
                    panel.status = None;
                }
                KeyCode::PageUp => {
                    tail.scroll = tail.scroll.saturating_add(8);
                }
                KeyCode::PageDown => {
                    tail.scroll = tail.scroll.saturating_sub(8);
                }
                KeyCode::Home => tail.scroll = usize::MAX / 2,
                KeyCode::End => tail.scroll = 0,
                KeyCode::Char('r' | 'R') if !ctrl => {
                    let subagent_id = tail.subagent_id.clone();
                    tail.loading = true;
                    panel.status = Some(format!("Refreshing transcript for {subagent_id}…"));
                    return vec![Self::subagent_tail_effect(&session_id, &subagent_id)];
                }
                _ => {}
            }
            return Vec::new();
        }
        if key.code == KeyCode::Esc || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C'))) {
            self.panel = None;
            self.notice = None;
            return Vec::new();
        }
        let len = self.subagents.len();
        let mut tail_target: Option<String> = None;
        let mut refresh = false;
        let mut interrupts: Vec<String> = Vec::new();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                panel.selected = panel.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if len > 0 {
                    panel.selected = (panel.selected + 1).min(len - 1);
                }
            }
            KeyCode::Home => panel.selected = 0,
            KeyCode::End => panel.selected = len.saturating_sub(1),
            KeyCode::Char('r' | 'R') if !ctrl => {
                refresh = true;
                panel.status = Some("Refreshing roster…".to_owned());
            }
            KeyCode::Char('t' | 'T') if !ctrl => {
                if let Some(agent) = self
                    .subagents
                    .get(panel.selected.min(len.saturating_sub(1)))
                    .filter(|_| len > 0)
                {
                    tail_target = Some(agent.id.clone());
                } else {
                    panel.status = Some("No subagent selected".to_owned());
                }
            }
            KeyCode::Char('s' | 'S') if !ctrl => {
                if let Some(agent) = self
                    .subagents
                    .get(panel.selected.min(len.saturating_sub(1)))
                    .filter(|_| len > 0)
                {
                    if !agent.is_active() || !agent.accepting_steer {
                        panel.status = Some(format!(
                            "Agent {} is not accepting steering",
                            short_agent_id_label(&agent.id, &self.subagents)
                        ));
                    } else {
                        panel.steer = Some(AgentSteerEditor {
                            subagent_id: agent.id.clone(),
                            input: String::new(),
                            in_flight: false,
                        });
                        panel.status =
                            Some("Type steer instruction (Enter send · Esc cancel)".to_owned());
                    }
                } else {
                    panel.status = Some("No subagent selected".to_owned());
                }
            }
            KeyCode::Char('x') if !ctrl => {
                if let Some(agent) = self
                    .subagents
                    .get(panel.selected.min(len.saturating_sub(1)))
                    .filter(|_| len > 0)
                {
                    interrupts.push(agent.id.clone());
                    panel.status = Some(format!("Interrupting agent {}…", agent.id));
                } else {
                    panel.status = Some("No subagent selected".to_owned());
                }
            }
            KeyCode::Char('X') => {
                interrupts = self
                    .subagents
                    .iter()
                    .filter(|agent| agent.is_active())
                    .map(|agent| agent.id.clone())
                    .collect();
                panel.status = Some(if interrupts.is_empty() {
                    "No active agents to interrupt".to_owned()
                } else {
                    format!("Interrupting {} active agent(s)…", interrupts.len())
                });
            }
            KeyCode::Enter => {
                if let Some(agent) = self
                    .subagents
                    .get(panel.selected.min(len.saturating_sub(1)))
                    .filter(|_| len > 0)
                {
                    tail_target = Some(agent.id.clone());
                } else {
                    panel.status = Some("No subagent selected".to_owned());
                }
            }
            _ => {}
        }
        if refresh {
            return vec![Self::subagent_list_effect(&session_id)];
        }
        if let Some(subagent_id) = tail_target {
            panel.tail = Some(SubagentTailView {
                subagent_id: subagent_id.clone(),
                available: false,
                text: String::new(),
                truncated: false,
                loading: true,
                scroll: 0,
            });
            panel.status = Some(format!("Loading transcript for {subagent_id}…"));
            return vec![Self::subagent_tail_effect(&session_id, &subagent_id)];
        }
        if !interrupts.is_empty() {
            return interrupts
                .iter()
                .map(|id| Self::subagent_interrupt_effect(&session_id, id))
                .collect();
        }
        Vec::new()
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

    fn apply_slash_payload(&mut self, value: &Value) -> Vec<Effect> {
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
                        "↶ Undid one turn — edit and resubmit, or send a new message.".to_owned()
                    });
                self.append_system(notice.clone());
                self.set_notice(notice);
                Vec::new()
            }
            Some("send") | Some("skill") => {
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
                    let display = value
                        .get("display")
                        .and_then(Value::as_str)
                        .filter(|text| !text.trim().is_empty())
                        .map(str::to_owned);
                    self.submit_prompt_with_display(message.to_owned(), display)
                } else {
                    Vec::new()
                }
            }
            Some("notice") => {
                let notice = value
                    .get("notice")
                    .or_else(|| value.get("message"))
                    .or_else(|| value.get("output"))
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or("(no output)");
                self.append_system(notice.to_owned());
                self.set_notice(notice.to_owned());
                Vec::new()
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

    fn print_approval_history(&mut self) {
        if self.approval_history.is_empty() {
            self.append_system("No approval decisions in this session.");
            return;
        }
        let mut lines = vec![format!(
            "Approval decisions ({}):",
            self.approval_history.len()
        )];
        for (index, decision) in self.approval_history.iter().enumerate() {
            let label = crate::protocol::ApprovalPrompt::choice_label(&decision.choice);
            let mut line = format!(
                "  {}. {label} — {}",
                index + 1,
                truncate_chars(&decision.command, 100)
            );
            if !decision.description.trim().is_empty()
                && decision.description.trim() != decision.command.trim()
            {
                line.push_str(" · ");
                line.push_str(&truncate_chars(decision.description.trim(), 60));
            }
            lines.push(line);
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

    fn enqueue_local(&mut self, text: String) -> Vec<Effect> {
        self.queued.push_back(text);
        self.set_notice(format!("Queued message ({} queued)", self.queued.len()));
        self.queue_save_effects()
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
                    Vec::new()
                } else {
                    self.enqueue_local(trimmed.to_owned())
                }
            }
            "add" => {
                if rest.is_empty() {
                    self.append_system("Usage: /queue add <text>");
                    Vec::new()
                } else {
                    let effects = self.enqueue_local(rest.to_owned());
                    self.append_system(format!(
                        "Queued message {}: {}",
                        self.queued.len(),
                        truncate_chars(rest, 80)
                    ));
                    effects
                }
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
                self.queue_save_effects()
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
                self.queue_save_effects()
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
                self.queue_save_effects()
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
                self.queue_save_effects()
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
                let mut effects = self.queue_save_effects();
                effects.push(Effect::Request {
                    tag: RequestTag::Steer {
                        session_id: session_id.clone(),
                        text: text.clone(),
                        requeue_on_reject: true,
                    },
                    method: "session.steer".to_owned(),
                    params: json!({ "session_id": session_id, "text": text }),
                });
                effects
            }
            _ => self.enqueue_local(trimmed.to_owned()),
        }
    }

    /// Text (and role) shown for one transcript-search match. The live
    /// streaming turn is a virtual match at `transcript.len()`.
    pub fn search_match_content(&self, index: usize) -> Option<(Role, String)> {
        if let Some(entry) = self.transcript.get(index) {
            return Some((entry.role, entry_search_haystack(entry)));
        }
        if index == self.transcript.len()
            && let Some(streaming) = self.streaming.as_ref()
        {
            return Some((Role::Assistant, streaming_search_haystack(streaming)));
        }
        None
    }

    fn export_markdown_effect(&mut self, arg: &str) -> Vec<Effect> {
        let content = self.export_markdown();
        let path = if arg.trim().is_empty() {
            self.export_path_for(self.session_id.as_deref())
        } else {
            let raw = arg.trim().trim_matches(['"', '\'']);
            state::expand_path(raw).to_string_lossy().into_owned()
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

    fn handle_statusbar_indicator(&mut self, arg: &str) -> Vec<Effect> {
        let value = arg.trim().to_ascii_lowercase();
        if value.is_empty() {
            self.set_notice("Reading indicator…");
            return vec![Effect::Request {
                tag: RequestTag::ConfigGetIndicator,
                method: "config.get".to_owned(),
                params: json!({ "key": "indicator" }),
            }];
        }
        let Some(style) = IndicatorStyle::parse(&value) else {
            self.append_system(format!(
                "usage: /statusbar indicator [{}]",
                IndicatorStyle::ALL.join("|")
            ));
            return Vec::new();
        };
        self.indicator_style = style;
        self.persisted_state.set_indicator(style.label());
        let notice = format!("indicator → {}", style.label());
        self.set_notice(notice.clone());
        self.append_system(notice);
        let mut effects = self.save_state_effects();
        effects.push(Effect::Request {
            tag: RequestTag::ConfigSetIndicator {
                style: style.label().to_owned(),
            },
            method: "config.set".to_owned(),
            params: json!({ "key": "indicator", "value": style.label() }),
        });
        effects
    }

    fn handle_statusbar_battery(&mut self, arg: &str) -> Vec<Effect> {
        let mode = arg.trim().to_ascii_lowercase();
        if matches!(mode.as_str(), "status" | "show" | "?") {
            self.set_notice("Reading battery…");
            return vec![Effect::Request {
                tag: RequestTag::BatteryStatus {
                    enabled: self.battery_enabled,
                },
                method: "system.battery".to_owned(),
                params: json!({}),
            }];
        }
        let next = if mode.is_empty() || mode == "toggle" {
            Some(!self.battery_enabled)
        } else {
            match mode.as_str() {
                "on" | "true" | "yes" => Some(true),
                "off" | "false" | "no" => Some(false),
                _ => None,
            }
        };
        let Some(next) = next else {
            self.append_system("usage: /statusbar battery [on|off|status]");
            return Vec::new();
        };
        self.battery_enabled = next;
        if !next {
            self.battery = None;
            self.last_battery_poll_ms = None;
        }
        self.persisted_state.set_battery_enabled(next);
        let state = if next { "on" } else { "off" };
        let notice = format!("battery indicator {state}");
        self.set_notice(notice.clone());
        self.append_system(notice);
        let mut effects = self.save_state_effects();
        effects.push(Effect::Request {
            tag: RequestTag::ConfigSetBattery { enabled: next },
            method: "config.set".to_owned(),
            params: json!({ "key": "battery", "value": state }),
        });
        if next {
            self.last_battery_poll_ms = Some(self.now_ms);
            effects.push(Self::battery_poll_effect());
        }
        effects
    }

    fn export_path_for(&self, session_id: Option<&str>) -> String {
        let filename = match session_id {
            Some(id) => format!("hermes-session-{}.md", short_id(id)),
            None => "hermes-transcript.md".to_owned(),
        };
        let cwd = if !self.session_info.cwd.trim().is_empty() {
            self.session_info.cwd.trim()
        } else {
            self.initial_cwd.as_deref().unwrap_or("")
        };
        if cwd.is_empty() {
            filename
        } else {
            std::path::Path::new(cwd)
                .join(filename)
                .to_string_lossy()
                .into_owned()
        }
    }

    pub fn export_markdown(&self) -> String {
        let model = if self.session_info.model.is_empty() {
            None
        } else if self.session_info.provider.is_empty() {
            Some(self.session_info.model.clone())
        } else {
            Some(format!(
                "{} ({})",
                self.session_info.model, self.session_info.provider
            ))
        };
        markdown_transcript(
            self.session_title(),
            self.session_id.as_deref(),
            model.as_deref(),
            &self.transcript,
            self.streaming
                .as_ref()
                .map(|streaming| streaming.text.as_str()),
        )
    }

    fn cycle_queue(&mut self, dir: i32) -> bool {
        let len = self.queued.len();
        if len == 0 {
            return false;
        }
        let index = match self.queue_edit {
            None => {
                if dir > 0 {
                    0
                } else {
                    len - 1
                }
            }
            Some(current) => ((current as i32 + dir + len as i32) % len as i32) as usize,
        };
        self.queue_edit = Some(index);
        self.history_pos = None;
        self.paste_span = None;
        self.paste_tokens.clear();
        self.input = self.queued.get(index).cloned().unwrap_or_default();
        self.cursor = self.input.chars().count();
        self.palette_selected = 0;
        self.completions.clear();
        self.completion_input_seen.clear();
        self.notice = None;
        true
    }

    fn cancel_queue_edit(&mut self) -> bool {
        if self.queue_edit.take().is_some() {
            self.set_input("");
            self.notice = None;
            true
        } else {
            false
        }
    }

    fn remove_queue_edit(&mut self) -> Vec<Effect> {
        let Some(index) = self.queue_edit.take() else {
            return Vec::new();
        };
        let mut effects = Vec::new();
        if index < self.queued.len() {
            if let Some(removed) = self.queued.remove(index) {
                self.append_system(format!(
                    "Removed queued message {}: {}",
                    index + 1,
                    truncate_chars(&removed, 80)
                ));
                self.set_notice(format!("Removed queued message {}", index + 1));
            }
            effects = self.queue_save_effects();
        } else {
            self.set_notice("Queue edit cancelled");
        }
        self.set_input("");
        effects
    }

    fn submit_queue_edit(&mut self) -> Vec<Effect> {
        let Some(index) = self.queue_edit.take() else {
            return Vec::new();
        };
        let text = self.input.trim().to_owned();
        if text.is_empty() {
            self.queue_edit = Some(index);
            self.set_notice("Queued message cannot be empty");
            return Vec::new();
        }
        if index >= self.queued.len() {
            self.set_input(text);
            self.set_notice("Queue changed; message moved to the composer");
            return Vec::new();
        }
        self.queued[index] = text.clone();
        if self.running {
            self.set_input("");
            self.append_system(format!(
                "Edited queued message {}: {}",
                index + 1,
                truncate_chars(&text, 80)
            ));
            self.set_notice(format!("Edited queued message {}", index + 1));
            return self.queue_save_effects();
        }
        self.queued.remove(index);
        let mut effects = self.queue_save_effects();
        self.set_input(text);
        effects.extend(self.submit_input());
        effects
    }

    fn open_editor_effect(&mut self) -> Vec<Effect> {
        self.set_notice("Opening $EDITOR…");
        vec![Effect::Local {
            action: LocalAction::EditText {
                initial: self.input.clone(),
            },
        }]
    }

    /// Apply the result of `LocalAction::EditText`. Matches upstream
    /// `openEditor`: a non-empty edit submits immediately when the draft is
    /// unchanged; if the draft changed while the editor was open, the edited
    /// text is queued locally instead of overwriting it.
    pub fn on_editor_result(
        &mut self,
        initial: &str,
        result: Result<Option<String>, String>,
    ) -> Vec<Effect> {
        match result {
            Ok(None) => {
                self.set_notice("Editor closed without changes");
                Vec::new()
            }
            Err(error) => {
                self.append_error(format!("Editor failed: {error}"));
                self.set_notice("Failed to open editor");
                Vec::new()
            }
            Ok(Some(text)) => {
                let text = text.trim_end().trim().to_owned();
                if text.is_empty() {
                    self.set_notice("Editor returned an empty prompt");
                    return Vec::new();
                }
                if self.input != initial {
                    let effects = self.enqueue_local(text);
                    self.append_system("Draft changed while editing; editor text queued.");
                    return effects;
                }
                self.set_input(text);
                self.submit_input()
            }
        }
    }

    /// Insert pasted text at the cursor. Large multi-line pastes collapse into
    /// a `[[ … ]]` chip; pastes inside an expanded span join that span instead
    /// of nesting another chip.
    pub fn handle_paste_text(&mut self, text: &str) -> Vec<Effect> {
        let cleaned = strip_trailing_paste_newlines(text);
        if !cleaned.chars().any(|ch| ch != '\n') {
            self.set_notice("Clipboard has no usable text");
            return Vec::new();
        }
        let line_count = cleaned.split('\n').count();
        let prev = self.input.clone();
        if inside_span(self.paste_span, self.cursor) || !should_collapse_paste(&cleaned, line_count)
        {
            let (value, cursor) = insert_at_cursor(&self.input, self.cursor, &cleaned, false);
            self.input = value;
            self.cursor = cursor;
            self.after_input_edit(&prev);
            self.set_notice(format!("Pasted {} chars", cleaned.chars().count()));
            return Vec::new();
        }
        let label = paste_token_label(&cleaned, line_count);
        self.paste_tokens.push(PasteToken {
            label: label.clone(),
            text: cleaned.clone(),
        });
        let trimmed = trim_tokens(std::mem::take(&mut self.paste_tokens));
        self.paste_tokens = trimmed;
        let (value, cursor) = insert_at_cursor(&self.input, self.cursor, &label, true);
        self.input = value;
        self.cursor = cursor;
        self.after_input_edit(&prev);
        self.paste_span = None;
        self.set_notice(format!(
            "Pasted {} lines as a chip (Ctrl+P expands)",
            line_count
        ));
        Vec::new()
    }

    /// Apply the result of `LocalAction::ReadClipboard` for `/paste`.
    pub fn on_clipboard_result(&mut self, result: Result<String, String>) -> Vec<Effect> {
        match result {
            Ok(text) => {
                if !crate::clipboard::is_usable_clipboard_text(&text) {
                    self.set_notice("No usable text on clipboard");
                    return Vec::new();
                }
                self.handle_paste_text(&text)
            }
            Err(error) => {
                self.append_error(format!("Clipboard paste failed: {error}"));
                self.set_notice("Clipboard paste failed");
                Vec::new()
            }
        }
    }

    /// Ctrl+P in the composer: collapse an expanded paste span or expand the
    /// chip under the cursor (or the last chip). Returns false when there is
    /// no paste to act on, letting Ctrl+P fall through to the slash palette.
    fn toggle_paste(&mut self) -> bool {
        if let Some(span) = self.paste_span.take() {
            if let Some(collapsed) = collapse_paste_span(&self.input, span, &self.paste_tokens) {
                self.input = collapsed.value;
                self.cursor = collapsed.cursor;
                self.paste_tokens = collapsed.tokens;
                self.paste_span = None;
                self.completion_dirty = true;
                self.on_input_changed();
                self.set_notice("Paste collapsed");
            } else {
                self.set_notice("Paste span kept as plain text");
            }
            return true;
        }
        let Some(ExpandedPaste {
            value,
            cursor,
            span,
            tokens,
        }) = expand_paste_chip(&self.input, self.cursor, &self.paste_tokens)
        else {
            return false;
        };
        self.input = value;
        self.cursor = cursor;
        self.paste_span = Some(span);
        self.paste_tokens = tokens;
        self.completion_dirty = true;
        self.on_input_changed();
        self.set_notice("Paste expanded (Ctrl+P collapses)");
        true
    }

    fn handle_chat_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if key.code == KeyCode::Esc && self.cancel_queue_edit() {
            return Vec::new();
        }
        if ctrl && matches!(key.code, KeyCode::Char('c' | 'C')) {
            return self.handle_ctrl_c();
        }
        if ctrl && matches!(key.code, KeyCode::Char('d' | 'D')) {
            return vec![Effect::Quit];
        }
        if ctrl && matches!(key.code, KeyCode::Char('l' | 'L')) {
            return self.start_new_session(None);
        }
        if ctrl && matches!(key.code, KeyCode::Char('f' | 'F')) {
            return self.search_panel_effect(String::new());
        }
        if ctrl && matches!(key.code, KeyCode::Char('o' | 'O')) {
            return self.open_model_picker();
        }
        if ctrl && matches!(key.code, KeyCode::Char('x' | 'X')) {
            if self.queue_edit.is_some() {
                return self.remove_queue_edit();
            }
            return self.open_session_list(false);
        }
        if (ctrl && matches!(key.code, KeyCode::Char('g' | 'G')))
            || (alt && matches!(key.code, KeyCode::Char('g' | 'G')))
        {
            return self.open_editor_effect();
        }
        if ctrl && matches!(key.code, KeyCode::Char('p' | 'P')) {
            if self.toggle_paste() {
                return Vec::new();
            }
            self.set_input("/");
            return Vec::new();
        }
        if ctrl && matches!(key.code, KeyCode::Char('r' | 'R')) {
            self.agents_dock_collapsed = !self.agents_dock_collapsed;
            self.set_notice(if self.agents_dock_collapsed {
                "Agents dock collapsed"
            } else {
                "Agents dock expanded"
            });
            return Vec::new();
        }
        if ctrl && key.code == KeyCode::Home {
            self.focused_entry = None;
            self.scroll_from_bottom = usize::MAX / 2;
            return Vec::new();
        }
        if ctrl && key.code == KeyCode::End {
            self.focused_entry = None;
            self.scroll_from_bottom = 0;
            return Vec::new();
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
            let prev = self.input.clone();
            let byte = byte_index(&self.input, self.cursor);
            self.input.drain(..byte);
            self.cursor = 0;
            self.after_input_edit(&prev);
            return Vec::new();
        }
        if ctrl && matches!(key.code, KeyCode::Char('k' | 'K')) {
            let prev = self.input.clone();
            let byte = byte_index(&self.input, self.cursor);
            self.input.truncate(byte);
            self.after_input_edit(&prev);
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
                if self.queue_edit.is_some() {
                    return self.submit_queue_edit();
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
                let len = self.palette_rows().len();
                if len > 0 {
                    self.palette_selected = if self.palette_selected == 0 {
                        len - 1
                    } else {
                        self.palette_selected - 1
                    };
                }
                Vec::new()
            }
            KeyCode::Up => {
                if !self.palette_rows().is_empty() {
                    if self.palette_selected > 0 {
                        self.palette_selected -= 1;
                    }
                    Vec::new()
                } else if self.cursor_on_first_line()
                    && !self.queued.is_empty()
                    && self.cycle_queue(1)
                {
                    Vec::new()
                } else {
                    self.history_previous();
                    Vec::new()
                }
            }
            KeyCode::Down => {
                let len = self.palette_rows().len();
                if len > 0 {
                    if self.palette_selected + 1 < len {
                        self.palette_selected += 1;
                    }
                    Vec::new()
                } else if self.cursor_on_last_line()
                    && !self.queued.is_empty()
                    && self.cycle_queue(-1)
                {
                    Vec::new()
                } else {
                    self.history_next();
                    Vec::new()
                }
            }
            KeyCode::PageUp => {
                self.focused_entry = None;
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(10);
                Vec::new()
            }
            KeyCode::PageDown => {
                self.focused_entry = None;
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
        if self.is_command_name_position() {
            let matches = self.palette_matches();
            if matches.is_empty() {
                return false;
            }
            let trimmed = self.input.trim();
            let token = trimmed.trim_start_matches('/').to_ascii_lowercase();
            if token.is_empty() {
                return true;
            }
            return !matches.iter().any(|entry| {
                entry.name.eq_ignore_ascii_case(&token)
                    || entry
                        .aliases
                        .iter()
                        .any(|alias| alias.eq_ignore_ascii_case(&token))
            });
        }
        let Some(item) = self.selected_completion_item() else {
            return false;
        };
        let next = apply_completion(&self.input, self.completion_replace_from, &item.text);
        next != self.input && next.trim_end() != self.input.trim_end()
    }

    fn apply_palette_completion(&mut self) -> Vec<Effect> {
        if self.is_command_name_position() {
            let Some(entry) = self.palette_selected_entry() else {
                return Vec::new();
            };
            let mut text = format!("/{}", entry.name);
            if !entry.args_hint.is_empty() {
                text.push(' ');
            }
            self.set_input(text);
            self.notice = None;
            return Vec::new();
        }
        let Some(item) = self.selected_completion_item() else {
            return Vec::new();
        };
        let next = apply_completion(&self.input, self.completion_replace_from, &item.text);
        self.set_input(next);
        self.notice = None;
        Vec::new()
    }

    fn submit_input(&mut self) -> Vec<Effect> {
        let display = self.input.trim().to_owned();
        if display.is_empty() {
            return Vec::new();
        }
        let text = if self.paste_tokens.is_empty() {
            display.clone()
        } else {
            expand_paste_tokens(&display, &self.paste_tokens)
        };
        if text.is_empty() {
            return Vec::new();
        }
        if self.history.last().is_none_or(|last| last != &display) {
            self.history.push(display);
        }
        self.history_pos = None;
        self.history_draft.clear();
        self.paste_span = None;
        self.paste_tokens.clear();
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
        if command == "reasoning" && !args.is_empty() {
            let word = match args.to_ascii_lowercase().as_str() {
                "show" | "on" => Some("show"),
                "hide" | "off" => Some("hide"),
                "full" | "all" => Some("full"),
                "clamp" | "collapse" | "short" => Some("clamp"),
                _ => None,
            };
            if let Some(word) = word {
                let mut params = json!({ "key": "reasoning", "value": word });
                if let Some(session_id) = self.session_id.as_deref() {
                    params["session_id"] = json!(session_id);
                }
                let label = if matches!(word, "full" | "clamp") {
                    "detail"
                } else {
                    "display"
                };
                self.set_notice(format!("Setting reasoning {label}: {word}…"));
                return vec![Effect::Request {
                    tag: RequestTag::ConfigSetReasoning {
                        value: word.to_owned(),
                    },
                    method: "config.set".to_owned(),
                    params,
                }];
            }
        }
        match command.as_str() {
            "help" => {
                self.append_system(self.help_text());
                Vec::new()
            }
            "keys" | "hotkeys" => self.open_help_panel(),
            "search" | "find" => self.search_panel_effect(args),
            "quit" | "exit" => vec![Effect::Quit],
            "active" | "switcher" => {
                if !args.is_empty() {
                    self.append_system("Usage: /active");
                    return Vec::new();
                }
                self.open_session_list(false)
            }
            "title" => {
                let Some(session_id) = self.session_id.clone() else {
                    self.append_system("No active session yet.");
                    return Vec::new();
                };
                let title = args.trim();
                let title = (!title.is_empty()).then(|| title.to_owned());
                let mut params = json!({ "session_id": session_id });
                if let Some(title) = title.as_deref() {
                    params["title"] = json!(title);
                }
                self.set_notice(if title.is_some() {
                    "Updating session title…"
                } else {
                    "Reading session title…"
                });
                vec![Effect::Request {
                    tag: RequestTag::Title { session_id, title },
                    method: "session.title".to_owned(),
                    params,
                }]
            }
            "undo" => {
                let Some(session_id) = self.session_id.clone() else {
                    self.append_system("No active session yet.");
                    return Vec::new();
                };
                let trimmed = args.trim();
                let turns = if trimmed.is_empty() {
                    1usize
                } else {
                    match trimmed.parse::<usize>() {
                        Ok(value) if value > 0 => value,
                        _ => {
                            self.append_system("Usage: /undo [N]");
                            return Vec::new();
                        }
                    }
                };
                if turns == 1 {
                    self.set_notice("Undoing last turn…");
                    return vec![Effect::Request {
                        tag: RequestTag::Undo {
                            session_id: session_id.clone(),
                        },
                        method: "session.undo".to_owned(),
                        params: json!({ "session_id": session_id }),
                    }];
                }
                self.set_notice(format!("Undoing {turns} turns…"));
                vec![Effect::Request {
                    tag: RequestTag::RewindTurns {
                        session_id: session_id.clone(),
                        turns,
                    },
                    method: "session.mutate".to_owned(),
                    params: json!({
                        "session_id": session_id,
                        "operation": "rewind",
                        "payload": { "turns": turns },
                    }),
                }]
            }
            "backtrack" => {
                let Some(session_id) = self.session_id.clone() else {
                    self.append_system("No active session yet.");
                    return Vec::new();
                };
                let command = if args.is_empty() {
                    "rewind".to_owned()
                } else {
                    format!("rewind {}", args.trim())
                };
                self.set_notice("Backtracking…");
                vec![Effect::Request {
                    tag: RequestTag::SlashExec {
                        session_id: session_id.clone(),
                        command: command.clone(),
                    },
                    method: "slash.exec".to_owned(),
                    params: json!({
                        "session_id": session_id,
                        "command": command,
                    }),
                }]
            }
            "fork" => {
                let Some(session_id) = self.session_id.clone() else {
                    self.append_system("No active session yet.");
                    return Vec::new();
                };
                let name = args.trim().trim_start_matches("--here").trim().to_owned();
                let mut params = json!({ "session_id": session_id });
                if !name.is_empty() {
                    params["name"] = json!(name);
                }
                self.set_notice("Creating branch…");
                vec![Effect::Request {
                    tag: RequestTag::BranchSession { session_id, name },
                    method: "session.branch".to_owned(),
                    params,
                }]
            }
            "skin" => {
                let value = args.trim();
                if value.is_empty() {
                    self.set_notice("Reading skin…");
                    vec![Effect::Request {
                        tag: RequestTag::ConfigGetSkin,
                        method: "config.get".to_owned(),
                        params: json!({ "key": "skin" }),
                    }]
                } else {
                    let skin = value.to_owned();
                    self.set_notice(format!("Switching skin to {skin}…"));
                    vec![Effect::Request {
                        tag: RequestTag::ConfigSetSkin { skin: skin.clone() },
                        method: "config.set".to_owned(),
                        params: json!({ "key": "skin", "value": skin }),
                    }]
                }
            }
            "personality" => {
                let value = args.trim();
                if value.is_empty() {
                    self.set_notice("Reading personality…");
                    return vec![Effect::Request {
                        tag: RequestTag::ConfigGetPersonality,
                        method: "config.get".to_owned(),
                        params: json!({ "key": "personality" }),
                    }];
                }
                let name = value.to_owned();
                let mut params = json!({ "key": "personality", "value": name });
                if let Some(session_id) = self.session_id.as_deref() {
                    params["session_id"] = json!(session_id);
                }
                self.set_notice(format!("Setting personality to {name}…"));
                vec![Effect::Request {
                    tag: RequestTag::ConfigSetPersonality { name: name.clone() },
                    method: "config.set".to_owned(),
                    params,
                }]
            }
            "worktree" => {
                let Some(session_id) = self.session_id.clone() else {
                    self.append_system("No active session yet.");
                    return Vec::new();
                };
                let command = if args.is_empty() {
                    "worktree".to_owned()
                } else {
                    format!("worktree {}", args.trim())
                };
                self.set_notice("Running worktree command…");
                vec![Effect::Request {
                    tag: RequestTag::SlashExec {
                        session_id: session_id.clone(),
                        command: command.clone(),
                    },
                    method: "slash.exec".to_owned(),
                    params: json!({
                        "session_id": session_id,
                        "command": command,
                    }),
                }]
            }
            "compress" if !args.trim().is_empty() => {
                let Some(session_id) = self.session_id.clone() else {
                    self.append_system("No active session yet.");
                    return Vec::new();
                };
                let parsed = parse_compress_request(&args);
                let raw_args = args.trim().to_owned();
                let mut params = Map::new();
                params.insert("session_id".to_owned(), json!(session_id));
                params.insert("focus_topic".to_owned(), json!(raw_args));
                self.set_notice(if parsed.preview {
                    "Previewing compression…"
                } else {
                    "Compressing conversation…"
                });
                vec![Effect::Request {
                    tag: RequestTag::Compress {
                        session_id,
                        focus_topic: parsed.focus_topic,
                        preview: parsed.preview,
                        keep_turns: parsed.keep_turns,
                        here: parsed.here,
                    },
                    method: "session.compress".to_owned(),
                    params: Value::Object(params),
                }]
            }
            "new" | "clear" | "reset" => self.start_new_session((!args.is_empty()).then_some(args)),
            "resume" | "sessions" => {
                if args.is_empty() {
                    self.open_session_list(false)
                } else {
                    self.notice = Some(format!("Resuming {}…", short_id(&args)));
                    vec![self.resume_effect(args, false, true)]
                }
            }
            "recent" | "continue" => {
                if !args.is_empty() {
                    self.append_system("Usage: /recent");
                    return Vec::new();
                }
                self.set_notice("Looking up most recent session…");
                vec![self.most_recent_effect(false)]
            }
            "approvals" if args.eq_ignore_ascii_case("history") => {
                self.print_approval_history();
                Vec::new()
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
                    let effects = self.enqueue_local(payload.to_owned());
                    self.append_system("No active turn; queued message for the next turn.");
                    return effects;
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
            "theme" | "colors" => {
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
                        self.set_theme_name(name);
                        self.persisted_state.set_theme(name);
                        let label = self.theme.name.label();
                        let resolved = self.theme.resolved.label();
                        let mode = name.label().to_owned();
                        self.set_notice(format!("Theme: {label}"));
                        self.append_system(format!("Theme set to {label} ({resolved})."));
                        let mut effects = self.save_state_effects();
                        if self.theme_sync_available {
                            effects.push(Effect::Request {
                                tag: RequestTag::ConfigSetTheme {
                                    theme: mode.clone(),
                                },
                                method: "config.set".to_owned(),
                                params: json!({ "key": "theme", "value": mode }),
                            });
                        }
                        effects
                    }
                    None => {
                        self.append_system("Usage: /theme [dark|light|auto]");
                        Vec::new()
                    }
                }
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
            "export" => self.export_markdown_effect(&args),
            "save" => {
                let trimmed = args.trim();
                let first = trimmed.split_whitespace().next().unwrap_or("");
                let has_redact = trimmed.split_whitespace().last().is_some_and(|part| {
                    matches!(part.to_ascii_lowercase().as_str(), "redact" | "--redact")
                });
                // Preserve the legacy `/save <path>` markdown export when the
                // argument is a path rather than a save format.
                if !trimmed.is_empty() && !has_redact && !crate::save::is_save_format(first) {
                    return self.export_markdown_effect(trimmed);
                }
                let Some(session_id) = self.session_id.clone() else {
                    self.append_system("no active session — nothing to save");
                    return Vec::new();
                };
                let parsed = crate::save::parse_save_args(trimmed);
                self.set_notice("Saving conversation…");
                vec![Effect::Request {
                    tag: RequestTag::SessionExport {
                        session_id: session_id.clone(),
                        format: parsed.format.clone(),
                        redact: parsed.redact,
                        filename: parsed.filename.clone(),
                    },
                    method: "session.export".to_owned(),
                    params: json!({
                        "session_id": session_id,
                        "format": parsed.format,
                        "redact": parsed.redact,
                    }),
                }]
            }
            "paste" => {
                if !args.is_empty() {
                    self.append_system("Usage: /paste");
                    return Vec::new();
                }
                self.set_notice("Reading clipboard…");
                vec![Effect::Local {
                    action: LocalAction::ReadClipboard,
                }]
            }
            "editor" => {
                if !args.is_empty() {
                    self.append_system("Usage: /editor");
                    return Vec::new();
                }
                self.open_editor_effect()
            }
            "terminal-setup" => {
                let target = args.trim().to_ascii_lowercase();
                if !target.is_empty()
                    && target != "auto"
                    && SupportedTerminal::parse(&target).is_none()
                {
                    self.append_system("usage: /terminal-setup [auto|vscode|cursor|windsurf]");
                    return Vec::new();
                }
                self.set_notice("Configuring terminal keybindings…");
                vec![Effect::Local {
                    action: LocalAction::TerminalSetup { target },
                }]
            }
            "agents" | "subagents" => {
                let arg = args.trim().to_ascii_lowercase();
                match arg.as_str() {
                    "" | "open" | "show" => self.open_agents_panel(),
                    "dock" => {
                        self.agents_dock_collapsed = !self.agents_dock_collapsed;
                        self.append_system(if self.agents_dock_collapsed {
                            "Agents dock collapsed."
                        } else {
                            "Agents dock expanded."
                        });
                        Vec::new()
                    }
                    "collapse" => {
                        self.agents_dock_collapsed = true;
                        self.append_system("Agents dock collapsed.");
                        Vec::new()
                    }
                    "expand" => {
                        self.agents_dock_collapsed = false;
                        self.append_system("Agents dock expanded.");
                        Vec::new()
                    }
                    "refresh" => match self.session_id.clone() {
                        Some(session_id) => {
                            self.set_notice("Refreshing agents…");
                            vec![Self::subagent_list_effect(&session_id)]
                        }
                        None => {
                            self.append_system("No active session yet.");
                            Vec::new()
                        }
                    },
                    _ => {
                        self.append_system(
                            "Usage: /agents [dock|refresh|collapse|expand] (or /agents to open the roster)",
                        );
                        Vec::new()
                    }
                }
            }
            "todo" | "tasks" => {
                let arg = args.trim().to_ascii_lowercase();
                match arg.as_str() {
                    "collapse" | "hide" => {
                        self.todo_collapsed = true;
                        if self.todos.is_none() {
                            self.append_system("No tasks in this session.");
                        }
                        Vec::new()
                    }
                    "expand" | "show" => {
                        self.todo_collapsed = false;
                        if self.todos.is_none() {
                            self.append_system("No tasks in this session.");
                        }
                        Vec::new()
                    }
                    "toggle" => {
                        self.todo_collapsed = !self.todo_collapsed;
                        Vec::new()
                    }
                    "" | "status" => {
                        match &self.todos {
                            Some(todos) if !todos.todos.is_empty() => {
                                let done = todos.done_count();
                                let total = todos.todos.len();
                                let pending = todos.pending_count();
                                let state = if todos.is_done() { "done" } else { "open" };
                                self.append_system(format!(
                                    "Tasks ({state}): {done}/{total} completed · {pending} pending · panel {}",
                                    if self.todo_collapsed { "collapsed" } else { "expanded" }
                                ));
                            }
                            _ => self.append_system("No tasks in this session."),
                        }
                        Vec::new()
                    }
                    _ => {
                        self.append_system("Usage: /todo [collapse|expand|status]");
                        Vec::new()
                    }
                }
            }
            "statusbar" => {
                let value = args.trim().to_ascii_lowercase();
                if value.is_empty() {
                    self.append_system(format!(
                        "Status bar: {} · {} · battery {} · indicator {} (usage: /statusbar [full|compact|off|top|bottom|toggle|battery|indicator])",
                        self.status_bar.label(),
                        self.status_bar_placement.label(),
                        if self.battery_enabled { "on" } else { "off" },
                        self.indicator_style.label(),
                    ));
                    return Vec::new();
                }
                if value == "battery" || value.starts_with("battery ") {
                    let rest = value
                        .strip_prefix("battery")
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    return self.handle_statusbar_battery(&rest);
                }
                if value == "indicator" || value.starts_with("indicator ") {
                    let rest = value
                        .strip_prefix("indicator")
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    return self.handle_statusbar_indicator(&rest);
                }
                let mut changed = false;
                match value.as_str() {
                    "top" | "on" | "up" => {
                        self.status_bar_placement = StatusBarPlacement::Top;
                        if matches!(self.status_bar, StatusBarMode::Off) {
                            self.status_bar = StatusBarMode::Full;
                        }
                        changed = true;
                    }
                    "bottom" | "down" => {
                        self.status_bar_placement = StatusBarPlacement::Bottom;
                        if matches!(self.status_bar, StatusBarMode::Off) {
                            self.status_bar = StatusBarMode::Full;
                        }
                        changed = true;
                    }
                    "toggle" => {
                        self.status_bar = if matches!(self.status_bar, StatusBarMode::Off) {
                            StatusBarMode::Full
                        } else {
                            StatusBarMode::Off
                        };
                        changed = true;
                    }
                    other => {
                        if let Some(mode) = StatusBarMode::parse(other) {
                            self.status_bar = mode;
                            changed = true;
                        }
                    }
                }
                if !changed {
                    self.append_system(
                        "Usage: /statusbar [full|compact|off|top|bottom|toggle|battery|indicator]",
                    );
                    return Vec::new();
                }
                self.persisted_state.set_status_bar(self.status_bar.label());
                self.persisted_state
                    .set_status_bar_position(self.status_bar_placement.label());
                let notice = format!(
                    "Status bar: {} · {}",
                    self.status_bar.label(),
                    self.status_bar_placement.label()
                );
                self.set_notice(notice.clone());
                self.append_system(format!("{notice}."));
                self.save_state_effects()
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

    fn after_input_edit(&mut self, previous: &str) {
        if let Some(span) = self.paste_span {
            self.paste_span = shift_span(previous, &self.input, span);
        }
        self.paste_tokens = prune_tokens(&self.input, &self.paste_tokens);
        self.on_input_changed();
    }

    fn insert_char(&mut self, ch: char) {
        if ch == '\n' || ch == '\r' {
            self.insert_newline();
            return;
        }
        let previous = self.input.clone();
        let byte = byte_index(&self.input, self.cursor);
        self.input.insert(byte, ch);
        self.cursor += 1;
        self.completion_dirty = true;
        self.after_input_edit(&previous);
    }

    fn insert_newline(&mut self) {
        let previous = self.input.clone();
        let byte = byte_index(&self.input, self.cursor);
        self.input.insert(byte, '\n');
        self.cursor += 1;
        self.completion_dirty = true;
        self.after_input_edit(&previous);
    }

    fn delete_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let previous = self.input.clone();
        let start = byte_index(&self.input, self.cursor - 1);
        let end = byte_index(&self.input, self.cursor);
        self.input.replace_range(start..end, "");
        self.cursor -= 1;
        self.completion_dirty = true;
        self.after_input_edit(&previous);
    }

    fn delete_forward(&mut self) {
        let len = self.input.chars().count();
        if self.cursor >= len {
            return;
        }
        let previous = self.input.clone();
        let start = byte_index(&self.input, self.cursor);
        let end = byte_index(&self.input, self.cursor + 1);
        self.input.replace_range(start..end, "");
        self.completion_dirty = true;
        self.after_input_edit(&previous);
    }

    fn delete_word_left(&mut self) {
        let target = word_left(&self.input, self.cursor);
        if target == self.cursor {
            return;
        }
        let previous = self.input.clone();
        let start = byte_index(&self.input, target);
        let end = byte_index(&self.input, self.cursor);
        self.input.replace_range(start..end, "");
        self.cursor = target;
        self.completion_dirty = true;
        self.after_input_edit(&previous);
    }

    fn cursor_on_first_line(&self) -> bool {
        let before: String = self.input.chars().take(self.cursor).collect();
        !before.contains('\n')
    }

    fn cursor_on_last_line(&self) -> bool {
        let after: String = self.input.chars().skip(self.cursor).collect();
        !after.contains('\n')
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
        self.paste_span = None;
        self.paste_tokens.clear();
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
        self.paste_span = None;
        self.paste_tokens.clear();
    }
}

enum ApprovalAction {
    None,
    Respond(Value),
    Tell(String),
}

impl ApprovalUi {
    fn start_telling(&mut self, selected: usize) {
        self.selected = selected;
        self.telling = true;
        self.instruction.clear();
    }

    fn handle_key(&mut self, key: &KeyEvent) -> ApprovalAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.telling {
            if key.code == KeyCode::Esc || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C'))) {
                self.telling = false;
                self.instruction.clear();
                return ApprovalAction::None;
            }
            match key.code {
                KeyCode::Enter => {
                    let text = self.instruction.trim().to_owned();
                    self.telling = false;
                    self.instruction.clear();
                    return if text.is_empty() {
                        ApprovalAction::None
                    } else {
                        ApprovalAction::Tell(text)
                    };
                }
                KeyCode::Backspace => {
                    self.instruction.pop();
                    return ApprovalAction::None;
                }
                KeyCode::Char(ch) if !ctrl => {
                    self.instruction.push(ch);
                    return ApprovalAction::None;
                }
                _ => return ApprovalAction::None,
            }
        }
        if key.code == KeyCode::Esc || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C'))) {
            return ApprovalAction::Respond(self.deny_value());
        }
        let rows = self.rows();
        match key.code {
            KeyCode::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                }
            }
            KeyCode::Down => {
                let last = rows.len().saturating_sub(1);
                if self.selected < last {
                    self.selected += 1;
                }
            }
            KeyCode::Char('v') if !ctrl => {
                self.page = self.page.saturating_add(1);
            }
            KeyCode::Char('V') if !ctrl => {
                self.page = self.page.saturating_sub(1);
            }
            KeyCode::PageDown => {
                self.page = self.page.saturating_add(1);
            }
            KeyCode::PageUp => {
                self.page = self.page.saturating_sub(1);
            }
            KeyCode::Home => self.page = 0,
            KeyCode::End => self.page = usize::MAX / 2,
            KeyCode::Char(digit @ '1'..='9') if !ctrl => {
                let index = digit as usize - '1' as usize;
                if let Some(choice) = rows.get(index) {
                    if choice == "tell" {
                        self.start_telling(index);
                    } else {
                        return ApprovalAction::Respond(json!({ "choice": choice }));
                    }
                }
            }
            KeyCode::Char(ch) if !ctrl => match ch.to_ascii_lowercase() {
                'o' => {
                    if let Some(index) = rows.iter().position(|choice| choice == "once") {
                        return ApprovalAction::Respond(json!({ "choice": rows[index].clone() }));
                    }
                }
                's' => {
                    if let Some(index) = rows.iter().position(|choice| choice == "session") {
                        return ApprovalAction::Respond(json!({ "choice": rows[index].clone() }));
                    }
                }
                'a' => {
                    if let Some(index) = rows.iter().position(|choice| choice == "always") {
                        return ApprovalAction::Respond(json!({ "choice": rows[index].clone() }));
                    }
                }
                'd' => {
                    if let Some(index) = rows.iter().position(|choice| choice == "deny") {
                        return ApprovalAction::Respond(json!({ "choice": rows[index].clone() }));
                    }
                }
                't' => {
                    if let Some(index) = rows.iter().position(|choice| choice == "tell") {
                        self.start_telling(index);
                    }
                }
                _ => {}
            },
            KeyCode::Enter => {
                if let Some(choice) = rows.get(self.selected) {
                    if choice == "tell" {
                        self.start_telling(self.selected);
                        return ApprovalAction::None;
                    }
                    return ApprovalAction::Respond(json!({ "choice": choice }));
                }
                return ApprovalAction::Respond(self.deny_value());
            }
            _ => {}
        }
        ApprovalAction::None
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
        let mut clarify = Self {
            prompt,
            active: first_unanswered,
            selected: 0,
            typing: false,
            custom: String::new(),
            picked: Vec::new(),
            answers,
            last_lock: None,
            lock_in_flight: false,
        };
        clarify.restore_active();
        clarify
    }

    /// Upstream `clarifyRevisitState`: revisit restores a choice selection, a
    /// multi-select pick set, or the free-text/Other answer.
    fn restore_active(&mut self) {
        let Some(question) = self.prompt.questions.get(self.active) else {
            return;
        };
        let (selected, custom, picked) = clarify_revisit_state(
            &question.choices,
            self.answers.get(&question.qid),
            question.multi_select,
        );
        self.selected = selected;
        self.custom = custom;
        self.picked = picked;
        self.typing = false;
    }

    fn typing_value(&self) -> String {
        let Some(question) = self.active_question() else {
            return self.custom.trim().to_owned();
        };
        if question.multi_select {
            let mut items = self.picked.clone();
            let custom = self.custom.trim();
            if !custom.is_empty() && !items.iter().any(|item| item == custom) {
                items.push(custom.to_owned());
            }
            if items.is_empty() {
                String::new()
            } else {
                Value::Array(items.into_iter().map(Value::String).collect()).to_string()
            }
        } else {
            self.custom.trim().to_owned()
        }
    }

    pub(crate) fn cancel_value() -> Value {
        json!({ "answers": Value::Null, "outcome": "cancelled" })
    }

    pub(crate) fn submitted_value(&self) -> Value {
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
                    let value = self.typing_value();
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
                self.restore_active();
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
                    if let Some(answer) = self.answers.get(&question.qid) {
                        let (_, custom, picked) = clarify_revisit_state(
                            &question.choices,
                            Some(answer),
                            question.multi_select,
                        );
                        self.custom = custom;
                        self.picked = picked;
                    } else {
                        self.custom.clear();
                        self.picked.clear();
                    }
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
                    if let Some(answer) = self.answers.get(&question.qid) {
                        let (_, custom, picked) = clarify_revisit_state(
                            &question.choices,
                            Some(answer),
                            question.multi_select,
                        );
                        self.custom = custom;
                        self.picked = picked;
                    } else {
                        self.custom.clear();
                    }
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
        self.answers.insert(qid.clone(), value.clone());
        self.last_lock = Some((qid, value));
        let next = (0..self.prompt.questions.len())
            .map(|offset| (self.active + 1 + offset) % self.prompt.questions.len())
            .find(|index| {
                let qid = &self.prompt.questions[*index].qid;
                !self.answers.contains_key(qid)
            });
        if let Some(next) = next {
            self.active = next;
            self.restore_active();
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
            KeyCode::Enter => match &self.stage {
                ValueStage::Single => Some(json!({ "value": self.buffer })),
                ValueStage::SaveLoginIdentifier => {
                    let identifier = self.buffer.trim().to_owned();
                    if identifier.is_empty() {
                        return Some(json!({ "value": "" }));
                    }
                    let site = self
                        .prompt
                        .label
                        .trim()
                        .strip_prefix("Save login for ")
                        .or_else(|| self.prompt.label.trim().strip_prefix("Save login"))
                        .unwrap_or(self.prompt.label.trim())
                        .to_owned();
                    self.prompt.label = format!("Password for {identifier}");
                    self.prompt.detail = Some(if site.is_empty() {
                        "Save login".to_owned()
                    } else {
                        format!("Save login for {site}")
                    });
                    self.prompt.masked = true;
                    self.buffer.clear();
                    self.stage = ValueStage::SaveLoginPassword { identifier };
                    None
                }
                ValueStage::SaveLoginPassword { identifier } => {
                    if self.buffer.trim().is_empty() {
                        return Some(json!({ "value": "" }));
                    }
                    let answer = json!({
                        "identifier": identifier,
                        "password": self.buffer,
                    });
                    let encoded = answer.to_string();
                    self.buffer.clear();
                    Some(json!({ "value": encoded }))
                }
            },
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
    transcript_with_reasoning(messages).0
}

fn transcript_with_reasoning(
    messages: &[crate::protocol::TranscriptMessage],
) -> (Vec<TranscriptEntry>, BTreeMap<usize, String>) {
    let mut out = Vec::new();
    let mut reasoning_by_entry = BTreeMap::new();
    for message in messages {
        match message.role.as_str() {
            "user" => {
                if !message.text.trim().is_empty() {
                    out.push(TranscriptEntry::user(message.text.clone()));
                }
            }
            "assistant" => {
                let reasoning = message.reasoning.trim();
                if !message.text.trim().is_empty() || !reasoning.is_empty() {
                    let index = out.len();
                    if !reasoning.is_empty() {
                        reasoning_by_entry.insert(index, reasoning.to_owned());
                    }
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
    (out, reasoning_by_entry)
}

fn markdown_transcript(
    title: Option<&str>,
    session_id: Option<&str>,
    model: Option<&str>,
    transcript: &[TranscriptEntry],
    streaming: Option<&str>,
) -> String {
    let mut out = String::new();
    let title = title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or("Hermes transcript");
    out.push_str("# ");
    out.push_str(title);
    out.push_str("\n\n");
    if let Some(session_id) = session_id {
        out.push_str(&format!("- Session: `{session_id}`\n"));
    }
    if let Some(model) = model.filter(|model| !model.is_empty()) {
        out.push_str(&format!("- Model: {model}\n"));
    }
    out.push_str("\n---\n\n");
    for entry in transcript {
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
    if let Some(streaming) = streaming
        && !streaming.trim().is_empty()
    {
        out.push_str("## Hermes (partial)\n\n");
        out.push_str(streaming.trim_end());
        out.push_str("\n\n");
    }
    out
}

fn should_fallback_to_dispatch(error: &RpcError) -> bool {
    if error.code != 4018 {
        return false;
    }
    let message = error.message.as_str();
    message.starts_with("skill command: use command.dispatch for /")
        || message.starts_with("use command.dispatch for /snapshot restore")
}

fn slash_match_rank(command: &PaletteEntry, prefix: &str) -> Option<(u8, usize)> {
    let name = command.name.to_ascii_lowercase();
    let aliases: Vec<String> = command
        .aliases
        .iter()
        .map(|alias| alias.to_ascii_lowercase())
        .collect();
    if name == prefix {
        return Some((0, 0));
    }
    if aliases.iter().any(|alias| alias == prefix) {
        return Some((1, 0));
    }
    if name.starts_with(prefix) {
        return Some((2, 0));
    }
    if let Some(alias) = aliases.iter().find(|alias| alias.starts_with(prefix)) {
        return Some((3, alias.len().saturating_sub(prefix.len())));
    }
    if let Some(position) = name.find(prefix) {
        return Some((4, position));
    }
    if let Some((position, _)) = aliases
        .iter()
        .find_map(|alias| alias.find(prefix).map(|position| (position, alias)))
    {
        return Some((5, position));
    }
    let description = command.description.to_ascii_lowercase();
    if let Some(position) = description.find(prefix) {
        return Some((6, position));
    }
    if let Some(score) = subsequence_score(&name, prefix) {
        return Some((7, score));
    }
    aliases
        .iter()
        .find_map(|alias| subsequence_score(alias, prefix).map(|score| (7, score + 100)))
}

fn subsequence_score(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let mut haystack_chars = haystack.chars().enumerate();
    let mut score = 0usize;
    let mut last_index = 0usize;
    for wanted in needle.chars() {
        let mut found = None;
        for (index, ch) in haystack_chars.by_ref() {
            if ch == wanted {
                found = Some(index);
                break;
            }
        }
        let index = found?;
        if index != last_index {
            score += index - last_index;
        }
        last_index = index + 1;
    }
    Some(score)
}

fn tool_search_haystack(tool: &ToolTrace) -> String {
    let mut out = String::new();
    out.push_str(&tool.name);
    if let Some(args) = tool.args.as_deref() {
        out.push(' ');
        out.push_str(args);
    }
    if let Some(detail) = tool.detail.as_deref() {
        out.push(' ');
        out.push_str(detail);
    }
    out
}

fn entry_search_haystack(entry: &TranscriptEntry) -> String {
    let mut out = entry.text.clone();
    for tool in &entry.tools {
        out.push('\n');
        out.push_str(&tool_search_haystack(tool));
    }
    out
}

fn streaming_search_haystack(streaming: &StreamingTurn) -> String {
    let mut out = streaming.text.clone();
    if !streaming.reasoning.trim().is_empty() {
        out.push('\n');
        out.push_str(&streaming.reasoning);
    }
    for tool in &streaming.tools {
        out.push('\n');
        out.push_str(&tool_search_haystack(tool));
    }
    out
}

fn search_transcript_matches(
    transcript: &[TranscriptEntry],
    streaming: Option<&StreamingTurn>,
    query: &str,
) -> Vec<usize> {
    let needle = query.trim().to_ascii_lowercase();
    let mut matches = Vec::new();
    for (index, entry) in transcript.iter().enumerate() {
        let haystack = entry_search_haystack(entry);
        if haystack.trim().is_empty() {
            continue;
        }
        if needle.is_empty() || haystack.to_ascii_lowercase().contains(&needle) {
            matches.push(index);
            if matches.len() >= 200 {
                break;
            }
        }
    }
    if matches.len() < 200
        && let Some(streaming) = streaming
    {
        let haystack = streaming_search_haystack(streaming);
        if !haystack.trim().is_empty()
            && (needle.is_empty() || haystack.to_ascii_lowercase().contains(&needle))
        {
            matches.push(transcript.len());
        }
    }
    matches
}

pub fn help_text() -> String {
    help_text_with_header("Local commands")
}

pub fn help_text_with_header(header: &str) -> String {
    let mut lines = vec![format!("{header}:")];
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
        "Keys: Enter send · Shift+Enter/Alt+Enter/Ctrl+J newline · \\+Enter continue line · Tab complete · Up/Down palette, queue edit or history · PgUp/PgDn scroll · Ctrl+Home/End top/bottom · Ctrl+F search · Ctrl+O models · Ctrl+X sessions/remove queue row · Ctrl+P paste chip or palette · Ctrl+R agents dock · Ctrl+G/Alt+G $EDITOR · /keys panel · Ctrl+C interrupt/clear/exit · Ctrl+D exit · Ctrl+L new session".to_owned(),
    );
    lines.push(
        "Backend slash commands fall through to slash.exec; use /help there for the server catalog. /compress accepts [here [N] | focus topic | --preview|--dry-run]. /fork branches through session.branch; /worktree delegates to slash.exec. `!cmd` uses shell.exec, which is not ported by hermes-rpc.".to_owned(),
    );
    lines.join("\n")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ParsedCompressRequest {
    focus_topic: Option<String>,
    preview: bool,
    here: bool,
    keep_turns: Option<usize>,
}

fn parse_compress_request(raw: &str) -> ParsedCompressRequest {
    let tokens: Vec<&str> = raw.split_whitespace().collect();
    let mut parsed = ParsedCompressRequest::default();
    let mut remaining = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        let lower = token.to_ascii_lowercase();
        match lower.as_str() {
            "--preview" | "--dry-run" => parsed.preview = true,
            "here" => {
                parsed.here = true;
                if let Some(next) = tokens.get(index + 1)
                    && let Ok(count) = next.parse::<usize>()
                    && count > 0
                {
                    parsed.keep_turns = Some(count);
                    index += 1;
                } else if parsed.keep_turns.is_none() {
                    parsed.keep_turns = Some(2);
                }
            }
            "--keep" | "-n" => {
                if let Some(next) = tokens.get(index + 1)
                    && let Ok(count) = next.parse::<usize>()
                    && count > 0
                {
                    parsed.keep_turns = Some(count);
                    index += 1;
                }
            }
            "focus" => {
                let rest = tokens[index + 1..].join(" ");
                if !rest.trim().is_empty() {
                    parsed.focus_topic = Some(rest.trim().to_owned());
                }
                break;
            }
            _ => remaining.push(token),
        }
        index += 1;
    }
    if parsed.focus_topic.is_none() && !remaining.is_empty() {
        parsed.focus_topic = Some(remaining.join(" "));
    }
    parsed
}

pub fn short_id(session_id: &str) -> String {
    let chars: Vec<char> = session_id.chars().collect();
    if chars.len() <= 12 {
        session_id.to_owned()
    } else {
        chars.into_iter().take(12).collect()
    }
}

fn short_agent_id_label(id: &str, agents: &[SubagentEntry]) -> String {
    let ids: Vec<String> = agents.iter().map(|agent| agent.id.clone()).collect();
    crate::dock::short_agent_id(id, &ids)
}

fn skin_notice_worthy(value: &Value) -> bool {
    let has_entries = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_object)
            .is_some_and(|object| !object.is_empty())
    };
    has_entries("colors") || has_entries("branding") || {
        value
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|name| !name.is_empty() && !name.eq_ignore_ascii_case("default"))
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
