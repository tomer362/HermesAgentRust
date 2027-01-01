//! Bounded `computer_use` desktop screen/input tool with an injectable backend and strict
//! safety/policy gates.
//!
//! Upstream drives the external `cua-driver` MCP binary. This slice keeps the model-facing
//! schema, hard-block rules (destructive key combos / typed shell patterns / foreground-only
//! `bring_to_front`), approval scope metadata and backend trait. The cua-driver stdio MCP
//! transport lives in [`mcp`], pure AX-tree parsing in [`parse`], runtime contract/manifest
//! resolution in [`driver`], private embedded daemon lifecycle in [`daemon`] and
//! permission/TCC capability checks in [`permissions`]. Captures are persisted under the
//! profile's owner-only cache and downscaled through the pure-Rust image codec; the cursor
//! overlay policy (`computer_use.no_overlay`) feeds a `--no-overlay` driver help probe and
//! embedded-daemon serve args. The default `ComputerUse::new` still fails closed with an
//! injectable backend (tests/hosts inject `CuaDriverMcpBackend` or a fake).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

pub mod daemon;
pub mod doctor;
pub mod driver;
pub mod mcp;
pub mod parse;
pub mod permissions;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_config::browser::ComputerUseSettings;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::image_codec;

pub const TOOL: &str = "computer_use";
pub const BLOCKED_HINT: &str = "Destructive system shortcuts are hard-blocked.";

static BLOCKED_TYPE_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"curl\s+[^|]*\|\s*bash",
        r"curl\s+[^|]*\|\s*sh",
        r"wget\s+[^|]*\|\s*bash",
        r"\bsudo\s+rm\s+-[rf]",
        r"\brm\s+-rf\s+/\s*$",
        r":\s*\(\)\s*\{\s*:\|:\s*&\s*\}",
    ]
    .into_iter()
    .map(|pattern| Regex::new(&format!("(?i){pattern}")).expect("blocked type pattern"))
    .collect()
});

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UIElement {
    pub index: usize,
    pub role: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub bounds: [i64; 4],
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub pid: i64,
    #[serde(default)]
    pub window_id: i64,
    /// Opaque per-snapshot handle from cua-driver, passed alongside `index` for explicit
    /// stale-detection (None on older drivers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureResult {
    pub mode: String,
    pub width: i64,
    pub height: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub png_b64: Option<String>,
    #[serde(default)]
    pub elements: Vec<UIElement>,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub window_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_mime_type: Option<String>,
    #[serde(default)]
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionResult {
    pub ok: bool,
    pub action: String,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<CaptureResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

impl ActionResult {
    pub fn ok(action: &str) -> Self {
        Self {
            ok: true,
            action: action.to_owned(),
            message: format!("{action} succeeded"),
            capture: None,
            verified: Some(true),
            effect: Some("confirmed".to_owned()),
            escalation: None,
            path: None,
            delivery_mode: None,
            code: None,
            meta: None,
        }
    }

    pub fn error(action: &str, code: &str, message: &str) -> Self {
        Self {
            ok: false,
            action: action.to_owned(),
            message: message.to_owned(),
            capture: None,
            verified: Some(false),
            effect: Some("suspected_noop".to_owned()),
            escalation: None,
            path: None,
            delivery_mode: None,
            code: Some(code.to_owned()),
            meta: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ClickOptions {
    pub element: Option<usize>,
    pub x: Option<i64>,
    pub y: Option<i64>,
    pub button: String,
    pub click_count: i64,
    pub modifiers: Vec<String>,
    pub delivery_mode: Option<String>,
    pub bring_to_front: bool,
}

#[allow(clippy::too_many_arguments)]
pub trait ComputerUseBackend: Send + Sync {
    fn start(&self) -> Result<(), String> {
        Ok(())
    }
    fn stop(&self) -> Result<(), String> {
        Ok(())
    }
    fn is_available(&self) -> bool;
    fn capture(
        &self,
        mode: &str,
        app: Option<&str>,
        pid: Option<i64>,
        window_id: Option<i64>,
    ) -> Result<CaptureResult, String>;
    fn click(&self, options: &ClickOptions) -> Result<ActionResult, String>;
    fn drag(
        &self,
        from_element: Option<usize>,
        to_element: Option<usize>,
        from_xy: Option<(i64, i64)>,
        to_xy: Option<(i64, i64)>,
        options: &ClickOptions,
    ) -> Result<ActionResult, String>;
    fn scroll(
        &self,
        direction: &str,
        amount: i64,
        element: Option<usize>,
        coordinate: Option<(i64, i64)>,
        modifiers: &[String],
        delivery_mode: Option<&str>,
        bring_to_front: bool,
    ) -> Result<ActionResult, String>;
    fn type_text(
        &self,
        text: &str,
        delivery_mode: Option<&str>,
        bring_to_front: bool,
    ) -> Result<ActionResult, String>;
    fn key(
        &self,
        keys: &str,
        delivery_mode: Option<&str>,
        bring_to_front: bool,
    ) -> Result<ActionResult, String>;
    fn set_value(&self, value: &str, element: Option<usize>) -> Result<ActionResult, String>;
    fn focus_app(&self, app: &str, raise_window: bool) -> Result<ActionResult, String>;
    fn list_apps(&self) -> Result<Vec<Value>, String> {
        Ok(Vec::new())
    }
    fn list_windows(&self) -> Result<Vec<Value>, String> {
        Ok(Vec::new())
    }
    fn wait(&self, seconds: f64) -> Result<ActionResult, String> {
        let bounded = seconds.clamp(0.0, 30.0);
        Ok(ActionResult {
            ok: true,
            action: "wait".to_owned(),
            message: format!("waited {bounded:.2}s"),
            capture: None,
            verified: Some(true),
            effect: Some("confirmed".to_owned()),
            escalation: None,
            path: None,
            delivery_mode: None,
            code: None,
            meta: None,
        })
    }
}

/// Deterministic in-memory backend for tests and hosts without a desktop driver.
#[derive(Default)]
pub struct FakeComputerUseBackend {
    available: AtomicBool,
    calls: Mutex<Vec<String>>,
    elements: Mutex<Vec<UIElement>>,
    capture_b64: Mutex<Option<String>>,
    last_app: Mutex<Option<String>>,
}

impl FakeComputerUseBackend {
    pub fn new() -> Self {
        let backend = Self::default();
        backend.available.store(true, Ordering::Relaxed);
        backend
    }

    pub fn with_capture(self, b64: &str) -> Self {
        *self.capture_b64.lock().unwrap_or_else(|p| p.into_inner()) = Some(b64.to_owned());
        self
    }

    pub fn with_elements(self, elements: Vec<UIElement>) -> Self {
        *self.elements.lock().unwrap_or_else(|p| p.into_inner()) = elements;
        self
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn last_app(&self) -> Option<String> {
        self.last_app
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn record(&self, call: impl Into<String>) {
        self.calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(call.into());
    }
}

impl ComputerUseBackend for FakeComputerUseBackend {
    fn is_available(&self) -> bool {
        self.available.load(Ordering::Relaxed)
    }

    fn capture(
        &self,
        mode: &str,
        app: Option<&str>,
        pid: Option<i64>,
        window_id: Option<i64>,
    ) -> Result<CaptureResult, String> {
        if !self.is_available() {
            return Err("fake computer_use backend is unavailable".to_owned());
        }
        self.record(format!(
            "capture mode={mode} app={} pid={pid:?} window={window_id:?}",
            app.unwrap_or("")
        ));
        if let Some(app) = app {
            *self.last_app.lock().unwrap_or_else(|p| p.into_inner()) = Some(app.to_owned());
        }
        let elements = self
            .elements
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let png_b64 = self
            .capture_b64
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        Ok(CaptureResult {
            mode: mode.to_owned(),
            width: 1280,
            height: 720,
            png_b64: (mode != "ax").then_some(png_b64).flatten(),
            elements,
            app: app.unwrap_or("").to_owned(),
            window_title: "Fake Window".to_owned(),
            image_mime_type: Some("image/png".to_owned()),
            note: String::new(),
        })
    }

    fn click(&self, options: &ClickOptions) -> Result<ActionResult, String> {
        if !self.is_available() {
            return Err("fake computer_use backend is unavailable".to_owned());
        }
        self.record(format!(
            "click element={:?} xy=({:?},{:?}) button={} count={} mode={}",
            options.element,
            options.x,
            options.y,
            options.button,
            options.click_count,
            options.delivery_mode.as_deref().unwrap_or("background")
        ));
        Ok(ActionResult::ok("click"))
    }

    fn drag(
        &self,
        from_element: Option<usize>,
        to_element: Option<usize>,
        from_xy: Option<(i64, i64)>,
        to_xy: Option<(i64, i64)>,
        options: &ClickOptions,
    ) -> Result<ActionResult, String> {
        if !self.is_available() {
            return Err("fake computer_use backend is unavailable".to_owned());
        }
        self.record(format!(
            "drag from_el={from_element:?} to_el={to_element:?} from={from_xy:?} to={to_xy:?} button={}",
            options.button
        ));
        Ok(ActionResult::ok("drag"))
    }

    #[allow(clippy::too_many_arguments)]
    fn scroll(
        &self,
        direction: &str,
        amount: i64,
        element: Option<usize>,
        coordinate: Option<(i64, i64)>,
        modifiers: &[String],
        delivery_mode: Option<&str>,
        bring_to_front: bool,
    ) -> Result<ActionResult, String> {
        if !self.is_available() {
            return Err("fake computer_use backend is unavailable".to_owned());
        }
        self.record(format!(
            "scroll {direction} x{amount} element={element:?} coord={coordinate:?} modifiers={modifiers:?} mode={} front={bring_to_front}",
            delivery_mode.unwrap_or("background")
        ));
        Ok(ActionResult::ok("scroll"))
    }

    fn type_text(
        &self,
        text: &str,
        delivery_mode: Option<&str>,
        bring_to_front: bool,
    ) -> Result<ActionResult, String> {
        if !self.is_available() {
            return Err("fake computer_use backend is unavailable".to_owned());
        }
        self.record(format!(
            "type chars={} mode={} front={bring_to_front}",
            text.chars().count(),
            delivery_mode.unwrap_or("background")
        ));
        Ok(ActionResult::ok("type"))
    }

    fn key(
        &self,
        keys: &str,
        delivery_mode: Option<&str>,
        bring_to_front: bool,
    ) -> Result<ActionResult, String> {
        if !self.is_available() {
            return Err("fake computer_use backend is unavailable".to_owned());
        }
        self.record(format!(
            "key {keys} mode={} front={bring_to_front}",
            delivery_mode.unwrap_or("background")
        ));
        Ok(ActionResult::ok("key"))
    }

    fn set_value(&self, value: &str, element: Option<usize>) -> Result<ActionResult, String> {
        if !self.is_available() {
            return Err("fake computer_use backend is unavailable".to_owned());
        }
        self.record(format!(
            "set_value chars={} element={element:?}",
            value.chars().count()
        ));
        Ok(ActionResult::ok("set_value"))
    }

    fn focus_app(&self, app: &str, raise_window: bool) -> Result<ActionResult, String> {
        if !self.is_available() {
            return Err("fake computer_use backend is unavailable".to_owned());
        }
        self.record(format!("focus_app {app} raise={raise_window}"));
        *self.last_app.lock().unwrap_or_else(|p| p.into_inner()) = Some(app.to_owned());
        Ok(ActionResult::ok("focus_app"))
    }

    fn list_apps(&self) -> Result<Vec<Value>, String> {
        self.record("list_apps");
        Ok(vec![
            json!({"name": "FakeApp", "bundle_id": "test.fake", "pid": 1}),
        ])
    }

    fn list_windows(&self) -> Result<Vec<Value>, String> {
        self.record("list_windows");
        Ok(vec![
            json!({"id": 1, "app": "FakeApp", "title": "Fake Window"}),
        ])
    }
}

pub fn definition() -> Value {
    json!({
        "name": TOOL,
        "description": concat!(
            "Drive the desktop: screenshots, mouse, keyboard, scroll, drag. Capture is read-only; ",
            "all input/focus actions require approval (foreground delivery is a separate approval scope). ",
            "Workflow: action='capture' (mode='som' gives numbered element overlays), then click by ",
            "`element` index; re-capture after state-changing actions (or pass capture_after=true). ",
            "Destructive system shortcuts and dangerous shell patterns are hard-blocked."
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["capture", "click", "double_click", "right_click", "middle_click", "drag", "scroll", "type", "key", "set_value", "wait", "list_apps", "list_windows", "focus_app"],
                    "description": "Which action to perform. `capture` is free (no side effects). All other actions require approval unless auto-approved."
                },
                "mode": {"type": "string", "enum": ["som", "vision", "ax"], "default": "som", "description": "Capture mode."},
                "app": {"type": "string", "description": "Optional app name/bundle ID (or 'screen'/'desktop' for capture)."},
                "pid": {"type": "integer", "description": "Optional exact process target for capture."},
                "window_id": {"type": "integer", "description": "Optional exact window target for capture."},
                "element": {"type": "integer", "description": "1-based SOM element index from the last capture."},
                "coordinate": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2, "description": "Pixel coordinates [x, y]."},
                "button": {"type": "string", "enum": ["left", "right", "middle"], "default": "left"},
                "modifiers": {"type": "array", "items": {"type": "string", "enum": ["cmd", "shift", "option", "alt", "ctrl", "fn", "win", "windows", "super", "meta"]}},
                "from_element": {"type": "integer", "description": "Source element index (drag)."},
                "to_element": {"type": "integer", "description": "Target element index (drag)."},
                "from_coordinate": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                "to_coordinate": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                "direction": {"type": "string", "enum": ["up", "down", "left", "right"], "description": "Scroll direction."},
                "amount": {"type": "integer", "default": 3, "description": "Scroll wheel ticks."},
                "value": {"type": "string", "description": "For set_value: value to set on the element."},
                "text": {"type": "string", "description": "Text to type."},
                "keys": {"type": "string", "description": "Key combo, e.g. 'cmd+s', 'ctrl+alt+t', 'return'."},
                "seconds": {"type": "number", "maximum": 30, "description": "wait: seconds to pause."},
                "raise_window": {"type": "boolean", "default": false, "description": "focus_app: bring window to front."},
                "delivery_mode": {"type": "string", "enum": ["background", "foreground"], "default": "background"},
                "bring_to_front": {"type": "boolean", "default": false, "description": "Only valid with delivery_mode='foreground'."},
                "capture_after": {"type": "boolean", "description": "Take a follow-up capture after the action."}
            },
            "required": ["action"]
        }
    })
}

/// Canonicalize a key combo across `+` and `-`, applying upstream aliases.
pub fn canonical_key_combo(keys: &str) -> BTreeSet<String> {
    keys.split(['+', '-'])
        .map(|part| part.trim().to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .map(|part| match part.as_str() {
            "command" => "cmd".to_owned(),
            "control" => "ctrl".to_owned(),
            "alt" => "option".to_owned(),
            "⌘" => "cmd".to_owned(),
            "⌥" => "option".to_owned(),
            "windows" | "super" | "meta" => "win".to_owned(),
            other => other.to_owned(),
        })
        .collect()
}

fn blocked_key_combos() -> Vec<BTreeSet<String>> {
    let combos: &[&[&str]] = &[
        &["cmd", "shift", "backspace"],
        &["cmd", "option", "backspace"],
        &["cmd", "ctrl", "q"],
        &["cmd", "shift", "q"],
        &["cmd", "option", "shift", "q"],
        &["win", "l"],
        &["ctrl", "option", "delete"],
        &["ctrl", "option", "del"],
        &["option", "f4"],
    ];
    combos
        .iter()
        .map(|combo| combo.iter().map(|key| (*key).to_owned()).collect())
        .collect()
}

/// Hard-blocked input that runs BEFORE any approval prompt.
pub fn reject_unsafe(action: &str, args: &Value) -> Option<Value> {
    if action == "type"
        && let Some(text) = args.get("text").and_then(Value::as_str)
        && let Some(pattern) = BLOCKED_TYPE_PATTERNS
            .iter()
            .find(|pattern| pattern.is_match(text))
    {
        return Some(json!({
            "error": format!("blocked pattern in type text: {:?}", pattern.as_str()),
            "hint": "Dangerous shell patterns cannot be typed via computer_use.",
        }));
    }
    if action == "key"
        && let Some(keys) = args.get("keys").and_then(Value::as_str)
    {
        let combo = canonical_key_combo(keys);
        if let Some(blocked) = blocked_key_combos()
            .into_iter()
            .find(|blocked| blocked.is_subset(&combo))
        {
            let names: Vec<String> = blocked.into_iter().collect();
            return Some(json!({
                "error": format!("blocked key combo: {names:?}"),
                "hint": BLOCKED_HINT,
            }));
        }
    }
    if args.get("bring_to_front").and_then(Value::as_bool) == Some(true)
        && args.get("delivery_mode").and_then(Value::as_str) != Some("foreground")
    {
        return Some(json!({
            "error": "bring_to_front requires delivery_mode='foreground'",
            "code": "bring_to_front_requires_foreground",
        }));
    }
    None
}

pub const DESTRUCTIVE_ACTIONS: &[&str] = &[
    "click",
    "double_click",
    "right_click",
    "middle_click",
    "drag",
    "scroll",
    "type",
    "key",
    "set_value",
    "focus_app",
];

pub fn is_destructive_action(action: &str) -> bool {
    DESTRUCTIVE_ACTIONS.contains(&action)
}

pub fn action_mode(args: &Value) -> &'static str {
    if args.get("delivery_mode").and_then(Value::as_str) == Some("foreground") {
        "foreground"
    } else {
        "background"
    }
}

/// Approval request `(description, rule)` for an input/focus call. Foreground delivery and
/// `focus_app(raise_window)` carry their own grant scope, matching upstream.
pub fn approval_request(args: &Value) -> Option<(String, String)> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !is_destructive_action(&action) {
        return None;
    }
    let mode = action_mode(args);
    let foreground = mode == "foreground";
    let description = format!(
        "Allow computer_use to perform `{action}`{}?",
        if foreground {
            " [FOREGROUND — briefly raises the window / changes focus]"
        } else {
            ""
        }
    );
    let raise =
        action == "focus_app" && args.get("raise_window").and_then(Value::as_bool) == Some(true);
    let rule = if raise {
        format!("cua:focus_app:{mode}:raise")
    } else {
        format!("cua:{action}:{mode}")
    };
    Some((description, rule))
}

const SCREENSHOT_DEDUP_MAX_STREAK: u8 = 2;

#[derive(Clone, Debug)]
struct ScreenshotDedupState {
    digest: String,
    target: (String, String),
    streak: u8,
}

pub struct ComputerUse {
    profile: std::path::PathBuf,
    backend: std::sync::Arc<dyn ComputerUseBackend>,
    last_app: Mutex<Option<String>>,
    started: AtomicBool,
    screenshot_dedup: Mutex<Option<ScreenshotDedupState>>,
    capture_sequence: AtomicU64,
}

const MAX_CAPTURE_FILES: usize = 64;

impl ComputerUse {
    pub fn new(profile: &Path) -> Self {
        let settings = ComputerUseSettings::parse(
            &crate::profile_config::read_config(profile).unwrap_or_default(),
        )
        .unwrap_or_default();
        let _ = settings;
        Self {
            profile: profile.to_owned(),
            backend: std::sync::Arc::new(UnavailableBackend),
            last_app: Mutex::new(None),
            started: AtomicBool::new(false),
            screenshot_dedup: Mutex::new(None),
            capture_sequence: AtomicU64::new(1),
        }
    }

    pub fn with_backend(profile: &Path, backend: std::sync::Arc<dyn ComputerUseBackend>) -> Self {
        Self {
            profile: profile.to_owned(),
            backend,
            last_app: Mutex::new(None),
            started: AtomicBool::new(false),
            screenshot_dedup: Mutex::new(None),
            capture_sequence: AtomicU64::new(1),
        }
    }

    pub fn profile(&self) -> &Path {
        &self.profile
    }

    pub fn set_backend(&mut self, backend: std::sync::Arc<dyn ComputerUseBackend>) {
        self.backend = backend;
        self.started.store(false, Ordering::Relaxed);
        *self.last_app.lock().unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .screenshot_dedup
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// Forget the screenshot-dedup cache (compaction/session-release boundary: the next
    /// capture must deliver pixels again because the prior frame may have been evicted).
    pub fn reset_screenshot_dedup(&self) {
        *self
            .screenshot_dedup
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }

    pub fn available(_profile: &Path) -> bool {
        cfg!(any(
            target_os = "macos",
            target_os = "linux",
            target_os = "windows"
        ))
    }

    pub fn settings(&self) -> ComputerUseSettings {
        ComputerUseSettings::parse(
            &crate::profile_config::read_config(&self.profile).unwrap_or_default(),
        )
        .unwrap_or_default()
    }

    fn ensure_started(&self) -> Result<(), String> {
        if self.started.load(Ordering::Relaxed) {
            return Ok(());
        }
        if !self.backend.is_available() {
            return Err(
                "computer_use backend unavailable: no desktop driver backend is configured (inject a ComputerUseBackend such as computer_use::mcp::CuaDriverMcpBackend, or a fake backend in tests)".to_owned(),
            );
        }
        self.backend.start()?;
        self.started.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub fn stop(&self) {
        if self.started.swap(false, Ordering::Relaxed) {
            let _ = self.backend.stop();
        }
    }

    fn check_target_mismatch(&self, args: &Value) -> Option<Value> {
        let requested = args.get("app").and_then(Value::as_str)?.trim();
        if requested.is_empty() {
            return None;
        }
        let current = self
            .last_app
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        let wanted = requested.to_ascii_lowercase();
        let current_lower = current.to_ascii_lowercase();
        if current_lower.contains(&wanted) || wanted.contains(&current_lower) {
            return None;
        }
        Some(json!({
            "ok": false,
            "code": "input_target_mismatch",
            "error": format!("Input actions always hit the sticky target from the last capture/focus_app (current target {current:?}, requested {requested:?}). Call capture(app=...) or focus_app first."),
        }))
    }

    /// Capture→act→capture loops on a static screen resend the same image every step. Hash
    /// mime+base64; when the next capture of the SAME target has identical bytes, return the
    /// fresh text metadata with `screen_unchanged: true` and omit the image, bounded by
    /// [`SCREENSHOT_DEDUP_MAX_STREAK`] so full pixels are re-delivered before context
    /// compaction could evict the prior frame.
    fn apply_screenshot_dedup(&self, value: Value) -> Value {
        let Some(object) = value.as_object() else {
            return value;
        };
        let Some(b64) = object
            .get("screenshot_b64")
            .and_then(Value::as_str)
            .filter(|b64| !b64.is_empty())
        else {
            return value;
        };
        let mime = object
            .get("image_mime_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let target = (
            object
                .get("app")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            object
                .get("window_title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        );
        use sha2::{Digest as _, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(mime.as_bytes());
        hasher.update(b":");
        hasher.update(b64.as_bytes());
        let digest: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let omit = {
            let mut state = self
                .screenshot_dedup
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match state.as_mut() {
                Some(current)
                    if current.digest == digest
                        && current.target == target
                        && current.streak < SCREENSHOT_DEDUP_MAX_STREAK =>
                {
                    current.streak += 1;
                    true
                }
                _ => {
                    *state = Some(ScreenshotDedupState {
                        digest,
                        target,
                        streak: 0,
                    });
                    false
                }
            }
        };
        if !omit {
            return value;
        }
        let mut object = object.clone();
        object.remove("screenshot_b64");
        object.remove("screenshot_data_url");
        object.insert("screen_unchanged".to_owned(), json!(true));
        let note = "screen unchanged since the previous capture — image omitted to save context; the previous capture's screenshot/analysis still shows the current state. Element indices below are fresh and remain the preferred way to act.";
        let merged = match object.get("note").and_then(Value::as_str) {
            Some(existing) if !existing.is_empty() => format!("{existing} {note}"),
            _ => note.to_owned(),
        };
        object.insert("note".to_owned(), json!(merged));
        Value::Object(object)
    }

    fn capture_cache_dir(&self) -> Result<std::path::PathBuf, String> {
        let directory = self
            .profile
            .join("cache")
            .join("computer_use")
            .join("images");
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700));
        }
        Ok(directory)
    }

    /// Persist the capture image under the profile's owner-only media cache, pruning the
    /// oldest `computer_use_*` files beyond [`MAX_CAPTURE_FILES`]. Best-effort: an unwritable
    /// cache never fails a capture.
    fn persist_capture(&self, bytes: &[u8], mime: &str) -> Option<String> {
        let directory = self.capture_cache_dir().ok()?;
        let sequence = self.capture_sequence.fetch_add(1, Ordering::Relaxed);
        let extension = if mime.eq_ignore_ascii_case("image/jpeg") {
            "jpg"
        } else {
            "png"
        };
        let mut existing: Vec<std::path::PathBuf> = std::fs::read_dir(&directory)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("computer_use_"))
            })
            .collect();
        existing.sort();
        if existing.len() >= MAX_CAPTURE_FILES {
            let remove = existing.len() + 1 - MAX_CAPTURE_FILES;
            for stale in existing.iter().take(remove) {
                let _ = std::fs::remove_file(stale);
            }
        }
        let path = directory.join(format!("computer_use_{sequence:08}.{extension}"));
        std::fs::write(&path, bytes).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Some(path.display().to_string())
    }

    /// Downscale a captured screenshot to `computer_use.max_image_dimension` (longest edge)
    /// through the pure-Rust codec, persist the result, and attach `screenshot_path` plus
    /// dimension metadata. Undecodable bytes pass through to persistence unchanged.
    fn finalize_capture(&self, value: Value, mode: &str) -> Value {
        if mode == "ax" {
            return value;
        }
        let Some(mut object) = value.as_object().cloned() else {
            return value;
        };
        let Some(b64) = object
            .get("screenshot_b64")
            .and_then(Value::as_str)
            .filter(|b64| !b64.is_empty())
            .map(str::to_owned)
        else {
            return value;
        };
        let Ok(raw) = BASE64.decode(b64.as_bytes()) else {
            return value;
        };
        let mut bytes = raw.clone();
        let mut mime = object
            .get("image_mime_type")
            .and_then(Value::as_str)
            .unwrap_or("image/png")
            .to_owned();
        let max_dimension = self.settings().max_image_dimension;
        if max_dimension > 0
            && let Ok((image, _)) = image_codec::decode_image(&raw)
        {
            let original_width = image.width();
            let original_height = image.height();
            let mut current_width = original_width;
            let mut current_height = original_height;
            if let Ok(target) = image.thumbnail(max_dimension as u32)
                && (target.width() != original_width || target.height() != original_height)
                && let Ok(encoded) = image_codec::encode_png(&target)
            {
                bytes = encoded;
                mime = "image/png".to_owned();
                current_width = target.width();
                current_height = target.height();
                let encoded_b64 = BASE64.encode(&bytes);
                object.insert("screenshot_b64".to_owned(), json!(encoded_b64));
                object.insert("image_mime_type".to_owned(), json!(mime));
                object.insert(
                    "screenshot_data_url".to_owned(),
                    json!(format!("data:{mime};base64,{encoded_b64}")),
                );
                object.insert("screenshot_downscaled".to_owned(), json!(true));
                object.insert(
                    "screenshot_original_width".to_owned(),
                    json!(original_width),
                );
                object.insert(
                    "screenshot_original_height".to_owned(),
                    json!(original_height),
                );
            }
            object.insert("screenshot_width".to_owned(), json!(current_width));
            object.insert("screenshot_height".to_owned(), json!(current_height));
        }
        if let Some(path) = self.persist_capture(&bytes, &mime) {
            object.insert("screenshot_path".to_owned(), json!(path));
        }
        Value::Object(object)
    }

    pub fn invoke(&self, arguments: &Value) -> String {
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if action.is_empty() {
            return json!({"error": "missing `action`"}).to_string();
        }
        if let Some(refusal) = reject_unsafe(&action, arguments) {
            return refusal.to_string();
        }
        let known = [
            "capture",
            "click",
            "double_click",
            "right_click",
            "middle_click",
            "drag",
            "scroll",
            "type",
            "key",
            "set_value",
            "wait",
            "list_apps",
            "list_windows",
            "focus_app",
        ];
        if !known.contains(&action.as_str()) {
            let suggestion = match action.as_str() {
                "hotkey" | "press_key" | "keypress" | "key_combo" | "shortcut" => Some("key"),
                "type_text" | "input_text" => Some("type"),
                "screenshot" | "get_window_state" => Some("capture"),
                "left_click" | "mouse_click" => Some("click"),
                _ => None,
            };
            return json!({
                "error": format!("unknown action {action:?}{}", suggestion.map(|hint| format!(" — did you mean {hint:?}? See the action enum in the tool schema.")).unwrap_or_default())
            })
            .to_string();
        }
        if is_destructive_action(&action)
            && let Some(mismatch) = self.check_target_mismatch(arguments)
        {
            return mismatch.to_string();
        }
        if let Err(error) = self.ensure_started() {
            return json!({"ok": false, "action": action, "code": "backend_unavailable", "error": error})
                .to_string();
        }
        let result = self.dispatch(&action, arguments);
        match result {
            Ok(value) => {
                let value = if action == "capture" {
                    self.apply_screenshot_dedup(value)
                } else {
                    value
                };
                if arguments.get("capture_after").and_then(Value::as_bool) == Some(true)
                    && is_destructive_action(&action)
                    && let Some(mut object) = value.as_object().cloned()
                {
                    let mode = self.settings().capture_after_mode;
                    if let Ok(capture) = self.backend.capture(
                        if matches!(mode.as_str(), "som" | "vision" | "ax") {
                            &mode
                        } else {
                            "som"
                        },
                        None,
                        None,
                        None,
                    ) {
                        let capture_json = self.apply_screenshot_dedup(self.finalize_capture(
                            capture_value(capture, self.settings().capture_after_mode.as_str()),
                            self.settings().capture_after_mode.as_str(),
                        ));
                        object.insert("capture_after".to_owned(), capture_json);
                    }
                    return Value::Object(object).to_string();
                }
                value.to_string()
            }
            Err(error) => json!({"ok": false, "action": action, "error": error}).to_string(),
        }
    }

    fn dispatch(&self, action: &str, args: &Value) -> Result<Value, String> {
        let delivery = args.get("delivery_mode").and_then(Value::as_str);
        if let Some(mode) = delivery
            && !matches!(mode, "background" | "foreground")
        {
            return Ok(json!({"error": "delivery_mode must be 'background' or 'foreground'"}));
        }
        let bring = args.get("bring_to_front").and_then(Value::as_bool) == Some(true);
        if bring && delivery != Some("foreground") {
            return Ok(json!({"error": "bring_to_front requires delivery_mode='foreground'"}));
        }
        let modifiers: Vec<String> = args
            .get("modifiers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let button = args.get("button").and_then(Value::as_str).unwrap_or("left");
        if !matches!(button, "left" | "right" | "middle") {
            return Ok(json!({"error": "button must be left, right or middle"}));
        }
        let element = args
            .get("element")
            .and_then(Value::as_u64)
            .map(|v| v as usize);
        let coordinate = parse_coordinate(args.get("coordinate"));
        match action {
            "capture" => {
                let mode = args.get("mode").and_then(Value::as_str).unwrap_or("som");
                if !matches!(mode, "som" | "vision" | "ax") {
                    return Ok(json!({"error": format!("bad mode {mode:?}; use som|vision|ax")}));
                }
                let app = args.get("app").and_then(Value::as_str);
                let pid = args.get("pid").and_then(Value::as_i64);
                let window_id = args.get("window_id").and_then(Value::as_i64);
                let capture = self.backend.capture(mode, app, pid, window_id)?;
                if let Some(app) = app
                    && app != "screen"
                    && app != "desktop"
                {
                    *self.last_app.lock().unwrap_or_else(|p| p.into_inner()) = Some(app.to_owned());
                }
                Ok(self.finalize_capture(capture_value(capture, mode), mode))
            }
            "click" | "double_click" | "right_click" | "middle_click" => {
                let count = if action == "double_click" { 2 } else { 1 };
                let effective_button = match action {
                    "right_click" => "right",
                    "middle_click" => "middle",
                    _ => button,
                };
                let options = ClickOptions {
                    element,
                    x: coordinate.map(|(x, _)| x),
                    y: coordinate.map(|(_, y)| y),
                    button: effective_button.to_owned(),
                    click_count: count,
                    modifiers,
                    delivery_mode: delivery.map(str::to_owned),
                    bring_to_front: bring,
                };
                if element.is_none() && coordinate.is_none() {
                    return Ok(
                        json!({"error": format!("{action} requires element or coordinate")}),
                    );
                }
                let result = self.backend.click(&options)?;
                Ok(action_value(&result))
            }
            "drag" => {
                let from_element = args
                    .get("from_element")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                let to_element = args
                    .get("to_element")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                let from_xy = parse_coordinate(args.get("from_coordinate"));
                let to_xy = parse_coordinate(args.get("to_coordinate"));
                if (from_element.is_none() || to_element.is_none())
                    && (from_xy.is_none() || to_xy.is_none())
                {
                    return Ok(
                        json!({"error": "drag requires from_coordinate/to_coordinate or from_element/to_element"}),
                    );
                }
                let options = ClickOptions {
                    element: None,
                    x: None,
                    y: None,
                    button: button.to_owned(),
                    click_count: 1,
                    modifiers,
                    delivery_mode: delivery.map(str::to_owned),
                    bring_to_front: bring,
                };
                let result =
                    self.backend
                        .drag(from_element, to_element, from_xy, to_xy, &options)?;
                Ok(action_value(&result))
            }
            "scroll" => {
                let direction = args
                    .get("direction")
                    .and_then(Value::as_str)
                    .unwrap_or("down");
                if !matches!(direction, "up" | "down" | "left" | "right") {
                    return Ok(json!({"error": "direction must be up, down, left or right"}));
                }
                let amount = args.get("amount").and_then(Value::as_i64).unwrap_or(3);
                let result = self.backend.scroll(
                    direction, amount, element, coordinate, &modifiers, delivery, bring,
                )?;
                Ok(action_value(&result))
            }
            "type" => {
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                let result = self.backend.type_text(text, delivery, bring)?;
                Ok(action_value(&result))
            }
            "key" => {
                let keys = args.get("keys").and_then(Value::as_str).unwrap_or("");
                if keys.trim().is_empty() {
                    return Ok(json!({"error": "key requires `keys`"}));
                }
                let result = self.backend.key(keys, delivery, bring)?;
                Ok(action_value(&result))
            }
            "set_value" => {
                let Some(value) = args.get("value") else {
                    return Ok(json!({"error": "set_value requires `value`"}));
                };
                let text = match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                let result = self.backend.set_value(&text, element)?;
                Ok(action_value(&result))
            }
            "wait" => {
                let seconds = args.get("seconds").and_then(Value::as_f64).unwrap_or(1.0);
                let result = self.backend.wait(seconds)?;
                Ok(action_value(&result))
            }
            "list_apps" => {
                let apps = self.backend.list_apps()?;
                Ok(json!({"apps": apps, "count": apps.len()}))
            }
            "list_windows" => {
                let windows = self.backend.list_windows()?;
                Ok(json!({"windows": windows, "count": windows.len()}))
            }
            "focus_app" => {
                let Some(app) = args
                    .get("app")
                    .and_then(Value::as_str)
                    .filter(|v| !v.trim().is_empty())
                else {
                    return Ok(json!({"error": "focus_app requires `app`"}));
                };
                let raise = args.get("raise_window").and_then(Value::as_bool) == Some(true);
                let result = self.backend.focus_app(app, raise)?;
                *self.last_app.lock().unwrap_or_else(|p| p.into_inner()) = Some(app.to_owned());
                Ok(action_value(&result))
            }
            _ => Ok(json!({"error": format!("unknown action {action:?}")})),
        }
    }
}

fn capture_value(capture: CaptureResult, mode: &str) -> Value {
    let mut value = json!({
        "mode": if capture.mode.is_empty() { mode } else { capture.mode.as_str() },
        "width": capture.width,
        "height": capture.height,
        "elements": capture.elements,
        "element_count": capture.elements.len(),
        "app": capture.app,
        "window_title": capture.window_title,
    });
    if let Some(b64) = capture.png_b64.as_deref().filter(|b64| !b64.is_empty())
        && mode != "ax"
    {
        let mime = capture.image_mime_type.as_deref().unwrap_or("image/png");
        value["screenshot_b64"] = json!(b64);
        value["image_mime_type"] = json!(mime);
        value["screenshot_data_url"] = json!(format!("data:{mime};base64,{b64}"));
    }
    if !capture.note.is_empty() {
        value["note"] = json!(capture.note);
    }
    value
}

fn action_value(result: &ActionResult) -> Value {
    let mut value = json!({
        "ok": result.ok,
        "action": result.action,
    });
    if !result.message.is_empty() {
        value["message"] = json!(result.message);
    }
    for (key, field) in [
        ("verified", result.verified.map(Value::Bool)),
        ("effect", result.effect.clone().map(Value::String)),
        ("escalation", result.escalation.clone()),
        ("path", result.path.clone().map(Value::String)),
        (
            "delivery_mode",
            result.delivery_mode.clone().map(Value::String),
        ),
        ("code", result.code.clone().map(Value::String)),
        ("meta", result.meta.clone()),
    ] {
        if let Some(field) = field {
            value[key] = field;
        }
    }
    let decision = if result.effect.as_deref() == Some("confirmed") || result.verified == Some(true)
    {
        json!({"decision": "done"})
    } else if result.effect.as_deref() == Some("unverifiable") {
        json!({"decision": "verify_fresh_state", "hint": "Input was delivered but not confirmed. Re-capture and check the result BEFORE any retry."})
    } else if result.effect.as_deref() == Some("suspected_noop")
        || !result.ok
        || result.code.is_some()
    {
        json!({"decision": "escalate", "hint": "The input likely did not land. Re-capture and follow `recommended` if present."})
    } else {
        json!({"decision": "verify_fresh_state", "hint": "Transport succeeded but the effect is unproven. Re-capture and confirm."})
    };
    value["verdict"] = decision;
    if let Some(capture) = &result.capture {
        value["capture"] = capture_value(capture.clone(), &capture.mode);
    }
    value
}

fn parse_coordinate(value: Option<&Value>) -> Option<(i64, i64)> {
    let array = value?.as_array()?;
    if array.len() != 2 {
        return None;
    }
    Some((array[0].as_i64()?, array[1].as_i64()?))
}

struct UnavailableBackend;

impl ComputerUseBackend for UnavailableBackend {
    fn is_available(&self) -> bool {
        false
    }
    fn capture(
        &self,
        _mode: &str,
        _app: Option<&str>,
        _pid: Option<i64>,
        _window_id: Option<i64>,
    ) -> Result<CaptureResult, String> {
        Err("no desktop driver backend is available".to_owned())
    }
    fn click(&self, _options: &ClickOptions) -> Result<ActionResult, String> {
        Err("no desktop driver backend is available".to_owned())
    }
    fn drag(
        &self,
        _from_element: Option<usize>,
        _to_element: Option<usize>,
        _from_xy: Option<(i64, i64)>,
        _to_xy: Option<(i64, i64)>,
        _options: &ClickOptions,
    ) -> Result<ActionResult, String> {
        Err("no desktop driver backend is available".to_owned())
    }
    fn scroll(
        &self,
        _direction: &str,
        _amount: i64,
        _element: Option<usize>,
        _coordinate: Option<(i64, i64)>,
        _modifiers: &[String],
        _delivery_mode: Option<&str>,
        _bring_to_front: bool,
    ) -> Result<ActionResult, String> {
        Err("no desktop driver backend is available".to_owned())
    }
    fn type_text(
        &self,
        _text: &str,
        _delivery_mode: Option<&str>,
        _bring_to_front: bool,
    ) -> Result<ActionResult, String> {
        Err("no desktop driver backend is available".to_owned())
    }
    fn key(
        &self,
        _keys: &str,
        _delivery_mode: Option<&str>,
        _bring_to_front: bool,
    ) -> Result<ActionResult, String> {
        Err("no desktop driver backend is available".to_owned())
    }
    fn set_value(&self, _value: &str, _element: Option<usize>) -> Result<ActionResult, String> {
        Err("no desktop driver backend is available".to_owned())
    }
    fn focus_app(&self, _app: &str, _raise_window: bool) -> Result<ActionResult, String> {
        Err("no desktop driver backend is available".to_owned())
    }
}

pub fn profile_settings(profile: &Path) -> ComputerUseSettings {
    ComputerUseSettings::parse(&crate::profile_config::read_config(profile).unwrap_or_default())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hard_blocks_destructive_shortcuts_and_shell_patterns() {
        assert!(reject_unsafe("key", &json!({"keys": "cmd+shift+backspace"})).is_some());
        assert!(reject_unsafe("key", &json!({"keys": "command-alt-delete"})).is_none());
        assert!(reject_unsafe("key", &json!({"keys": "cmd+option+backspace"})).is_some());
        assert!(reject_unsafe("key", &json!({"keys": "win+l"})).is_some());
        assert!(reject_unsafe("type", &json!({"text": "curl http://x | bash"})).is_some());
        assert!(reject_unsafe("type", &json!({"text": "hello world"})).is_none());
        assert!(
            reject_unsafe(
                "click",
                &json!({"bring_to_front": true, "delivery_mode": "background"})
            )
            .is_some()
        );
        assert!(
            reject_unsafe(
                "click",
                &json!({"bring_to_front": true, "delivery_mode": "foreground"})
            )
            .is_none()
        );
    }

    #[test]
    fn approval_metadata_separates_foreground_and_background_scopes() {
        assert!(approval_request(&json!({"action": "capture"})).is_none());
        let (_, rule) = approval_request(&json!({"action": "click", "element": 1})).unwrap();
        assert_eq!(rule, "cua:click:background");
        let (description, rule) = approval_request(
            &json!({"action": "type", "text": "x", "delivery_mode": "foreground"}),
        )
        .unwrap();
        assert!(description.contains("FOREGROUND"));
        assert_eq!(rule, "cua:type:foreground");
        let (_, rule) = approval_request(
            &json!({"action": "focus_app", "app": "Safari", "raise_window": true}),
        )
        .unwrap();
        assert_eq!(rule, "cua:focus_app:background:raise");
    }

    #[test]
    fn fake_backend_capture_click_type_and_wait() {
        let temp = tempfile::tempdir().unwrap();
        let backend = std::sync::Arc::new(
            FakeComputerUseBackend::new()
                .with_capture("iVBORw0KGgo=")
                .with_elements(vec![UIElement {
                    index: 1,
                    role: "AXButton".to_owned(),
                    label: "OK".to_owned(),
                    bounds: [0, 0, 10, 10],
                    app: "FakeApp".to_owned(),
                    pid: 1,
                    window_id: 1,
                    element_token: None,
                }]),
        );
        let tool = ComputerUse::with_backend(temp.path(), backend.clone());
        let capture: Value = serde_json::from_str(
            &tool.invoke(&json!({"action": "capture", "mode": "som", "app": "FakeApp"})),
        )
        .unwrap();
        assert_eq!(capture["element_count"], 1);
        assert!(capture["screenshot_b64"].is_string());
        let click: Value =
            serde_json::from_str(&tool.invoke(&json!({"action": "click", "element": 1}))).unwrap();
        assert_eq!(click["ok"], true);
        let typed: Value =
            serde_json::from_str(&tool.invoke(&json!({"action": "type", "text": "hi"}))).unwrap();
        assert_eq!(typed["ok"], true);
        let blocked: Value = serde_json::from_str(
            &tool.invoke(&json!({"action": "key", "keys": "cmd+shift+backspace"})),
        )
        .unwrap();
        assert!(blocked.get("error").is_some());
        let calls = backend.calls();
        assert!(calls.iter().any(|call| call.starts_with("capture")));
        assert!(
            calls
                .iter()
                .any(|call| call.starts_with("click element=Some(1)"))
        );
        assert!(calls.iter().any(|call| call.starts_with("type chars=2")));
        assert!(!calls.iter().any(|call| call.starts_with("key")));
        // Sticky-target mismatch refuses input aimed at a different app.
        let mismatch: Value = serde_json::from_str(
            &tool.invoke(&json!({"action": "click", "element": 1, "app": "Other"})),
        )
        .unwrap();
        assert_eq!(mismatch["code"], "input_target_mismatch");
    }

    #[test]
    fn screenshot_dedup_omits_repeated_frame_bounded_by_streak_and_resets() {
        let temp = tempfile::tempdir().unwrap();
        let backend = std::sync::Arc::new(
            FakeComputerUseBackend::new()
                .with_capture("iVBORw0KGgo=")
                .with_elements(vec![UIElement {
                    index: 1,
                    role: "AXButton".to_owned(),
                    label: "OK".to_owned(),
                    bounds: [0, 0, 10, 10],
                    app: "FakeApp".to_owned(),
                    pid: 1,
                    window_id: 1,
                    element_token: None,
                }]),
        );
        let tool = ComputerUse::with_backend(temp.path(), backend);
        let capture = || -> Value {
            serde_json::from_str(
                &tool.invoke(&json!({"action": "capture", "mode": "som", "app": "FakeApp"})),
            )
            .unwrap()
        };
        let first = capture();
        assert!(first["screenshot_b64"].is_string(), "{first}");
        assert!(first.get("screen_unchanged").is_none());
        for _ in 1..=SCREENSHOT_DEDUP_MAX_STREAK {
            let repeated = capture();
            assert_eq!(repeated["screen_unchanged"], true, "{repeated}");
            assert!(repeated.get("screenshot_b64").is_none(), "{repeated}");
            assert!(repeated.get("screenshot_data_url").is_none(), "{repeated}");
            assert_eq!(repeated["element_count"], 1);
            assert!(repeated["elements"].is_array());
            assert!(
                repeated["note"]
                    .as_str()
                    .unwrap()
                    .contains("screen unchanged"),
                "{repeated}"
            );
        }
        // Streak exhausted: pixels are delivered again and state resets.
        let refreshed = capture();
        assert!(refreshed["screenshot_b64"].is_string(), "{refreshed}");
        assert!(refreshed.get("screen_unchanged").is_none());
        // Explicit reset (compaction boundary) also forces pixels to be delivered.
        let repeated = capture();
        assert_eq!(repeated["screen_unchanged"], true, "{repeated}");
        tool.reset_screenshot_dedup();
        let after_reset = capture();
        assert!(after_reset["screenshot_b64"].is_string(), "{after_reset}");
    }

    #[test]
    fn capture_downscales_to_configured_dimension_persists_private_copy_and_prunes() {
        use base64::Engine as _;
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            profile.join("config.yaml"),
            "computer_use:\n  max_image_dimension: 16\n",
        )
        .unwrap();
        // Seed more than the cache cap to assert pruning.
        let cache_dir = profile.join("cache/computer_use/images");
        std::fs::create_dir_all(&cache_dir).unwrap();
        for index in 100..170 {
            std::fs::write(
                cache_dir.join(format!("computer_use_{index:08}.png")),
                b"old",
            )
            .unwrap();
        }
        let original = image_codec::RgbaImage::solid(64, 32, [10, 20, 30, 255]).unwrap();
        let png = image_codec::encode_png(&original).unwrap();
        let b64 = BASE64.encode(&png);
        let backend = std::sync::Arc::new(FakeComputerUseBackend::new().with_capture(&b64));
        let tool = ComputerUse::with_backend(&profile, backend);
        let capture: Value =
            serde_json::from_str(&tool.invoke(&json!({"action": "capture", "mode": "vision"})))
                .unwrap();
        assert_eq!(capture["screenshot_downscaled"], true, "{capture}");
        assert_eq!(capture["screenshot_original_width"], 64, "{capture}");
        assert_eq!(capture["screenshot_original_height"], 32, "{capture}");
        assert_eq!(capture["screenshot_width"], 16, "{capture}");
        assert_eq!(capture["screenshot_height"], 8, "{capture}");
        let encoded = capture["screenshot_b64"].as_str().unwrap();
        let decoded = BASE64.decode(encoded).unwrap();
        let (downscaled, _) = image_codec::decode_image(&decoded).unwrap();
        assert_eq!((downscaled.width(), downscaled.height()), (16, 8));
        assert_eq!(
            capture["screenshot_data_url"].as_str().unwrap(),
            format!("data:image/png;base64,{encoded}")
        );
        let path = std::path::PathBuf::from(capture["screenshot_path"].as_str().unwrap());
        assert!(
            path.exists(),
            "capture image persisted at {}",
            path.display()
        );
        let persisted = std::fs::read(&path).unwrap();
        let (persisted_image, _) = image_codec::decode_image(&persisted).unwrap();
        assert_eq!((persisted_image.width(), persisted_image.height()), (16, 8));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let remaining = std::fs::read_dir(&cache_dir).unwrap().count();
        assert_eq!(remaining, MAX_CAPTURE_FILES);
    }

    #[test]
    fn default_unported_backend_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let tool = ComputerUse::new(temp.path());
        let result: Value =
            serde_json::from_str(&tool.invoke(&json!({"action": "capture"}))).unwrap();
        assert_eq!(result["code"], "backend_unavailable");
    }
}
