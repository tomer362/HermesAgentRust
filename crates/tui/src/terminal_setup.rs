//! IDE terminal setup and host terminal parity hints.
//!
//! Mirrors `ui-tui/src/lib/terminalSetup.ts` and `terminalParity.ts`: detects
//! VS Code-family terminals (VS Code, Cursor, Windsurf), computes the
//! cross-platform `keybindings.json` path, strips JSONC comments safely,
//! migrates legacy multiline bindings to CSI-u sequences, detects overlapping
//! `when` clauses as conflicts without overwriting user bindings, backs up the
//! existing file before writing, and produces the startup parity hints.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupportedTerminal {
    Vscode,
    Cursor,
    Windsurf,
}

impl SupportedTerminal {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "vscode" => Some(Self::Vscode),
            "cursor" => Some(Self::Cursor),
            "windsurf" => Some(Self::Windsurf),
            _ => None,
        }
    }

    pub fn env_id(self) -> &'static str {
        match self {
            Self::Vscode => "vscode",
            Self::Cursor => "cursor",
            Self::Windsurf => "windsurf",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Vscode => "VS Code",
            Self::Cursor => "Cursor",
            Self::Windsurf => "Windsurf",
        }
    }

    pub fn app_name(self) -> &'static str {
        match self {
            Self::Vscode => "Code",
            Self::Cursor => "Cursor",
            Self::Windsurf => "Windsurf",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalPlatform {
    Macos,
    Linux,
    Windows,
}

impl TerminalPlatform {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "darwin" | "macos" | "mac" => Self::Macos,
            "windows" | "win32" | "win" => Self::Windows,
            _ => Self::Linux,
        }
    }

    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalContext {
    pub is_apple_terminal: bool,
    pub is_remote: bool,
    pub is_tmux: bool,
    pub vscode_like: Option<SupportedTerminal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HintTone {
    Info,
    Warn,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalHint {
    pub key: &'static str,
    pub tone: HintTone,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalSetupResult {
    pub success: bool,
    pub requires_restart: bool,
    pub message: String,
}

const COPY_SEQUENCE: &str = "\x1b[99;13u";
const SHIFT_ENTER_SEQUENCE: &str = "\x1b[13;2u";
const CTRL_ENTER_SEQUENCE: &str = "\x1b[13;5u";
const SUPER_ENTER_SEQUENCE: &str = "\x1b[13;9u";
const LEGACY_MULTILINE_SEQUENCE: &str = "\\\r\n";

fn env_nonempty(env: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub fn is_remote_shell_session(env: impl Fn(&str) -> Option<String>) -> bool {
    env_nonempty(&env, "SSH_CONNECTION").is_some()
        || env_nonempty(&env, "SSH_TTY").is_some()
        || env_nonempty(&env, "SSH_CLIENT").is_some()
}

pub fn detect_vscode_like_terminal(
    env: impl Fn(&str) -> Option<String>,
) -> Option<SupportedTerminal> {
    let askpass = env("VSCODE_GIT_ASKPASS_MAIN")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if env_nonempty(&env, "CURSOR_TRACE_ID").is_some() || askpass.contains("cursor") {
        return Some(SupportedTerminal::Cursor);
    }
    if askpass.contains("windsurf") {
        return Some(SupportedTerminal::Windsurf);
    }
    let term_program = env_nonempty(&env, "TERM_PROGRAM").unwrap_or_default();
    if term_program == "vscode" || env_nonempty(&env, "VSCODE_GIT_IPC_HANDLE").is_some() {
        return Some(SupportedTerminal::Vscode);
    }
    None
}

fn posix_join_owned(base: &str, parts: &[&str]) -> String {
    let mut out = base.trim_end_matches('/').to_owned();
    for part in parts {
        if out.is_empty() {
            out = (*part).to_owned();
        } else {
            out.push('/');
            out.push_str(part);
        }
    }
    out
}

fn windows_join_owned(base: &str, parts: &[&str]) -> String {
    let mut out = base.trim_end_matches(['\\', '/']).to_owned();
    for part in parts {
        if out.is_empty() {
            out = (*part).to_owned();
        } else {
            out.push('\\');
            out.push_str(part);
        }
    }
    out
}

/// Cross-platform VS Code-style config dir. Explicit platform inputs never
/// inherit the host path separators (upstream `getVSCodeStyleConfigDir`).
pub fn get_vscode_style_config_dir(
    app_name: &str,
    platform: TerminalPlatform,
    env: impl Fn(&str) -> Option<String>,
    home_dir: &str,
) -> Option<String> {
    match platform {
        TerminalPlatform::Macos => Some(posix_join_owned(
            home_dir,
            &["Library", "Application Support", app_name, "User"],
        )),
        TerminalPlatform::Windows => {
            let appdata = env_nonempty(&env, "APPDATA")?;
            Some(windows_join_owned(&appdata, &[app_name, "User"]))
        }
        TerminalPlatform::Linux => Some(posix_join_owned(home_dir, &[".config", app_name, "User"])),
    }
}

fn join_keybindings_path(config_dir: &str, platform: TerminalPlatform) -> String {
    match platform {
        TerminalPlatform::Windows => windows_join_owned(config_dir, &["keybindings.json"]),
        _ => posix_join_owned(config_dir, &["keybindings.json"]),
    }
}

fn keybinding(key: &str, command: &str, when: &str, text: &str) -> Value {
    json!({
        "key": key,
        "command": command,
        "when": when,
        "args": { "text": text },
    })
}

const SEND_SEQUENCE: &str = "workbench.action.terminal.sendSequence";
const TERMINAL_FOCUS: &str = "terminalFocus";

fn base_bindings() -> Vec<Value> {
    vec![
        keybinding(
            "shift+enter",
            SEND_SEQUENCE,
            TERMINAL_FOCUS,
            SHIFT_ENTER_SEQUENCE,
        ),
        keybinding(
            "ctrl+enter",
            SEND_SEQUENCE,
            TERMINAL_FOCUS,
            CTRL_ENTER_SEQUENCE,
        ),
        keybinding(
            "cmd+enter",
            SEND_SEQUENCE,
            TERMINAL_FOCUS,
            SUPER_ENTER_SEQUENCE,
        ),
        keybinding("cmd+z", SEND_SEQUENCE, TERMINAL_FOCUS, "\x1b[122;9u"),
        keybinding("shift+cmd+z", SEND_SEQUENCE, TERMINAL_FOCUS, "\x1b[122;10u"),
    ]
}

fn mac_copy_binding() -> Value {
    keybinding(
        "cmd+c",
        SEND_SEQUENCE,
        "terminalFocus && terminalTextSelected",
        COPY_SEQUENCE,
    )
}

pub fn target_bindings(platform: TerminalPlatform) -> Vec<Value> {
    let mut targets = Vec::new();
    if platform == TerminalPlatform::Macos {
        targets.push(mac_copy_binding());
    }
    targets.extend(base_bindings());
    targets
}

/// Strip JSONC comments and trailing commas while preserving comment-like
/// characters inside string literals.
pub fn strip_json_comments(content: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(content.len());
    let mut i = 0;
    while i < len {
        let ch = chars[i];
        if ch == '"' {
            out.push(ch);
            i += 1;
            while i < len {
                let next = chars[i];
                out.push(next);
                i += 1;
                if next == '\\' {
                    if i < len {
                        out.push(chars[i]);
                        i += 1;
                    }
                } else if next == '"' {
                    break;
                }
            }
            continue;
        }
        if ch == '/' && i + 1 < len && chars[i + 1] == '/' {
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && i + 1 < len && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < len && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            if i + 1 < len {
                i += 2;
            } else {
                i = len;
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }
    strip_trailing_commas(&out)
}

fn strip_trailing_commas(content: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(content.len());
    let mut i = 0;
    while i < len {
        let ch = chars[i];
        if ch == '"' {
            out.push(ch);
            i += 1;
            while i < len {
                let next = chars[i];
                out.push(next);
                i += 1;
                if next == '\\' {
                    if i < len {
                        out.push(chars[i]);
                        i += 1;
                    }
                } else if next == '"' {
                    break;
                }
            }
            continue;
        }
        if ch == ',' {
            let mut look = i + 1;
            while look < len && chars[look].is_whitespace() {
                look += 1;
            }
            if look < len && matches!(chars[look], ']' | '}') {
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn binding_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn binding_text(value: &Value) -> Option<&str> {
    value
        .get("args")
        .and_then(|args| args.get("text"))
        .and_then(Value::as_str)
}

fn same_binding(a: &Value, b: &Value) -> bool {
    a.get("key").and_then(Value::as_str) == b.get("key").and_then(Value::as_str)
        && a.get("command").and_then(Value::as_str) == b.get("command").and_then(Value::as_str)
        && a.get("when").and_then(Value::as_str) == b.get("when").and_then(Value::as_str)
        && binding_text(a) == binding_text(b)
}

fn migrate_legacy_bindings(keybindings: &mut [Value]) -> usize {
    let mut migrated = 0;
    for entry in keybindings.iter_mut() {
        let Some(object) = entry.as_object_mut() else {
            continue;
        };
        let key = object.get("key").and_then(Value::as_str).unwrap_or("");
        let replacement = match key {
            "shift+enter" => SHIFT_ENTER_SEQUENCE,
            "ctrl+enter" => CTRL_ENTER_SEQUENCE,
            "cmd+enter" => SUPER_ENTER_SEQUENCE,
            _ => continue,
        };
        if object.get("command").and_then(Value::as_str) != Some(SEND_SEQUENCE) {
            continue;
        }
        if object.get("when").and_then(Value::as_str) != Some(TERMINAL_FOCUS) {
            continue;
        }
        let text = object
            .get("args")
            .and_then(Value::as_object)
            .and_then(|args| args.get("text"))
            .and_then(Value::as_str);
        if text != Some(LEGACY_MULTILINE_SEQUENCE) {
            continue;
        }
        if let Some(args) = object.get_mut("args").and_then(Value::as_object_mut) {
            args.insert("text".to_owned(), json!(replacement));
            migrated += 1;
        }
    }
    migrated
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WhenRequirements {
    forbidden: BTreeSet<String>,
    required: BTreeSet<String>,
}

fn parse_when_requirements(when: &str) -> WhenRequirements {
    let tokens: Vec<char> = when.chars().collect();
    let mut required = BTreeSet::new();
    let mut forbidden = BTreeSet::new();
    let mut i = 0;
    while i < tokens.len() {
        let negated = tokens[i] == '!';
        let start = if negated { i + 1 } else { i };
        let Some(first) = tokens.get(start).copied() else {
            break;
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            i += 1;
            continue;
        }
        let mut end = start + 1;
        while end < tokens.len()
            && (tokens[end].is_ascii_alphanumeric() || tokens[end] == '_' || tokens[end] == '.')
        {
            end += 1;
        }
        let token: String = tokens[start..end].iter().collect();
        if negated {
            forbidden.insert(token);
        } else {
            required.insert(token);
        }
        i = end;
    }
    WhenRequirements {
        forbidden,
        required,
    }
}

fn requirements_contradict(a: &WhenRequirements, b: &WhenRequirements) -> bool {
    a.required.iter().any(|token| b.forbidden.contains(token))
        || b.required.iter().any(|token| a.forbidden.contains(token))
}

fn whens_overlap(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.is_empty() || b.is_empty() {
        return true;
    }
    let left = parse_when_requirements(a);
    let right = parse_when_requirements(b);
    if requirements_contradict(&left, &right) {
        return false;
    }
    left.required
        .iter()
        .any(|token| right.required.contains(token))
}

fn bindings_conflict(existing: &Value, target: &Value) -> bool {
    if binding_field(existing, "key") != binding_field(target, "key") {
        return false;
    }
    let existing_when = binding_field(existing, "when").unwrap_or("");
    let target_when = binding_field(target, "when").unwrap_or("");
    if !whens_overlap(existing_when, target_when) {
        return false;
    }
    !same_binding(existing, target)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeybindingPlanError {
    NotArray,
    Parse(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeybindingPlan {
    pub keybindings: Vec<Value>,
    pub added: usize,
    pub migrated: usize,
    pub has_existing_file: bool,
    pub conflicts: Vec<String>,
}

/// Pure planning step for `/terminal-setup`: parse JSONC, migrate legacy
/// multiline bindings, detect conflicts against the target bindings, and
/// prepend missing bindings in stable order.
pub fn plan_keybindings(
    content: Option<&str>,
    platform: TerminalPlatform,
    _terminal: SupportedTerminal,
) -> Result<KeybindingPlan, KeybindingPlanError> {
    let mut keybindings: Vec<Value> = match content {
        None => Vec::new(),
        Some(raw) => {
            let stripped = strip_json_comments(raw);
            let parsed: Value = serde_json::from_str(&stripped)
                .map_err(|error| KeybindingPlanError::Parse(error.to_string()))?;
            match parsed {
                Value::Array(items) => items,
                _ => return Err(KeybindingPlanError::NotArray),
            }
        }
    };
    let migrated = migrate_legacy_bindings(&mut keybindings);
    let targets = target_bindings(platform);
    let conflicts: Vec<String> = targets
        .iter()
        .filter(|target| {
            keybindings
                .iter()
                .any(|existing| existing.is_object() && bindings_conflict(existing, target))
        })
        .filter_map(|target| binding_field(target, "key").map(str::to_owned))
        .collect();
    let mut added = 0;
    if conflicts.is_empty() {
        for target in targets.iter().rev() {
            let exists = keybindings
                .iter()
                .any(|existing| existing.is_object() && same_binding(existing, target));
            if !exists {
                keybindings.insert(0, target.clone());
                added += 1;
            }
        }
    } else {
        // Keep the migrated list out of the plan when conflicts abort writing.
        keybindings = match content {
            None => Vec::new(),
            Some(raw) => serde_json::from_str(&strip_json_comments(raw)).unwrap_or_default(),
        };
    }
    Ok(KeybindingPlan {
        keybindings,
        added,
        migrated,
        has_existing_file: content.is_some(),
        conflicts,
    })
}

fn should_prompt_for_terminal_setup_with(
    env: &impl Fn(&str) -> Option<String>,
    context: &TerminalContext,
    platform: TerminalPlatform,
    home_dir: &str,
) -> bool {
    let Some(terminal) = context.vscode_like else {
        return false;
    };
    if context.is_remote {
        return false;
    }
    let Some(config_dir) =
        get_vscode_style_config_dir(terminal.app_name(), platform, env, home_dir)
    else {
        return false;
    };
    let path = join_keybindings_path(&config_dir, platform);
    let Ok(content) = std::fs::read_to_string(path) else {
        return true;
    };
    let stripped = strip_json_comments(&content);
    let Ok(Value::Array(bindings)) = serde_json::from_str::<Value>(&stripped) else {
        return true;
    };
    target_bindings(platform).iter().any(|target| {
        !bindings
            .iter()
            .any(|existing| same_binding(existing, target))
    })
}

pub fn configure_terminal_keybindings_with(
    terminal: SupportedTerminal,
    platform: TerminalPlatform,
    env: &impl Fn(&str) -> Option<String>,
    home_dir: &str,
) -> TerminalSetupResult {
    let label = terminal.label();
    if is_remote_shell_session(env) {
        return TerminalSetupResult {
            success: false,
            requires_restart: false,
            message: format!(
                "{label} terminal setup must be run on the local machine, not inside an SSH session."
            ),
        };
    }
    let Some(config_dir) =
        get_vscode_style_config_dir(terminal.app_name(), platform, env, home_dir)
    else {
        return TerminalSetupResult {
            success: false,
            requires_restart: false,
            message: format!("Could not determine {label} settings path on this platform."),
        };
    };
    let keybindings_file = join_keybindings_path(&config_dir, platform);
    if let Err(error) = std::fs::create_dir_all(&config_dir) {
        return TerminalSetupResult {
            success: false,
            requires_restart: false,
            message: format!("Failed to configure {label} terminal shortcuts: {error}"),
        };
    }
    let existing = match std::fs::read_to_string(&keybindings_file) {
        Ok(content) => Some(content),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return TerminalSetupResult {
                success: false,
                requires_restart: false,
                message: format!("Failed to read {label} keybindings: {error}"),
            };
        }
    };
    let plan = match plan_keybindings(existing.as_deref(), platform, terminal) {
        Ok(plan) => plan,
        Err(KeybindingPlanError::NotArray) => {
            return TerminalSetupResult {
                success: false,
                requires_restart: false,
                message: format!(
                    "{label} keybindings.json is not a JSON array: {keybindings_file}"
                ),
            };
        }
        Err(KeybindingPlanError::Parse(error)) => {
            return TerminalSetupResult {
                success: false,
                requires_restart: false,
                message: format!("Failed to read {label} keybindings: {error}"),
            };
        }
    };
    if !plan.conflicts.is_empty() {
        return TerminalSetupResult {
            success: false,
            requires_restart: false,
            message: format!(
                "Existing terminal keybindings would conflict in {keybindings_file}: {}",
                plan.conflicts.join(", ")
            ),
        };
    }
    if plan.added == 0 && plan.migrated == 0 {
        return TerminalSetupResult {
            success: true,
            requires_restart: false,
            message: format!("{label} terminal keybindings already configured."),
        };
    }
    if plan.has_existing_file {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        if let Err(error) = std::fs::copy(
            &keybindings_file,
            format!("{keybindings_file}.backup.{stamp}"),
        ) {
            return TerminalSetupResult {
                success: false,
                requires_restart: false,
                message: format!("Failed to configure {label} terminal shortcuts: {error}"),
            };
        }
    }
    let body = match serde_json::to_string_pretty(&Value::Array(plan.keybindings)) {
        Ok(text) => format!("{text}\n"),
        Err(error) => {
            return TerminalSetupResult {
                success: false,
                requires_restart: false,
                message: format!("Failed to configure {label} terminal shortcuts: {error}"),
            };
        }
    };
    if let Err(error) = std::fs::write(&keybindings_file, body) {
        return TerminalSetupResult {
            success: false,
            requires_restart: false,
            message: format!("Failed to configure {label} terminal shortcuts: {error}"),
        };
    }
    let mut parts = Vec::new();
    if plan.added > 0 {
        parts.push(format!(
            "Added {} {label} terminal keybinding{}",
            plan.added,
            if plan.added == 1 { "" } else { "s" }
        ));
    }
    if plan.migrated > 0 {
        parts.push(format!(
            "migrated {} legacy binding{} to CSI u encoding",
            plan.migrated,
            if plan.migrated == 1 { "" } else { "s" }
        ));
    }
    TerminalSetupResult {
        success: true,
        requires_restart: true,
        message: format!("{} in {keybindings_file}", parts.join(", ")),
    }
}

pub fn configure_detected_terminal_keybindings_with(
    platform: TerminalPlatform,
    env: &impl Fn(&str) -> Option<String>,
    home_dir: &str,
) -> TerminalSetupResult {
    let detected = detect_vscode_like_terminal(env);
    match detected {
        Some(terminal) => configure_terminal_keybindings_with(terminal, platform, env, home_dir),
        None => TerminalSetupResult {
            success: false,
            requires_restart: false,
            message: "No supported IDE terminal detected. Supported: VS Code, Cursor, Windsurf."
                .to_owned(),
        },
    }
}

fn home_dir_from_env(env: &impl Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(home) = env_nonempty(env, "HOME") {
        return PathBuf::from(home);
    }
    if let Some(profile) = env_nonempty(env, "USERPROFILE") {
        return PathBuf::from(profile);
    }
    let drive = env_nonempty(env, "HOMEDRIVE").unwrap_or_default();
    let path = env_nonempty(env, "HOMEPATH").unwrap_or_default();
    if !drive.is_empty() && !path.is_empty() {
        return PathBuf::from(format!("{drive}{path}"));
    }
    PathBuf::from(".")
}

/// Run `/terminal-setup` from the process environment: `target` is `""`/`auto`
/// or one of `vscode|cursor|windsurf`.
pub fn configure_from_env(target: &str) -> TerminalSetupResult {
    let env = |key: &str| std::env::var(key).ok();
    let platform = TerminalPlatform::current();
    let home = home_dir_from_env(&env);
    let home = home.to_string_lossy();
    let target = target.trim().to_ascii_lowercase();
    if target.is_empty() || target == "auto" {
        return configure_detected_terminal_keybindings_with(platform, &env, &home);
    }
    match SupportedTerminal::parse(&target) {
        Some(terminal) => configure_terminal_keybindings_with(terminal, platform, &env, &home),
        None => TerminalSetupResult {
            success: false,
            requires_restart: false,
            message: "Usage: /terminal-setup [auto|vscode|cursor|windsurf]".to_owned(),
        },
    }
}

pub fn detect_terminal_context(env: impl Fn(&str) -> Option<String>) -> TerminalContext {
    let term_program = env("TERM_PROGRAM").unwrap_or_default();
    TerminalContext {
        is_apple_terminal: term_program.trim() == "Apple_Terminal"
            || env_nonempty(&env, "TERM_SESSION_ID").is_some(),
        is_remote: is_remote_shell_session(&env),
        is_tmux: env_nonempty(&env, "TMUX").is_some(),
        vscode_like: detect_vscode_like_terminal(env),
    }
}

/// Pure parity hint list using upstream English copy. `ide_setup_needed`
/// controls the `/terminal-setup` suggestion (callers check the host's
/// keybindings file).
pub fn terminal_parity_hints(
    env: impl Fn(&str) -> Option<String>,
    ide_setup_needed: bool,
) -> Vec<TerminalHint> {
    let context = detect_terminal_context(env);
    let mut hints = Vec::new();
    if let Some(terminal) = context.vscode_like
        && ide_setup_needed
    {
        hints.push(TerminalHint {
            key: "ide-setup",
            tone: HintTone::Info,
            message: format!(
                "Detected {} terminal · run /terminal-setup for best Cmd+Enter / undo parity",
                terminal.env_id()
            ),
        });
    }
    if context.is_apple_terminal {
        hints.push(TerminalHint {
            key: "apple-terminal",
            tone: HintTone::Warn,
            message: "Apple Terminal detected · use /paste for image-only clipboard fallback, and try Ctrl+A / Ctrl+E / Ctrl+U if Cmd+←/→/⌫ gets rewritten".to_owned(),
        });
    }
    if context.is_tmux {
        hints.push(TerminalHint {
            key: "tmux",
            tone: HintTone::Warn,
            message: "tmux detected · clipboard copy/paste uses passthrough when available; allow-passthrough improves OSC52 reliability".to_owned(),
        });
    }
    if context.is_remote {
        hints.push(TerminalHint {
            key: "remote",
            tone: HintTone::Warn,
            message: "SSH session detected · text clipboard can bridge via OSC52, but image clipboard and local screenshot paths still depend on the machine running Hermes".to_owned(),
        });
    }
    hints
}

/// Compute parity hints against the process environment. The IDE setup hint
/// only appears when the detected terminal still needs keybindings written.
pub fn terminal_parity_hints_for_env() -> Vec<TerminalHint> {
    let env = |key: &str| std::env::var(key).ok();
    let context = detect_terminal_context(env);
    let platform = TerminalPlatform::current();
    let home = home_dir_from_env(&env);
    let home = home.to_string_lossy();
    let ide_setup_needed = should_prompt_for_terminal_setup_with(&env, &context, platform, &home);
    terminal_parity_hints(env, ide_setup_needed)
}

/// Host check used by parity hints and tests: true when the detected IDE has
/// no keybindings file, an unparseable one, or is missing target bindings.
pub fn should_prompt_for_terminal_setup(
    platform: TerminalPlatform,
    env: &impl Fn(&str) -> Option<String>,
    home_dir: &str,
) -> bool {
    let context = detect_terminal_context(env);
    should_prompt_for_terminal_setup_with(env, &context, platform, home_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    fn empty_env() -> impl Fn(&str) -> Option<String> {
        env_from(&[])
    }

    #[test]
    fn detects_vscode_family_from_environment() {
        assert_eq!(
            detect_vscode_like_terminal(env_from(&[("CURSOR_TRACE_ID", "x")])),
            Some(SupportedTerminal::Cursor)
        );
        assert_eq!(
            detect_vscode_like_terminal(env_from(&[("VSCODE_GIT_ASKPASS_MAIN", "/tmp/windsurf")])),
            Some(SupportedTerminal::Windsurf)
        );
        assert_eq!(
            detect_vscode_like_terminal(env_from(&[("TERM_PROGRAM", "vscode")])),
            Some(SupportedTerminal::Vscode)
        );
        assert_eq!(detect_vscode_like_terminal(empty_env()), None);
    }

    #[test]
    fn computes_vscode_style_config_dirs_cross_platform() {
        assert_eq!(
            get_vscode_style_config_dir("Code", TerminalPlatform::Macos, empty_env(), "/home/me")
                .as_deref(),
            Some("/home/me/Library/Application Support/Code/User")
        );
        assert_eq!(
            get_vscode_style_config_dir("Code", TerminalPlatform::Linux, empty_env(), "/home/me")
                .as_deref(),
            Some("/home/me/.config/Code/User")
        );
        assert_eq!(
            get_vscode_style_config_dir(
                "Code",
                TerminalPlatform::Windows,
                env_from(&[("APPDATA", r"C:\Users\me\AppData\Roaming")]),
                "/home/me"
            )
            .as_deref(),
            Some(r"C:\Users\me\AppData\Roaming\Code\User")
        );
        assert_eq!(
            get_vscode_style_config_dir("Code", TerminalPlatform::Windows, empty_env(), "/home/me"),
            None
        );
    }

    #[test]
    fn strips_jsonc_comments_and_trailing_commas_preserving_strings() {
        assert_eq!(
            strip_json_comments("// comment\n[{\"key\":\"shift+enter\"}]"),
            "\n[{\"key\":\"shift+enter\"}]"
        );
        assert_eq!(
            strip_json_comments("[{\"key\":\"a\"} // inline\n]"),
            "[{\"key\":\"a\"} \n]"
        );
        assert_eq!(
            strip_json_comments("[/* block */{\"key\":\"a\"}]"),
            "[{\"key\":\"a\"}]"
        );
        let parsed: Value =
            serde_json::from_str(&strip_json_comments("[{\"key\":\"a\"},]")).unwrap();
        assert_eq!(parsed, json!([{"key": "a"}]));
        let parsed: Value =
            serde_json::from_str(&strip_json_comments("[{\"key\":\"a\",}]")).unwrap();
        assert_eq!(parsed, json!([{"key": "a"}]));
        let input = "[{\"key\":\"a\",\"args\":{\"text\":\"// not a comment\",}}]";
        let parsed: Value = serde_json::from_str(&strip_json_comments(input)).unwrap();
        assert_eq!(
            parsed,
            json!([{"key": "a", "args": {"text": "// not a comment"}}])
        );
        assert_eq!(
            strip_json_comments("[{\"key\":\"a\"} /* never closed"),
            "[{\"key\":\"a\"} "
        );
    }

    #[test]
    fn plan_adds_target_bindings_and_migrates_legacy_multiline() {
        let plan = plan_keybindings(None, TerminalPlatform::Macos, SupportedTerminal::Vscode)
            .expect("plan");
        assert_eq!(plan.added, 6);
        assert_eq!(plan.migrated, 0);
        assert!(plan.conflicts.is_empty());
        let text = serde_json::to_string(&plan.keybindings).unwrap();
        assert!(text.contains("cmd+c"));
        assert!(text.contains("terminalTextSelected"));
        assert!(text.contains("\\u001b[99;13u"));
        assert!(text.contains("shift+enter"));
        assert!(text.contains("\\u001b[13;2u"));
        assert!(text.contains("cmd+enter"));
        assert!(text.contains("\\u001b[13;9u"));
        assert!(text.contains("ctrl+enter"));
        assert!(text.contains("\\u001b[13;5u"));
        assert!(text.contains("cmd+z"));

        let linux = plan_keybindings(None, TerminalPlatform::Linux, SupportedTerminal::Vscode)
            .expect("plan");
        assert_eq!(linux.added, 5);
        let text = serde_json::to_string(&linux.keybindings).unwrap();
        assert!(!text.contains("cmd+c"));
        assert!(text.contains("shift+enter"));

        let legacy = json!([{
            "key": "shift+enter",
            "command": SEND_SEQUENCE,
            "when": TERMINAL_FOCUS,
            "args": { "text": "\\\r\n" }
        }])
        .to_string();
        let plan = plan_keybindings(
            Some(&legacy),
            TerminalPlatform::Linux,
            SupportedTerminal::Vscode,
        )
        .expect("plan");
        assert_eq!(plan.migrated, 1);
        assert_eq!(plan.added, 4);
        assert!(plan.keybindings.iter().any(|entry| {
            binding_field(entry, "key") == Some("shift+enter")
                && binding_text(entry) == Some(SHIFT_ENTER_SEQUENCE)
        }));
    }

    #[test]
    fn plan_reports_conflicts_without_adding_bindings() {
        let conflicting = json!([{
            "key": "cmd+z",
            "command": "something.else",
            "when": "terminalFocus",
            "args": { "text": "noop" }
        }])
        .to_string();
        let plan = plan_keybindings(
            Some(&conflicting),
            TerminalPlatform::Macos,
            SupportedTerminal::Cursor,
        )
        .expect("plan");
        assert!(plan.conflicts.contains(&"cmd+z".to_owned()));
        assert_eq!(plan.added, 0);
        assert_eq!(plan.keybindings.len(), 1);

        let global = json!([{"key": "cmd+c", "command": "myExtension.smartCopy"}]).to_string();
        let plan = plan_keybindings(
            Some(&global),
            TerminalPlatform::Macos,
            SupportedTerminal::Vscode,
        )
        .expect("plan");
        assert!(plan.conflicts.contains(&"cmd+c".to_owned()));

        let overlapping = json!([{
            "key": "cmd+c",
            "command": "workbench.action.terminal.copySelection",
            "when": "terminalFocus"
        }])
        .to_string();
        let plan = plan_keybindings(
            Some(&overlapping),
            TerminalPlatform::Macos,
            SupportedTerminal::Vscode,
        )
        .expect("plan");
        assert!(plan.conflicts.contains(&"cmd+c".to_owned()));

        let disjoint = json!([{
            "key": "cmd+c",
            "command": "something.else",
            "when": "terminalFocus && !terminalTextSelected"
        }])
        .to_string();
        let plan = plan_keybindings(
            Some(&disjoint),
            TerminalPlatform::Macos,
            SupportedTerminal::Vscode,
        )
        .expect("plan");
        assert!(plan.conflicts.is_empty());
        assert_eq!(plan.added, 6);
    }

    #[test]
    fn configure_writes_backs_up_rejects_conflicts_and_remote_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_string_lossy().into_owned();
        let env = empty_env();
        let result = configure_terminal_keybindings_with(
            SupportedTerminal::Vscode,
            TerminalPlatform::Linux,
            &env,
            &home,
        );
        assert!(result.success, "{}", result.message);
        assert!(result.requires_restart);
        assert!(
            result
                .message
                .starts_with("Added 5 VS Code terminal keybindings in ")
        );
        let file = dir.path().join(".config/Code/User/keybindings.json");
        assert!(file.exists());
        let written = std::fs::read_to_string(&file).unwrap();
        assert!(written.contains("shift+enter"));
        assert!(written.contains("\\u001b[13;2u"));

        // Second run is already configured and does not create a backup.
        let again = configure_terminal_keybindings_with(
            SupportedTerminal::Vscode,
            TerminalPlatform::Linux,
            &env,
            &home,
        );
        assert!(again.success);
        assert!(!again.requires_restart);
        assert!(again.message.contains("already configured"));

        // A conflicting global binding is refused without overwriting.
        let file_contents = json!([{"key": "cmd+z", "command": "something.else"}]).to_string();
        std::fs::write(&file, &file_contents).unwrap();
        let conflict = configure_terminal_keybindings_with(
            SupportedTerminal::Vscode,
            TerminalPlatform::Linux,
            &env,
            &home,
        );
        assert!(!conflict.success);
        assert!(conflict.message.contains("cmd+z"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), file_contents);

        // Remote sessions refuse before touching the filesystem.
        let remote = configure_terminal_keybindings_with(
            SupportedTerminal::Vscode,
            TerminalPlatform::Linux,
            &env_from(&[("SSH_CONNECTION", "1")]),
            &home,
        );
        assert!(!remote.success);
        assert!(remote.message.contains("local machine"));
        assert!(remote.message.contains("VS Code"));
    }

    #[test]
    fn configure_migrates_and_backs_up_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_string_lossy().into_owned();
        let env = empty_env();
        let config_dir = dir.path().join(".config/Code/User");
        std::fs::create_dir_all(&config_dir).unwrap();
        let file = config_dir.join("keybindings.json");
        let legacy = json!([{
            "key": "ctrl+enter",
            "command": SEND_SEQUENCE,
            "when": TERMINAL_FOCUS,
            "args": { "text": "\\\r\n" }
        }]);
        std::fs::write(&file, legacy.to_string()).unwrap();
        let result = configure_terminal_keybindings_with(
            SupportedTerminal::Vscode,
            TerminalPlatform::Linux,
            &env,
            &home,
        );
        assert!(result.success, "{}", result.message);
        assert!(result.message.contains("Added 4"));
        assert!(result.message.contains("migrated 1 legacy binding"));
        let backups: Vec<_> = std::fs::read_dir(&config_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("keybindings.json.backup.")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        let updated = std::fs::read_to_string(&file).unwrap();
        assert!(updated.contains("\\u001b[13;5u"));
        assert!(!updated.contains("\\u000d"));
    }

    #[test]
    fn detected_setup_and_prompt_check_with_temp_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_string_lossy().into_owned();
        let env = env_from(&[("TERM_PROGRAM", "vscode")]);
        assert!(should_prompt_for_terminal_setup(
            TerminalPlatform::Linux,
            &env,
            &home
        ));
        let result =
            configure_detected_terminal_keybindings_with(TerminalPlatform::Linux, &env, &home);
        assert!(result.success, "{}", result.message);
        assert!(!should_prompt_for_terminal_setup(
            TerminalPlatform::Linux,
            &env,
            &home
        ));
        let none = configure_detected_terminal_keybindings_with(
            TerminalPlatform::Linux,
            &empty_env(),
            &home,
        );
        assert!(!none.success);
        assert!(none.message.contains("No supported IDE terminal detected"));
    }

    #[test]
    fn parity_hints_use_upstream_copy_and_order() {
        let env = env_from(&[
            ("TERM_PROGRAM", "Apple_Terminal"),
            ("TERM_SESSION_ID", "w0t0p0:123"),
            ("SSH_CONNECTION", "1"),
            ("TMUX", "/tmp/tmux-1/default,1,0"),
        ]);
        let hints = terminal_parity_hints(env, false);
        assert_eq!(
            hints.iter().map(|hint| hint.key).collect::<Vec<_>>(),
            vec!["apple-terminal", "tmux", "remote"]
        );
        assert!(hints[0].message.starts_with("Apple Terminal detected"));
        assert!(hints[1].message.starts_with("tmux detected"));
        assert!(hints[2].message.starts_with("SSH session detected"));

        let ide = terminal_parity_hints(env_from(&[("TERM_PROGRAM", "vscode")]), true);
        assert_eq!(ide.len(), 1);
        assert_eq!(ide[0].key, "ide-setup");
        assert!(ide[0].message.contains("Detected vscode terminal"));
        assert!(ide[0].message.contains("/terminal-setup"));
        assert!(terminal_parity_hints(env_from(&[("TERM_PROGRAM", "vscode")]), false).is_empty());
    }

    #[test]
    fn current_platform_parse_and_home_resolution_cover_cross_platform_envs() {
        assert_eq!(TerminalPlatform::parse("darwin"), TerminalPlatform::Macos);
        assert_eq!(TerminalPlatform::parse("win32"), TerminalPlatform::Windows);
        assert_eq!(TerminalPlatform::parse("linux"), TerminalPlatform::Linux);
        assert_eq!(
            home_dir_from_env(&env_from(&[("USERPROFILE", r"C:\Users\ada")])),
            PathBuf::from(r"C:\Users\ada")
        );
        assert_eq!(
            home_dir_from_env(&env_from(&[
                ("HOMEDRIVE", "C:"),
                ("HOMEPATH", r"\Users\ada")
            ])),
            PathBuf::from(r"C:\Users\ada")
        );
    }
}
