//! Desktop GUI affordances: `read_terminal`, `close_terminal`, `desktop_preview`, `drive_preview`,
//! `annotate_preview`, `focus_pane`, `gui_tour`, `read_window_below`, `set_theme` and `show_tip`.
//!
//! Mirrors upstream `tools/desktop_ui.py`, `tools/read_terminal_tool.py`,
//! `tools/close_terminal_tool.py`, `tools/preview_tool.py`, `tools/open_preview_tool.py`,
//! `tools/read_preview_tool.py`, `tools/drive_preview_tool.py`, `tools/annotate_preview_tool.py`,
//! `tools/focus_pane_tool.py`, `tools/tour_tool.py`, `tools/set_theme_tool.py`,
//! `tools/tip_tool.py` and `tools/read_window_tool.py` at the pinned commit.
//!
//! Every GUI call goes through the injectable [`DesktopBackend`] trait. The default backend
//! ([`NoDesktop`]) is fail-closed: `available()` is false and every method reports the upstream
//! "only available in the Hermes desktop app" behaviour. The desktop gateway or a test can install
//! a backend through [`crate::Tools::with_desktop_backend`]. Request validation, payload shaping,
//! error copy and the JSON pass-through/error envelopes are real; the renderer/IPC itself is not
//! part of this crate.

use std::path::Path;
use std::sync::Arc;

use hermes_config::document as doc;
use serde_json::{Map, Value, json};

use crate::profile_config;
use crate::redact::redact_sensitive_text;

pub const READ_TERMINAL_TOOL: &str = "read_terminal";
pub const CLOSE_TERMINAL_TOOL: &str = "close_terminal";
pub const DESKTOP_PREVIEW_TOOL: &str = "desktop_preview";
pub const DRIVE_PREVIEW_TOOL: &str = "drive_preview";
pub const ANNOTATE_PREVIEW_TOOL: &str = "annotate_preview";
pub const FOCUS_PANE_TOOL: &str = "focus_pane";
pub const GUI_TOUR_TOOL: &str = "gui_tour";
pub const READ_WINDOW_BELOW_TOOL: &str = "read_window_below";
pub const SET_THEME_TOOL: &str = "set_theme";
pub const SHOW_TIP_TOOL: &str = "show_tip";

pub const PANES: [&str; 5] = ["chat", "files", "terminal", "review", "sessions"];
pub const TOUR_ACTIONS: [&str; 6] = ["targets", "show", "start", "next", "prev", "stop"];
pub const TOUR_SURFACES: [&str; 2] = ["app", "preview"];
pub const TOUR_SIDES: [&str; 4] = ["top", "right", "bottom", "left"];
pub const TOUR_PRESETS: [&str; 2] = ["quick", "full"];
pub const DRIVE_ACTIONS: [&str; 10] = [
    "elements", "click", "hover", "type", "scroll", "press", "strobe", "back", "forward", "reload",
];
pub const SCROLL_TO: [&str; 2] = ["top", "bottom"];
pub const ANNOTATE_ACTIONS: [&str; 4] = ["add", "hold", "remove", "clear"];
pub const ACCENT_SWATCHES: [&str; 8] = [
    "mono", "green", "cyan", "nous", "violet", "pink", "red", "orange",
];
pub const THEME_ACCENT: &str = "theme";
pub const THEME_MODES: [&str; 3] = ["light", "dark", "system"];
pub const THEME_PICKERS: [&str; 2] = ["accent", "layout"];

pub(crate) const PREVIEW_EMPTY_ERROR: &str = "No GUI window answered with a page: no preview tab is open. Open a page with open_preview first. If the pane IS open, the desktop app may be older than this backend — its bridge-unavailable error names that case.";
const READ_PREVIEW_DESKTOP_ONLY: &str = "read_preview is only available in the Hermes desktop app.";
const READ_PREVIEW_EMPTY_ERROR: &str = "No preview tab answered: no page is loaded (call open_preview first), or the bridge timed out. If the pane IS open, the desktop app may be older than this backend — update it and retry.";
const READ_WINDOW_EMPTY_ERROR: &str = "Could not determine the window underneath (the desktop app did not answer, or window enumeration is unavailable on this system).";
const READ_TERMINAL_DESKTOP_ONLY: &str =
    "read_terminal is only available in the Hermes desktop app.";
const READ_TERMINAL_EMPTY_ERROR: &str = "No in-app terminal answered: nothing is open, or the bridge timed out. If the terminal pane IS open, the desktop app may be older than this backend — update it and retry.";
const CLOSE_TERMINAL_DESKTOP_ONLY: &str =
    "close_terminal is only available in the Hermes desktop app.";

/// Outcome of moving a live GUI session's workspace during `desktop_project` switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceMove {
    Moved,
    Pending,
    NotMoved(String),
}

/// Injectable desktop renderer bridge. The default implementations are fail-closed so no surface
/// can pretend a GUI action succeeded without a connected desktop client.
pub trait DesktopBackend: Send + Sync {
    /// True only when a desktop renderer/card surface can answer. Default false.
    fn available(&self) -> bool {
        false
    }

    /// Generic blocking renderer request (e.g. `preview.act`, `tour`, `set_theme`,
    /// `window.read`, `connection.card`). `Ok(None)` means the window timed out or closed.
    fn request(&self, _method: &str, _payload: Value) -> Result<Option<Value>, String> {
        Err("the desktop renderer is not attached".to_owned())
    }

    /// Fire-and-forget renderer event (`preview.open`, `preview.close`, `pane.reveal`,
    /// `tip.show`). `Ok(false)` means no emitter answered.
    fn emit(&self, _event: &str, _payload: Value) -> Result<bool, String> {
        Ok(false)
    }

    /// `preview.act` round-trip used by `drive_preview` and `annotate_preview`.
    fn preview_act(&self, payload: Value) -> Result<Value, String> {
        Ok(self.request("preview.act", payload)?.unwrap_or(Value::Null))
    }

    /// `preview.read` round-trip used by `desktop_preview` action `read`.
    fn read_preview(&self, start: Option<i64>, count: Option<i64>) -> Result<Value, String> {
        let mut payload = Map::new();
        if let Some(start) = start {
            payload.insert("start".to_owned(), json!(start));
        }
        if let Some(count) = count {
            payload.insert("count".to_owned(), json!(count));
        }
        Ok(self
            .request("preview.read", Value::Object(payload))?
            .unwrap_or(Value::Null))
    }

    /// `window.read` round-trip used by `read_window_below`.
    fn read_window_below(&self) -> Result<Value, String> {
        Ok(self
            .request("window.read", Value::Null)?
            .unwrap_or(Value::Null))
    }

    /// `terminal.read` round-trip used by `read_terminal`: the renderer serializes its active
    /// xterm buffer (+ line metadata) as JSON; an empty answer means no live pane answered.
    fn read_terminal(&self, start: Option<i64>, count: Option<i64>) -> Result<Value, String> {
        let mut payload = Map::new();
        if let Some(start) = start {
            payload.insert("start".to_owned(), json!(start));
        }
        if let Some(count) = count {
            payload.insert("count".to_owned(), json!(count));
        }
        Ok(self
            .request("terminal.read", Value::Object(payload))?
            .unwrap_or(Value::Null))
    }

    /// `terminal.close` event used by `close_terminal`; `Ok(false)` means no desktop emitter
    /// answered. The process itself keeps running and buffering.
    fn close_terminal(&self, process_id: &str) -> Result<bool, String> {
        self.emit("terminal.close", json!({"process_id": process_id}))
    }

    /// Blocking card callback used by `manage_catalog`, `manage_connections` and `setup_beat`.
    /// Returns the card answer object, or `None` when the card closed/timed out.
    fn connection_card(&self, payload: Value) -> Result<Option<Value>, String> {
        self.request("connection.card", payload)
    }

    /// Re-anchor a live session workspace on project switch.
    fn move_workspace(
        &self,
        _task_id: &str,
        _path: &str,
        _name: &str,
    ) -> Result<WorkspaceMove, String> {
        Ok(WorkspaceMove::NotMoved(
            "no live GUI session to move (CLI/messaging): only the active project changed"
                .to_owned(),
        ))
    }
}

/// Fail-closed backend: no renderer, no emitter, no card surface, no workspace mover.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoDesktop;

impl DesktopBackend for NoDesktop {}

fn bool_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Read a `display.<setting>` Appearance switch (`in_app_tours` / `in_app_tips`), default true.
pub fn display_enabled(profile: &Path, setting: &str, default: bool) -> bool {
    let source = profile_config::read_config(profile).unwrap_or_default();
    let Ok(config) = doc::parse_document(&source) else {
        return default;
    };
    let Ok(Some(value)) = doc::get_path(&config, &format!("display.{setting}")) else {
        return default;
    };
    bool_truthy(value)
}

pub fn tours_enabled(profile: &Path) -> bool {
    display_enabled(profile, "in_app_tours", true)
}

pub fn tips_enabled(profile: &Path) -> bool {
    display_enabled(profile, "in_app_tips", true)
}

pub(crate) fn tool_error(message: impl AsRef<str>) -> String {
    json!({"error": message.as_ref()}).to_string()
}

fn redact_preview(text: String) -> String {
    redact_sensitive_text(&text, false)
}

/// Pass a renderer answer through as JSON, wrapping non-JSON text like upstream `passthrough_json`.
fn passthrough_json(value: Value) -> String {
    match value {
        Value::String(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(parsed) => parsed.to_string(),
            Err(_) => json!({"text": raw}).to_string(),
        },
        other => other.to_string(),
    }
}

fn empty_answer(value: &Value) -> bool {
    value.is_null() || matches!(value, Value::String(text) if text.is_empty())
}

fn string_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn coerce_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value.trunc() as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        Value::Bool(flag) => Some(i64::from(*flag)),
        _ => None,
    }
}

/// `desktop_ui.user_enabled`-style check used by registry `check_fn`s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopKind {
    ReadTerminal,
    CloseTerminal,
    DesktopPreview,
    DrivePreview,
    AnnotatePreview,
    FocusPane,
    GuiTour,
    ReadWindowBelow,
    SetTheme,
    ShowTip,
}

impl DesktopKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::ReadTerminal => READ_TERMINAL_TOOL,
            Self::CloseTerminal => CLOSE_TERMINAL_TOOL,
            Self::DesktopPreview => DESKTOP_PREVIEW_TOOL,
            Self::DrivePreview => DRIVE_PREVIEW_TOOL,
            Self::AnnotatePreview => ANNOTATE_PREVIEW_TOOL,
            Self::FocusPane => FOCUS_PANE_TOOL,
            Self::GuiTour => GUI_TOUR_TOOL,
            Self::ReadWindowBelow => READ_WINDOW_BELOW_TOOL,
            Self::SetTheme => SET_THEME_TOOL,
            Self::ShowTip => SHOW_TIP_TOOL,
        }
    }

    pub fn definition(self) -> Value {
        match self {
            Self::ReadTerminal => read_terminal_definition(),
            Self::CloseTerminal => close_terminal_definition(),
            Self::DesktopPreview => desktop_preview_definition(),
            Self::DrivePreview => drive_preview_definition(),
            Self::AnnotatePreview => annotate_preview_definition(),
            Self::FocusPane => focus_pane_definition(),
            Self::GuiTour => gui_tour_definition(),
            Self::ReadWindowBelow => read_window_below_definition(),
            Self::SetTheme => set_theme_definition(),
            Self::ShowTip => show_tip_definition(),
        }
    }

    /// Whether a call with these arguments can change GUI state (and so needs an external
    /// checkpoint). Read-only queries stay replay-safe.
    pub fn requests_effect(self, args: &Value) -> bool {
        match self {
            Self::ReadWindowBelow | Self::ReadTerminal => false,
            Self::CloseTerminal => true,
            Self::DrivePreview => {
                let action = string_arg(args, "action")
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                action != "elements"
            }
            Self::DesktopPreview => {
                let action = string_arg(args, "action")
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                action != "read"
            }
            Self::AnnotatePreview
            | Self::FocusPane
            | Self::GuiTour
            | Self::SetTheme
            | Self::ShowTip => true,
        }
    }
}

pub struct DesktopTool {
    pub kind: DesktopKind,
    pub backend: Arc<dyn DesktopBackend>,
}

impl DesktopTool {
    pub fn new(kind: DesktopKind, backend: Arc<dyn DesktopBackend>) -> Self {
        Self { kind, backend }
    }

    pub fn with_backend(&self, backend: Arc<dyn DesktopBackend>) -> Self {
        Self {
            kind: self.kind,
            backend,
        }
    }

    pub fn name(&self) -> &'static str {
        self.kind.name()
    }

    pub fn definition(&self) -> Value {
        self.kind.definition()
    }

    pub fn invoke(&self, args: &Value) -> String {
        match self.kind {
            DesktopKind::ReadTerminal => self.read_terminal(args),
            DesktopKind::CloseTerminal => self.close_terminal(args),
            DesktopKind::DesktopPreview => self.desktop_preview(args),
            DesktopKind::DrivePreview => self.drive_preview(args),
            DesktopKind::AnnotatePreview => self.annotate_preview(args),
            DesktopKind::FocusPane => self.focus_pane(args),
            DesktopKind::GuiTour => self.gui_tour(args),
            DesktopKind::ReadWindowBelow => self.read_window_below(),
            DesktopKind::SetTheme => self.set_theme(args),
            DesktopKind::ShowTip => self.show_tip(args),
        }
    }

    fn read_terminal(&self, args: &Value) -> String {
        if !self.backend.available() {
            return tool_error(READ_TERMINAL_DESKTOP_ONLY);
        }
        let mut start: Option<i64> = None;
        if let Some(value) = args.get("start_line").filter(|value| !value.is_null()) {
            match coerce_int(value) {
                Some(number) => start = Some(number.max(0)),
                None => return tool_error("start_line and count must be integers."),
            }
        }
        let mut count: Option<i64> = None;
        if let Some(value) = args.get("count").filter(|value| !value.is_null()) {
            match coerce_int(value) {
                Some(number) => count = Some(number.max(1)),
                None => return tool_error("start_line and count must be integers."),
            }
        }
        match self.backend.read_terminal(start, count) {
            Err(error) => tool_error(format!("Failed to read terminal: {error}")),
            Ok(value) if empty_answer(&value) => tool_error(READ_TERMINAL_EMPTY_ERROR),
            Ok(value) => passthrough_json(value),
        }
    }

    fn close_terminal(&self, args: &Value) -> String {
        let process_id = string_arg(args, "process_id").unwrap_or("").trim();
        if process_id.is_empty() {
            return tool_error(
                "process_id is required (the background process whose tab to close).",
            );
        }
        match self.backend.close_terminal(process_id) {
            Ok(true) => json!({
                "status": "ok",
                "closed": process_id,
                "note": "Closed the read-only terminal tab. The process was not killed; its output remains available and the user can reopen the tab from the status stack."
            })
            .to_string(),
            Ok(false) => json!({
                "status": "error",
                "error": CLOSE_TERMINAL_DESKTOP_ONLY
            })
            .to_string(),
            Err(error) => json!({
                "status": "error",
                "error": error
            })
            .to_string(),
        }
    }

    fn desktop_preview(&self, args: &Value) -> String {
        let action = string_arg(args, "action")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match action.as_str() {
            "open" => {
                let target = normalize_target(string_arg(args, "url").unwrap_or(""));
                if target.is_empty() {
                    return tool_error(
                        "url is required — a web URL (https://…), a localhost dev server, or a file path to show in the preview pane.",
                    );
                }
                if is_existing_directory(&target) {
                    return tool_error(format!(
                        "directories are not previewable — pass a file path or a URL. {target} is a directory."
                    ));
                }
                let label = string_arg(args, "label").unwrap_or("").trim().to_owned();
                let payload = json!({"url": target, "label": label});
                match self.backend.emit("preview.open", payload) {
                    Err(error) => tool_error(format!("Failed to open the preview pane: {error}")),
                    Ok(false) => {
                        tool_error("The preview pane is only available in the Hermes desktop app.")
                    }
                    Ok(true) => json!({"success": true, "url": target, "label": label}).to_string(),
                }
            }
            "close" => {
                let target = normalize_target(string_arg(args, "url").unwrap_or(""));
                let payload = json!({"url": target});
                match self.backend.emit("preview.close", payload) {
                    Err(error) => tool_error(format!("Failed to close the preview: {error}")),
                    Ok(false) => {
                        tool_error("The preview pane is only available in the Hermes desktop app.")
                    }
                    Ok(true) => {
                        let closed = if target.is_empty() {
                            "all"
                        } else {
                            target.as_str()
                        };
                        json!({"success": true, "closed": closed}).to_string()
                    }
                }
            }
            "read" => {
                if !self.backend.available() {
                    return tool_error(READ_PREVIEW_DESKTOP_ONLY);
                }
                let mut start: Option<i64> = None;
                if let Some(value) = args.get("start").filter(|value| !value.is_null()) {
                    match coerce_int(value) {
                        Some(number) => start = Some(number.max(0)),
                        None => return tool_error("start and count must be integers."),
                    }
                }
                let mut count: Option<i64> = None;
                if let Some(value) = args.get("count").filter(|value| !value.is_null()) {
                    match coerce_int(value) {
                        Some(number) => count = Some(number.max(1)),
                        None => return tool_error("start and count must be integers."),
                    }
                }
                match self.backend.read_preview(start, count) {
                    Err(error) => redact_preview(tool_error(format!(
                        "Failed to read the preview pane: {error}"
                    ))),
                    Ok(value) if empty_answer(&value) => tool_error(READ_PREVIEW_EMPTY_ERROR),
                    Ok(value) => redact_preview(passthrough_json(value)),
                }
            }
            _ => tool_error("action must be one of: open, close, read."),
        }
    }

    fn drive_preview(&self, args: &Value) -> String {
        if !self.backend.available() {
            return tool_error("drive_preview is only available in the Hermes desktop app.");
        }
        let action = string_arg(args, "action")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !DRIVE_ACTIONS.contains(&action.as_str()) {
            return tool_error(format!(
                "action must be one of: {}.",
                DRIVE_ACTIONS.join(", ")
            ));
        }
        let reference = string_arg(args, "ref");
        let selector = string_arg(args, "selector");
        let target_present = reference.is_some_and(|value| !value.is_empty())
            || selector.is_some_and(|value| !value.is_empty());
        if matches!(action.as_str(), "click" | "hover" | "type" | "press") && !target_present {
            return tool_error(format!(
                "{action} needs a ref from action='elements' (e.g. 'btn-sign-in') or a CSS selector."
            ));
        }
        let text = string_arg(args, "text");
        if action == "type" && text.is_none() {
            return tool_error("type needs the text to enter.");
        }
        let key = string_arg(args, "key");
        if action == "press" && key.is_none_or(|value| value.is_empty()) {
            return tool_error("press needs a key, e.g. 'Enter' or 'Escape'.");
        }
        let to = match args.get("to") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => {
                if !SCROLL_TO.contains(&text.as_str()) {
                    return tool_error("to must be one of: top, bottom.");
                }
                Some(text.as_str())
            }
            Some(_) => return tool_error("to must be one of: top, bottom."),
        };
        let amount = match args.get("amount").filter(|value| !value.is_null()) {
            None => None,
            Some(value) => match coerce_int(value) {
                Some(number) => Some(number),
                None => return tool_error("amount and max must be integers."),
            },
        };
        let limit = match args.get("max").filter(|value| !value.is_null()) {
            None => None,
            Some(value) => match coerce_int(value) {
                Some(number) => Some(number),
                None => return tool_error("amount and max must be integers."),
            },
        };
        let mut payload = Map::new();
        payload.insert("action".to_owned(), json!(action));
        if let Some(value) = reference {
            payload.insert("ref".to_owned(), json!(value));
        }
        if let Some(value) = selector {
            payload.insert("selector".to_owned(), json!(value));
        }
        if let Some(value) = text {
            payload.insert("text".to_owned(), json!(value));
        }
        if let Some(value) = key {
            payload.insert("key".to_owned(), json!(value));
        }
        if let Some(value) = args.get("submit").and_then(Value::as_bool) {
            payload.insert("submit".to_owned(), json!(value));
        }
        if let Some(value) = args.get("full").and_then(Value::as_bool) {
            payload.insert("full".to_owned(), json!(value));
        }
        if let Some(value) = to {
            payload.insert("to".to_owned(), json!(value));
        }
        if let Some(value) = args.get("allow_shortcut").and_then(Value::as_bool) {
            payload.insert("allow_shortcut".to_owned(), json!(value));
        }
        if let Some(value) = amount {
            payload.insert("amount".to_owned(), json!(value));
        }
        if let Some(value) = limit {
            payload.insert("max".to_owned(), json!(value));
        }
        match self.backend.preview_act(Value::Object(payload)) {
            Err(error) => redact_preview(tool_error(format!(
                "Failed to act on the in-app browser: {error}"
            ))),
            Ok(value) if empty_answer(&value) => tool_error(PREVIEW_EMPTY_ERROR),
            Ok(value) => redact_preview(passthrough_json(value)),
        }
    }

    fn annotate_preview(&self, args: &Value) -> String {
        if !self.backend.available() {
            return tool_error("annotate_preview is only available in the Hermes desktop app.");
        }
        let verb = string_arg(args, "action")
            .unwrap_or("add")
            .trim()
            .to_ascii_lowercase();
        let verb = if verb.is_empty() {
            "add".to_owned()
        } else {
            verb
        };
        if !ANNOTATE_ACTIONS.contains(&verb.as_str()) {
            return tool_error(format!(
                "action must be one of: {}.",
                ANNOTATE_ACTIONS.join(", ")
            ));
        }
        let reference = string_arg(args, "ref");
        let selector = string_arg(args, "selector");
        let target_present = reference.is_some_and(|value| !value.is_empty())
            || selector.is_some_and(|value| !value.is_empty());
        if matches!(verb.as_str(), "add" | "remove") && !target_present {
            return tool_error(format!(
                "{verb} needs a ref from drive_preview action='elements' (e.g. 'btn-sign-in') or a CSS selector."
            ));
        }
        let wire = match verb.as_str() {
            "add" => "pin",
            "hold" => "hold",
            "remove" | "clear" => "unpin",
            _ => unreachable!(),
        };
        let targeted = !matches!(verb.as_str(), "clear" | "hold");
        let mut payload = Map::new();
        payload.insert("action".to_owned(), json!(wire));
        if targeted {
            if let Some(value) = reference {
                payload.insert("ref".to_owned(), json!(value));
            }
            if let Some(value) = selector {
                payload.insert("selector".to_owned(), json!(value));
            }
        }
        if let Some(label) = string_arg(args, "label") {
            payload.insert("text".to_owned(), json!(label));
        }
        match self.backend.preview_act(Value::Object(payload)) {
            Err(error) => redact_preview(tool_error(format!(
                "Failed to annotate the in-app browser: {error}"
            ))),
            Ok(value) if empty_answer(&value) => tool_error(PREVIEW_EMPTY_ERROR),
            Ok(value) => redact_preview(passthrough_json(value)),
        }
    }

    fn focus_pane(&self, args: &Value) -> String {
        let pane = string_arg(args, "pane")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !PANES.contains(&pane.as_str()) {
            return tool_error(format!("pane must be one of: {}.", PANES.join(", ")));
        }
        let payload = json!({"pane": pane});
        match self.backend.emit("pane.reveal", payload) {
            Err(error) => tool_error(format!("Failed to focus the {pane} pane: {error}")),
            Ok(false) => tool_error("Pane focus is only available in the Hermes desktop app."),
            Ok(true) => json!({"success": true, "pane": pane}).to_string(),
        }
    }

    fn gui_tour(&self, args: &Value) -> String {
        if !self.backend.available() {
            return tool_error("tour is only available in the Hermes desktop app.");
        }
        let action = string_arg(args, "action")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !TOUR_ACTIONS.contains(&action.as_str()) {
            return tool_error(format!(
                "action must be one of: {}.",
                TOUR_ACTIONS.join(", ")
            ));
        }
        let surface = match string_arg(args, "surface") {
            Some(value) if !value.trim().is_empty() => value.trim().to_ascii_lowercase(),
            _ => "app".to_owned(),
        };
        if !TOUR_SURFACES.contains(&surface.as_str()) {
            return tool_error(format!(
                "surface must be one of: {}.",
                TOUR_SURFACES.join(", ")
            ));
        }
        let side = match args.get("side") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => {
                if !TOUR_SIDES.contains(&value.as_str()) {
                    return tool_error(format!("side must be one of: {}.", TOUR_SIDES.join(", ")));
                }
                Some(value.as_str())
            }
            Some(_) => {
                return tool_error(format!("side must be one of: {}.", TOUR_SIDES.join(", ")));
            }
        };
        let preset = match args.get("preset") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => {
                if !TOUR_PRESETS.contains(&value.as_str()) {
                    return tool_error(format!(
                        "preset must be one of: {}.",
                        TOUR_PRESETS.join(", ")
                    ));
                }
                Some(value.as_str())
            }
            Some(_) => {
                return tool_error(format!(
                    "preset must be one of: {}.",
                    TOUR_PRESETS.join(", ")
                ));
            }
        };
        let steps = match args.get("steps") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value),
        };
        if preset.is_some() && steps.is_some() {
            return tool_error("preset picks a built-in tour; pass steps or preset, not both.");
        }
        let selector = string_arg(args, "selector");
        let title = string_arg(args, "title");
        let text = string_arg(args, "text");
        if action == "show"
            && !(selector.is_some_and(|value| !value.is_empty())
                || title.is_some_and(|value| !value.is_empty())
                || text.is_some_and(|value| !value.is_empty()))
        {
            return tool_error("show needs a selector (and/or title/text for the popover).");
        }
        if action == "start" && steps.is_none() && surface != "app" {
            return tool_error(
                "The built-in tour runs on surface='app'; pass steps for a preview tour.",
            );
        }
        let steps_value = match steps {
            Some(Value::Array(items)) => {
                if items.is_empty() {
                    return tool_error(
                        "start needs a non-empty steps array, or no steps for the built-in tour.",
                    );
                }
                for (index, step) in items.iter().enumerate() {
                    let Some(object) = step.as_object() else {
                        return tool_error(format!("steps[{index}] must be an object."));
                    };
                    let has_target = ["selector", "title", "text"].iter().any(|key| {
                        object
                            .get(*key)
                            .and_then(Value::as_str)
                            .is_some_and(|value| !value.is_empty())
                    });
                    if !has_target {
                        return tool_error(format!(
                            "steps[{index}] needs a selector and/or title/text."
                        ));
                    }
                }
                Some(Value::Array(items.clone()))
            }
            Some(_) => {
                return tool_error(
                    "start needs a non-empty steps array, or no steps for the built-in tour.",
                );
            }
            None => None,
        };
        let mut payload = Map::new();
        payload.insert("action".to_owned(), json!(action));
        payload.insert("surface".to_owned(), json!(surface));
        if let Some(value) = selector {
            payload.insert("selector".to_owned(), json!(value));
        }
        if let Some(value) = title {
            payload.insert("title".to_owned(), json!(value));
        }
        if let Some(value) = text {
            payload.insert("text".to_owned(), json!(value));
        }
        if let Some(value) = side {
            payload.insert("side".to_owned(), json!(value));
        }
        if let Some(value) = steps_value {
            payload.insert("steps".to_owned(), value);
        }
        if let Some(value) = args.get("step_index").filter(|value| !value.is_null()) {
            payload.insert("step_index".to_owned(), value.clone());
        }
        if let Some(value) = preset {
            payload.insert("preset".to_owned(), json!(value));
        }
        match self.backend.request("tour", Value::Object(payload)) {
            Err(error) => tool_error(format!("Tour action failed: {error}")),
            Ok(None) => tool_error(
                "The tour request timed out, or no GUI window answered. For surface='preview' open a page in the preview pane first.",
            ),
            Ok(Some(value)) if empty_answer(&value) => tool_error(
                "The tour request timed out, or no GUI window answered. For surface='preview' open a page in the preview pane first.",
            ),
            Ok(Some(value)) => passthrough_json(value),
        }
    }

    fn read_window_below(&self) -> String {
        if !self.backend.available() {
            return tool_error("read_window_below is only available in the Hermes desktop app.");
        }
        match self.backend.read_window_below() {
            Err(error) => tool_error(format!("Failed to read the window below: {error}")),
            Ok(value) if empty_answer(&value) => tool_error(READ_WINDOW_EMPTY_ERROR),
            Ok(value) => passthrough_json(value),
        }
    }

    fn set_theme(&self, args: &Value) -> String {
        if !self.backend.available() {
            return tool_error("set_theme is only available in the Hermes desktop app.");
        }
        let mut values = Map::new();
        for key in ["accent", "mode", "layout"] {
            if let Some(value) = string_arg(args, key)
                && !value.trim().is_empty()
            {
                values.insert(key.to_owned(), json!(value.trim()));
            }
        }
        let picker = match args.get("picker") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => Some(value.clone()),
            Some(_) => {
                return tool_error(format!(
                    "picker must be one of: {}.",
                    THEME_PICKERS.join(", ")
                ));
            }
        };
        if let Some(picker) = picker {
            if !THEME_PICKERS.contains(&picker.as_str()) {
                return tool_error(format!(
                    "picker must be one of: {}.",
                    THEME_PICKERS.join(", ")
                ));
            }
            if !values.is_empty() {
                return tool_error(
                    "picker shows a card for the user to choose; pass picker alone, without values.",
                );
            }
            return match self.backend.request("set_theme", json!({"picker": picker})) {
                Err(error) => tool_error(error),
                Ok(None) => tool_error(
                    "The theme picker closed without an answer, or no GUI window answered.",
                ),
                Ok(Some(value)) => value.to_string(),
            };
        }
        if values.is_empty() {
            return tool_error(
                "Pass at least one of accent, mode or layout, or picker to let the user choose.",
            );
        }
        if let Some(Value::String(mode)) = values.get("mode")
            && !THEME_MODES.contains(&mode.as_str())
        {
            return json!({
                "success": false,
                "error": format!("Unknown mode '{mode}'."),
                "available": THEME_MODES,
            })
            .to_string();
        }
        if let Some(Value::String(accent)) = values.get("accent")
            && let Some(error) = accent_error(accent)
        {
            return error;
        }
        match self.backend.request("set_theme", Value::Object(values)) {
            Err(error) => tool_error(error),
            Ok(None) => tool_error("The theme card timed out, or no GUI window answered."),
            Ok(Some(value)) => value.to_string(),
        }
    }

    fn show_tip(&self, args: &Value) -> String {
        let text = string_arg(args, "text").unwrap_or("").trim().to_owned();
        let selector = string_arg(args, "selector").unwrap_or("").trim().to_owned();
        let title = string_arg(args, "title").unwrap_or("");
        let side = match args.get("side") {
            None | Some(Value::Null) => "",
            Some(Value::String(value)) => value.as_str(),
            Some(_) => {
                return tool_error(format!("side must be one of: {}.", TOUR_SIDES.join(", ")));
            }
        };
        if text.is_empty() {
            return tool_error("tip needs text — the one line the bubble says.");
        }
        if selector.is_empty() {
            return tool_error(
                "tip needs a selector to point at. Call tour(action='targets') to see what's on screen and prefer a target reporting stable: true.",
            );
        }
        if !side.is_empty() && !TOUR_SIDES.contains(&side) {
            return tool_error(format!("side must be one of: {}.", TOUR_SIDES.join(", ")));
        }
        let mut payload = Map::new();
        payload.insert("selector".to_owned(), json!(selector));
        payload.insert("text".to_owned(), json!(text));
        if !title.is_empty() {
            payload.insert("title".to_owned(), json!(title));
        }
        if !side.is_empty() {
            payload.insert("side".to_owned(), json!(side));
        }
        match self.backend.emit("tip.show", Value::Object(payload)) {
            Err(error) => tool_error(format!("Failed to show the tip: {error}")),
            Ok(false) => tool_error("tip is only available in the Hermes desktop app."),
            Ok(true) => json!({"success": true, "selector": selector}).to_string(),
        }
    }
}

fn accent_error(accent: &str) -> Option<String> {
    let valid_hex = accent.len() == 7
        && accent.starts_with('#')
        && accent[1..].chars().all(|ch| ch.is_ascii_hexdigit());
    if ACCENT_SWATCHES.contains(&accent) || accent == THEME_ACCENT || valid_hex {
        return None;
    }
    let mut available: Vec<&str> = ACCENT_SWATCHES.to_vec();
    available.push(THEME_ACCENT);
    Some(
        json!({
            "success": false,
            "error": format!("Unknown accent '{accent}': use a swatch id, 'theme' or #rrggbb."),
            "available": available,
        })
        .to_string(),
    )
}

/// Upstream `_normalize_target`: bare domains get a scheme, localhost gets http, paths/schemes pass.
pub fn normalize_target(raw: &str) -> String {
    let trimmed = raw.trim();
    let trimmed = trimmed.trim_matches('`');
    let value = trimmed.trim();
    if value.is_empty()
        || value.contains("://")
        || value.starts_with('/')
        || value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with('~')
        || value.starts_with("file:")
    {
        return value.to_owned();
    }
    let lower = value.to_ascii_lowercase();
    let local = lower.starts_with("localhost")
        || lower.starts_with("127.0.0.1")
        || lower.starts_with("0.0.0.0")
        || lower.starts_with("[::1]");
    if local {
        let rest = &value[..value.len()];
        let host_len = if lower.starts_with("[::1]") {
            5
        } else if let Some(pos) = value.find([':', '/']) {
            pos
        } else {
            value.len()
        };
        let after = &rest[host_len..];
        let after_ok = after.is_empty()
            || after.starts_with('/')
            || (after.starts_with(':')
                && after[1..].split('/').next().is_some_and(|port| {
                    !port.is_empty() && port.chars().all(|ch| ch.is_ascii_digit())
                }));
        if after_ok {
            return format!("http://{value}");
        }
    }
    // `^[\w.-]+\.[a-z]{2,}(:\d+)?(/.*)?$` case-insensitive.
    let host_part = value.split('/').next().unwrap_or(value);
    let (host, port) = match host_part.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (host_part, None),
    };
    let port_ok =
        port.is_none_or(|port| !port.is_empty() && port.chars().all(|ch| ch.is_ascii_digit()));
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() >= 2
        && port_ok
        && labels.iter().all(|label| {
            !label.is_empty()
                && label
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        })
        && labels
            .last()
            .is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|ch| ch.is_ascii_alphabetic()))
    {
        return format!("https://{value}");
    }
    value.to_owned()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (
                (bytes[index + 1] as char).to_digit(16),
                (bytes[index + 2] as char).to_digit(16),
            )
        {
            out.push((high * 16 + low) as u8);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Resolve a local filesystem target for the directory guard; `None` for remote URLs.
fn local_fs_path(target: &str) -> Option<std::path::PathBuf> {
    let raw = target.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.contains("://") {
        let (scheme, rest) = raw.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        let (authority, path) = match rest.split_once('/') {
            Some((authority, path)) => (authority, format!("/{path}")),
            None => (rest, String::new()),
        };
        let decoded = percent_decode(&path);
        if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
            return Some(std::path::PathBuf::from(format!("//{authority}{decoded}")));
        }
        if decoded.is_empty() {
            return None;
        }
        #[cfg(windows)]
        let decoded = {
            let bytes = decoded.as_bytes();
            if bytes.len() >= 3
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
            {
                decoded[1..].to_owned()
            } else {
                decoded
            }
        };
        return Some(std::path::PathBuf::from(decoded));
    }
    if let Some(rest) = raw.strip_prefix('~') {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        if let Some(home) = home {
            let trimmed = rest.strip_prefix('/').unwrap_or(rest);
            return Some(std::path::PathBuf::from(home).join(trimmed));
        }
    }
    Some(std::path::PathBuf::from(raw))
}

fn is_existing_directory(target: &str) -> bool {
    local_fs_path(target)
        .and_then(|path| std::fs::metadata(path).ok())
        .is_some_and(|metadata| metadata.is_dir())
}

fn read_terminal_definition() -> Value {
    json!({
        "name": READ_TERMINAL_TOOL,
        "description": "Read the in-app terminal pane beside this chat. No args = visible screen + total_lines; page scrollback with start_line (0 = oldest) + count. JSON: {total_lines, start, end, viewport_rows, cursor_row, text}.",
        "parameters": {
            "type": "object",
            "properties": {
                "start_line": {"type": "integer", "description": "0-indexed first line (0 = oldest). Omit for the visible screen."},
                "count": {"type": "integer", "description": "Lines to read from start_line. Defaults to the visible row count."}
            }
        }
    })
}

fn close_terminal_definition() -> Value {
    json!({
        "name": CLOSE_TERMINAL_TOOL,
        "description": "Hide a background process's desktop terminal tab; the process keeps running. Tabs mirror terminal(background=true) runs. This does NOT kill the process — it only drops the tab/view; the output keeps buffering and the user can reopen it from the status stack. Use it to tidy up when a background process's live terminal is no longer worth showing. To actually stop the process, use process(action='kill') instead.",
        "parameters": {
            "type": "object",
            "properties": {
                "process_id": {
                    "type": "string",
                    "description": "The background process's session id (from terminal(background=true) output or process(action='list')) whose tab should be closed."
                }
            },
            "required": ["process_id"]
        }
    })
}

fn desktop_preview_definition() -> Value {
    json!({
        "name": DESKTOP_PREVIEW_TOOL,
        "description": "Open, close, or read the preview pane beside the chat. open: show a web URL (bare domains fine), a localhost dev server, or a file path (HTML renders live) — opens for the current window only. close: dismiss the whole pane, or one tab via url. read: what the pane currently shows — returns {kind, url, title, text, start, end, total_chars}; a Browser tab's text is the rendered page's visible text, paged with start/count (char offsets); a file tab answers identity only (read the file with read_file).",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["open", "close", "read"]},
                "url": {"type": "string", "description": "open: the target. close: one tab (omit for the whole pane)."},
                "label": {"type": "string", "description": "open: optional tab label."},
                "start": {"type": "integer", "description": "read: 0-indexed char offset."},
                "count": {"type": "integer", "description": "read: chars to return (capped per read)."}
            },
            "required": ["action"]
        }
    })
}

fn drive_preview_definition() -> Value {
    json!({
        "name": DRIVE_PREVIEW_TOOL,
        "description": "Use the desktop preview-pane page: log in, fill forms, click through flows. It is the page `desktop_preview` opens. ALWAYS start with action='elements' — it inventories clickable/typable things as refs ('btn-sign-in') with role/label/value; act by ref, not guessed selectors. Refs survive re-renders and only die on navigation (you'll be told they're stale — call elements again). After the first full inventory, actions answer with a DELTA: 'added' in full, 'changed' as ref + moved fields, 'removed'/'rebound' as ref lists ('rebound' needs nothing from you — the ref already follows the rebuilt element). Anything unmentioned is unchanged; do not re-read to check. Input is real (pointer travels, hover menus open). Actions: elements, click, hover (park the pointer — opens dropdowns before clicking in), type (submit=true also presses Enter), scroll, press, strobe (visual flourish only — one call runs a multi-second burst; never loop it), back/forward/reload. Moves draw live and fade; annotate_preview leaves a lasting mark. A printable press on body/html is refused unless allow_shortcut is true. Page text only: desktop_preview action=read. Separate automated browser: browser_* tools.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": DRIVE_ACTIONS, "description": "Start with 'elements'."},
                "ref": {"type": "string", "description": "Element ref from an earlier elements call."},
                "selector": {"type": "string", "description": "CSS selector fallback. Prefer ref."},
                "text": {"type": "string", "description": "type: the text."},
                "submit": {"type": "boolean", "description": "type: press Enter + submit the form after."},
                "key": {"type": "string", "description": "press: key name ('Enter', 'Escape', 'ArrowDown')."},
                "allow_shortcut": {"type": "boolean", "description": "press: allow a printable key on body/html.", "default": false},
                "amount": {"type": "integer", "description": "scroll: pixels (negative = up; default ~one screen)."},
                "to": {"type": "string", "enum": SCROLL_TO, "description": "scroll: jump to top/bottom instead."},
                "max": {"type": "integer", "description": "elements: cap the inventory."},
                "full": {"type": "boolean", "description": "elements: full re-read instead of a delta. Rarely needed."}
            },
            "required": ["action"]
        }
    })
}

fn annotate_preview_definition() -> Value {
    json!({
        "name": ANNOTATE_PREVIEW_TOOL,
        "description": "Highlight preview-pane elements with lasting marks (drive_preview's fade). Point at findings, flag what you're about to change, keep your place. Use the refs from drive_preview action='elements'. add: outline one element (optional short label — a word or two, drawn on the page). hold: freeze the whole visible field, every element outlined and named. remove/clear: take one/all down. Marks follow their element on scroll; navigation clears them.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ANNOTATE_ACTIONS, "default": "add"},
                "ref": {"type": "string", "description": "Ref from drive_preview elements."},
                "selector": {"type": "string", "description": "CSS selector fallback. Prefer ref."},
                "label": {"type": "string", "description": "Optional caption, e.g. 'cheapest'."}
            },
            "required": []
        }
    })
}

fn focus_pane_definition() -> Value {
    json!({
        "name": FOCUS_PANE_TOOL,
        "description": "Show a desktop pane: chat, files, terminal, review (git diff) or sessions. Use when the user asks to see one; for URLs/files use desktop_preview.",
        "parameters": {
            "type": "object",
            "properties": {
                "pane": {"type": "string", "enum": PANES, "description": "Which pane to reveal."}
            },
            "required": ["pane"]
        }
    })
}

fn gui_tour_definition() -> Value {
    let step_schema = json!({
        "type": "object",
        "properties": {
            "selector": {"type": "string", "description": "Element to highlight; omit = centered narration."},
            "title": {"type": "string", "description": "Popover title."},
            "text": {"type": "string", "description": "Popover body."},
            "side": {"type": "string", "enum": TOUR_SIDES, "description": "Popover side; omit to auto-place."}
        }
    });
    json!({
        "name": GUI_TOUR_TOOL,
        "description": "Run a guided desktop GUI tour: dim the screen, highlight elements, add popovers. Surfaces: 'app' (Hermes itself) or 'preview' (the page in the preview pane). A general look around the app is ONE call: action='start' with no steps runs the app's built-in tour (preset 'quick' or 'full', default full). For a custom tour, call action='targets' first — prefer targets marked stable:true (their selectors survive re-renders); re-scan if one stops matching. Then narrate with action='show' (one highlight per call, replaces the last — pair each with a chat message) or hand over with action='start' + steps (user gets Next/Prev; 'next'/'prev' also page it). 'stop' clears. Use for how-does-X-work / where-is-Y walkthroughs.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": TOUR_ACTIONS, "description": "start alone runs the built-in tour; targets first for custom steps."},
                "surface": {"type": "string", "enum": TOUR_SURFACES, "description": "'app' or 'preview'.", "default": "app"},
                "selector": {"type": "string", "description": "show: selector from targets (prefer stable). Omit = centered narration."},
                "title": {"type": "string", "description": "show: popover title."},
                "text": {"type": "string", "description": "show: popover body."},
                "side": {"type": "string", "enum": TOUR_SIDES, "description": "show: popover side; omit to auto-place."},
                "steps": {"type": "array", "items": step_schema, "description": "start: ordered steps; omit for the built-in tour."},
                "preset": {"type": "string", "enum": TOUR_PRESETS, "description": "start without steps: 'quick' (four essentials) or 'full'."},
                "step_index": {"type": "integer", "description": "start: 0-indexed first step."}
            },
            "required": ["action"]
        }
    })
}

fn read_window_below_definition() -> Value {
    json!({
        "name": READ_WINDOW_BELOW_TOOL,
        "description": "Identify the app window behind the Hermes desktop window (what the user is in). JSON: {window: {app, title, bounds, id}, frontmost, platform}. title may be empty when the OS withholds it (noted in `note`); where windows cannot be enumerated at all, {error, platform} says what would fix it — relay that instead of retrying. Metadata only; never captures pixels.",
        "parameters": {"type": "object", "properties": {}}
    })
}

fn set_theme_definition() -> Value {
    json!({
        "name": SET_THEME_TOOL,
        "description": "Change how the Hermes desktop app looks: accent colour, light/dark mode, layout. Pass the values to apply them now; the result says what was applied. Pass picker instead to show the user an accent or layout picker card in the chat and wait for their pick. To reveal ONE pane, use focus_pane instead.",
        "parameters": {
            "type": "object",
            "properties": {
                "accent": {"type": "string", "description": format!("A swatch id ({}), 'theme' for the theme's own accent, or a hex colour '#rrggbb'.", ACCENT_SWATCHES.join(", "))},
                "mode": {"type": "string", "enum": THEME_MODES},
                "layout": {"type": "string", "description": "Layout preset id. Simple mode: sidebar-left, sidebar-right. Advanced mode: default, basic, focus, terminal-deck, quad. The user's saved layouts by id."},
                "picker": {"type": "string", "enum": THEME_PICKERS, "description": "Show that picker card and wait for the user (up to 5 minutes). Pass it alone."}
            }
        }
    })
}

fn show_tip_definition() -> Value {
    json!({
        "name": SHOW_TIP_TOOL,
        "description": "Point at one desktop UI element with a small arrow bubble (no dimming or tour). For when a sentence is clearer with a finger on its subject. Get selectors from tour(action='targets'), prefer stable:true, never guess. One tip at a time (new replaces last); say the same thing in chat too — the bubble is a pointer, not the message. Sparingly: a bubble every turn stops being read.",
        "parameters": {
            "type": "object",
            "properties": {
                "text": {"type": "string", "description": "The one-sentence bubble text."},
                "selector": {"type": "string", "description": "Selector from tour targets."},
                "title": {"type": "string", "description": "Optional heading."},
                "side": {"type": "string", "enum": TOUR_SIDES, "description": "Omit for 'top'; flips at screen edges."}
            },
            "required": ["text", "selector"]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_bare_hosts_and_leaves_paths_alone() {
        assert_eq!(normalize_target("www.cnn.com"), "https://www.cnn.com");
        assert_eq!(normalize_target("localhost:3000"), "http://localhost:3000");
        assert_eq!(normalize_target("`example.com/a`"), "https://example.com/a");
        assert_eq!(normalize_target("https://x.example"), "https://x.example");
        assert_eq!(normalize_target("/tmp/a.html"), "/tmp/a.html");
        assert_eq!(normalize_target("./a.html"), "./a.html");
        assert_eq!(normalize_target("~/a.html"), "~/a.html");
        assert_eq!(normalize_target("   "), "");
        assert_eq!(normalize_target("not a url"), "not a url");
    }

    #[test]
    fn directory_guard_recognizes_plain_and_file_uris() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("Active");
        std::fs::create_dir_all(&folder).unwrap();
        let raw = folder.to_string_lossy().into_owned();
        assert!(is_existing_directory(&raw));
        let path_text = raw.replace('\\', "/").replace(' ', "%20");
        let uri = if path_text.starts_with('/') {
            format!("file://{path_text}")
        } else {
            format!("file:///{path_text}")
        };
        assert!(is_existing_directory(&uri));
        assert!(!is_existing_directory("https://example.com/docs"));
        assert!(!is_existing_directory(
            &temp.path().join("missing").to_string_lossy()
        ));
    }

    #[test]
    fn appearance_switches_default_true_and_honor_false() {
        let temp = tempfile::tempdir().unwrap();
        assert!(tours_enabled(temp.path()));
        assert!(tips_enabled(temp.path()));
        std::fs::write(
            temp.path().join("config.yaml"),
            "display:\n  in_app_tours: false\n  in_app_tips: false\n",
        )
        .unwrap();
        assert!(!tours_enabled(temp.path()));
        assert!(!tips_enabled(temp.path()));
    }
}
