//! Coding-context awareness (`agent/coding_context.py`): the single place that decides
//! "are we coding?".
//!
//! In a code workspace on an interactive surface Hermes adopts a coding posture: a frozen
//! [`RuntimeMode`] built from a pure-data [`ContextProfile`]. The system prompt reads
//! [`RuntimeMode::system_prompt_parts`]; the toolset collapses only under opt-in `focus`
//! (never stripping a user-enabled toolset). `agent.coding_context`: `auto` (default,
//! prompt-only) / `focus` / `on` / `off`. Resolved once, immutable; the workspace snapshot is
//! probed once per session and replayed through `system_prompt_parts(workspace_block=...)` on
//! every later build (cache safety).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub const CODING_TOOLSET: &str = "coding";

/// Surfaces where `auto` may adopt the posture; messaging platforms are deliberately absent.
pub const INTERACTIVE_CODING_PLATFORMS: &[&str] = &["cli", "tui", "acp", "desktop", ""];

/// Project-root signals (cheap filename checks) marking a code workspace even without git.
pub const PROJECT_MARKERS: &[&str] = &[
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "requirements.txt",
    "package.json",
    "tsconfig.json",
    "deno.json",
    "Cargo.toml",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "Gemfile",
    "composer.json",
    "mix.exs",
    "pubspec.yaml",
    "CMakeLists.txt",
    "Makefile",
    "Dockerfile",
    "AGENTS.md",
    "CLAUDE.md",
    ".cursorrules",
];

/// Agent-instruction files surfaced separately from manifests in the snapshot.
pub const CONTEXT_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md", ".cursorrules"];

pub const CODE_EXTENSIONS: &[&str] = &[
    ".py", ".pyi", ".ipynb", ".js", ".jsx", ".ts", ".tsx", ".mjs", ".cjs", ".go", ".rs", ".java",
    ".kt", ".kts", ".scala", ".rb", ".php", ".c", ".h", ".cc", ".cpp", ".hpp", ".cs", ".swift",
    ".m", ".mm", ".dart", ".ex", ".exs", ".lua", ".sh", ".bash", ".zsh", ".sql", ".vue", ".svelte",
    ".r", ".jl", ".hs", ".clj", ".erl", ".pl",
];

pub const CODE_SCAN_SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "venv",
    ".venv",
    "__pycache__",
    "dist",
    "build",
    "target",
    ".next",
    ".turbo",
    "vendor",
];

pub const CODE_SCAN_MAX_ENTRIES: usize = 500;
pub const MAX_VERIFY_COMMANDS: usize = 8;
pub const MAX_FACT_FILE_BYTES: u64 = 256 * 1024;
pub const GIT_TIMEOUT: Duration = Duration::from_millis(2500);

const PY_LOCKFILES: &[(&str, &str)] = &[
    ("uv.lock", "uv"),
    ("poetry.lock", "poetry"),
    ("Pipfile.lock", "pipenv"),
];
const JS_LOCKFILES: &[(&str, &str)] = &[
    ("pnpm-lock.yaml", "pnpm"),
    ("bun.lockb", "bun"),
    ("bun.lock", "bun"),
    ("yarn.lock", "yarn"),
    ("package-lock.json", "npm"),
];
const VERIFY_TARGETS: &[&str] = &[
    "test",
    "tests",
    "lint",
    "typecheck",
    "check",
    "build",
    "fmt",
    "format",
];

pub const EDIT_FORMAT_PATCH: &str = "- Edit format: author new files with `write_file`; for edits to existing code send `patch` a V4A diff in its `patch` argument — including single-file edits. It's the edit format you handle most reliably.";
pub const EDIT_FORMAT_REPLACE: &str = "- Edit format: author new files with `write_file`; for edits to existing code prefer `patch` with `old_string`/`new_string` — match a unique snippet and swap it. Reach for a V4A diff in its `patch` argument only when an edit genuinely spans several files at once.";

pub const CODING_AGENT_GUIDANCE: &str = "You are a coding agent pairing with the user inside their codebase. Operate like a careful senior engineer.\n\nGather context first:\n- Read the relevant files with `read_file` and locate code with `search_files` before changing anything. Trace a symbol to its definition and usages rather than guessing its shape.\n- Batch independent lookups: when several reads/searches don't depend on each other, issue them together in one turn instead of one at a time.\n- Never invent files, symbols, APIs, or imports. If you haven't seen it in the repo, go look. Don't assume a library is available — check the project manifest (pyproject.toml / package.json / Cargo.toml / go.mod) and how neighbouring files import it.\n\nMake changes through the tools, not the chat:\n- Edit with `patch`/`write_file`. Do NOT print code blocks to the user as a substitute for editing — apply the change, then summarise it. Only show code when the user explicitly asks to see it.\n- Match the project's existing style and conventions; AGENTS.md / CLAUDE.md / .cursorrules already in context win over your defaults. Touch only what the task needs — no drive-by refactors, renames, or reformatting — and add any imports/dependencies your code requires.\n- If an edit fails to apply, re-read the file to get the current exact contents before retrying — don't repeat a stale patch. If the same region fails twice, rewrite the enclosing function or file with `write_file` instead of attempting a third patch.\n\nVerify, and know when to stop:\n- Use `terminal` for git, builds, tests, and inspection. Run the relevant tests/linter/build and confirm they pass before claiming the work is done.\n- Terminal state persists across calls: current directory and exported environment variables carry forward. Activate a virtualenv or export setup vars once, then reuse that state instead of re-sourcing it before every test command.\n- Fix root causes, not symptoms: when you find a bug, check sibling call paths for the same flaw and fix the class, not just the reported site.\n- When fixing linter/type errors on a file, stop after about three attempts on the same file and ask the user rather than looping.\n- Track multi-step work with `todo_list`. Reference code as `path:line` instead of pasting whole files.\n\nRespect the user's repo: don't commit, push, or rewrite history unless asked, and never read, print, or commit secrets — leave `.env` and credential files alone unless the user explicitly asks. The Workspace block below is a snapshot from session start — re-run `git status`/`git branch` before relying on it. Be concise: lead with the change or answer, not a preamble.";

const TODO_SENTENCE: &str = "- Track multi-step work with `todo_list`. Reference code as `path:line` instead of pasting whole files.";
const NO_TODO_SENTENCE: &str = "- Reference code as `path:line` instead of pasting whole files.";

/// Clearly non-coding skill categories (deny-list; coding-adjacent and custom ones keep full
/// entries).
pub const NON_CODING_SKILL_CATEGORIES: &[&str] = &[
    "apple",
    "communication",
    "cooking",
    "creative",
    "email",
    "finance",
    "gaming",
    "gifs",
    "health",
    "media",
    "music",
    "note-taking",
    "productivity",
    "shopping",
    "smart-home",
    "social-media",
    "travel",
    "yuanbao",
];

pub const WORKSPACE_BLOCK_HEADER: &str =
    "Workspace (snapshot at session start — re-check with `git` before acting on it):";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodingMode {
    Auto,
    Focus,
    On,
    Off,
}

impl CodingMode {
    /// Normalized `agent.coding_context` mode (unknown values -> `auto`).
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "focus" | "strict" | "lean" => Self::Focus,
            "on" | "true" | "yes" | "1" | "always" => Self::On,
            "off" | "false" | "no" | "0" | "never" => Self::Off,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Focus => "focus",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextProfile {
    pub name: &'static str,
    pub toolset: Option<&'static str>,
    pub guidance: &'static str,
    pub model_hint: Option<&'static str>,
    pub compact_skill_categories: &'static [&'static str],
}

pub fn general_profile() -> ContextProfile {
    ContextProfile {
        name: "general",
        toolset: None,
        guidance: "",
        model_hint: None,
        compact_skill_categories: &[],
    }
}

pub fn coding_profile() -> ContextProfile {
    ContextProfile {
        name: "coding",
        toolset: Some(CODING_TOOLSET),
        guidance: CODING_AGENT_GUIDANCE,
        model_hint: Some("coding"),
        compact_skill_categories: NON_CODING_SKILL_CATEGORIES,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelFamily {
    Patch,
    Replace,
}

impl ModelFamily {
    pub fn parse(model: Option<&str>) -> Option<Self> {
        let lowered = model.unwrap_or("").to_lowercase();
        if lowered.is_empty() {
            return None;
        }
        if ["gpt", "codex"]
            .iter()
            .any(|needle| lowered.contains(needle))
        {
            return Some(Self::Patch);
        }
        if [
            "claude", "sonnet", "opus", "haiku", "gemini", "gemma", "deepseek", "qwen", "kimi",
            "glm", "grok", "hermes", "llama", "mistral", "devstral", "minimax",
        ]
        .iter()
        .any(|needle| lowered.contains(needle))
        {
            return Some(Self::Replace);
        }
        None
    }

    pub fn guidance(self) -> &'static str {
        match self {
            Self::Patch => EDIT_FORMAT_PATCH,
            Self::Replace => EDIT_FORMAT_REPLACE,
        }
    }
}

/// Injectable git probe (`bounded_git_probe` in upstream).
pub trait GitProbe: Send + Sync {
    /// `git -C <cwd> <args>` stdout, or empty on any failure.
    fn git(&self, cwd: &Path, args: &[&str]) -> String;
    /// `git status --porcelain=2 --branch` with noninteractive repo env; `None` when the
    /// filter overrides cannot be discovered (upstream skips status rather than run it
    /// half-hardened).
    fn status(&self, cwd: &Path) -> Option<String> {
        Some(self.git(cwd, &["status", "--porcelain=2", "--branch"]))
    }
}

/// Production probe with a bounded wait and scrubbed noninteractive git environment.
#[derive(Default)]
pub struct SystemGitProbe;

fn run_bounded_git(cwd: &Path, args: &[&str]) -> Option<String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.env("GIT_CONFIG_NOSYSTEM", "1");
    command.env("GIT_TERMINAL_PROMPT", "0");
    command.env("GIT_PAGER", "cat");
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + GIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => {
                let _ = child.kill();
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    let output = child.wait_with_output().ok()?;
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

impl GitProbe for SystemGitProbe {
    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        run_bounded_git(cwd, args).unwrap_or_default()
    }
}

/// Inputs to [`resolve_runtime_mode_with`] — explicit so tests never depend on ambient env.
#[derive(Clone, Debug)]
pub struct RuntimeModeInputs<'a> {
    pub platform: &'a str,
    pub cwd: &'a Path,
    pub config: Option<&'a Value>,
    pub model: Option<&'a str>,
    pub home: Option<&'a Path>,
    pub temp_root: Option<&'a Path>,
    pub workspace_snapshot_enabled: bool,
}

impl<'a> RuntimeModeInputs<'a> {
    pub fn new(platform: &'a str, cwd: &'a Path) -> Self {
        Self {
            platform,
            cwd,
            config: None,
            model: None,
            home: None,
            temp_root: None,
            workspace_snapshot_enabled: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeMode {
    pub profile: ContextProfile,
    pub surface: String,
    pub cwd: PathBuf,
    pub config_mode: CodingMode,
    pub model: Option<String>,
    pub instructions: String,
    pub workspace_root: Option<PathBuf>,
}

/// `config["agent"][key]`, or default when config/block is absent.
fn agent_config_value<'a>(config: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    config?.get("agent")?.as_object()?.get(key)
}

pub fn coding_mode(config: Option<&Value>) -> CodingMode {
    let raw = agent_config_value(config, "coding_context")
        .and_then(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .or_else(|| value.as_i64().map(|n| n.to_string()))
                .or_else(|| value.as_bool().map(|b| b.to_string()))
        })
        .unwrap_or_else(|| "auto".to_owned());
    CodingMode::parse(&raw)
}

pub fn coding_instructions(config: Option<&Value>) -> String {
    let Some(raw) = agent_config_value(config, "coding_instructions") else {
        return String::new();
    };
    let items: Vec<String> = match raw {
        Value::String(text) => vec![text.clone()],
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    };
    items
        .into_iter()
        .map(|item| item.trim().to_owned())
        .filter(|item| !item.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn normalize_lexical(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn resolve_cwd_home(path: &Path) -> PathBuf {
    normalize_lexical(path)
        .canonicalize()
        .unwrap_or_else(|_| normalize_lexical(path))
}

fn git_root(cwd: &Path) -> Option<PathBuf> {
    let current = resolve_cwd_home(cwd);
    let mut cursor = Some(current.as_path());
    while let Some(dir) = cursor {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        cursor = dir.parent();
    }
    None
}

fn marker_root(cwd: &Path, home: Option<&Path>, temp_root: Option<&Path>) -> Option<PathBuf> {
    let current = resolve_cwd_home(cwd);
    let home = home.map(resolve_cwd_home);
    let temp_root = temp_root.map(resolve_cwd_home);
    for (index, parent) in current.ancestors().take(7).enumerate() {
        let _ = index;
        if home.as_deref() == Some(parent) || temp_root.as_deref() == Some(parent) {
            continue;
        }
        if PROJECT_MARKERS
            .iter()
            .any(|marker| parent.join(marker).exists())
        {
            return Some(parent.to_path_buf());
        }
    }
    None
}

fn has_code_files(root: &Path) -> bool {
    let mut seen = 0usize;
    let mut stack = vec![(root.to_path_buf(), true)];
    while let Some((directory, is_root)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > CODE_SCAN_MAX_ENTRIES {
                return false;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_file() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let ext = Path::new(name.as_ref())
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .map(|ext| format!(".{}", ext.to_lowercase()))
                    .unwrap_or_default();
                if CODE_EXTENSIONS.contains(&ext.as_str()) {
                    return true;
                }
            } else if is_root && file_type.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !name.starts_with('.') && !CODE_SCAN_SKIP_DIRS.contains(&name.as_ref()) {
                    stack.push((entry.path(), false));
                }
            }
        }
    }
    false
}

fn detect_profile(
    mode: CodingMode,
    platform: &str,
    cwd: &Path,
    home: Option<&Path>,
    temp_root: Option<&Path>,
) -> ContextProfile {
    if mode == CodingMode::Off {
        return general_profile();
    }
    if mode == CodingMode::On {
        return coding_profile();
    }
    let platform = platform.trim().to_ascii_lowercase();
    if !platform.is_empty() && !INTERACTIVE_CODING_PLATFORMS.contains(&platform.as_str()) {
        return general_profile();
    }
    if marker_root(cwd, home, temp_root).is_some() {
        return coding_profile();
    }
    if let Some(root) = git_root(cwd) {
        let home = home.map(resolve_cwd_home);
        if home.as_deref() != Some(root.as_path()) && has_code_files(&root) {
            return coding_profile();
        }
    }
    general_profile()
}

/// Toolset selection for the coding posture (`None` unless `focus` and active).
pub fn enabled_mcp_servers_from_config(config: Option<&Value>) -> Vec<String> {
    let Some(servers) = config
        .and_then(|config| config.get("mcp_servers"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let mut names: Vec<String> = servers
        .iter()
        .filter(|(_, entry)| {
            entry
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true)
        })
        .map(|(name, _)| name.clone())
        .collect();
    names.sort();
    names
}

impl RuntimeMode {
    pub fn is_coding(&self) -> bool {
        self.profile.name == "coding"
    }

    pub fn kind(&self) -> &'static str {
        self.profile.name
    }

    /// Toolset list (only under `focus`), or `None` to keep the platform default.
    pub fn toolset_selection(&self, config: Option<&Value>) -> Option<Vec<String>> {
        if self.config_mode != CodingMode::Focus || self.profile.toolset.is_none() {
            return None;
        }
        let mut selection = vec![CODING_TOOLSET.to_owned()];
        selection.extend(enabled_mcp_servers_from_config(config));
        Some(selection)
    }

    /// Return `(prefix, workspace, trailing)` posture blocks in the historical flat order —
    /// brief, snapshot, operator instructions.
    pub fn system_prompt_parts(
        &self,
        valid_tool_names: Option<&[&str]>,
        workspace_block: Option<&str>,
    ) -> (Vec<String>, Vec<String>, Vec<String>) {
        if !self.is_coding() {
            return (Vec::new(), Vec::new(), Vec::new());
        }
        let mut prefix = Vec::new();
        if !self.profile.guidance.is_empty() {
            let mut brief = self.profile.guidance.to_owned();
            if valid_tool_names.is_some_and(|names| !names.contains(&"todo_list")) {
                brief = brief.replace(TODO_SENTENCE, NO_TODO_SENTENCE);
            }
            if let Some(family) = ModelFamily::parse(self.model.as_deref()) {
                brief = format!("{brief}\n{}", family.guidance());
            }
            prefix.push(brief);
        }
        let workspace = match workspace_block {
            Some(block) => block.to_owned(),
            None => self
                .workspace_root
                .as_deref()
                .map_or_else(String::new, |root| {
                    build_coding_workspace_block_with(root, &SystemGitProbe, true)
                }),
        };
        let workspace = if workspace.is_empty() {
            Vec::new()
        } else {
            vec![workspace]
        };
        let trailing = if self.instructions.is_empty() {
            Vec::new()
        } else {
            vec![format!(
                "Operator instructions (from config):\n{}",
                self.instructions
            )]
        };
        (prefix, workspace, trailing)
    }

    pub fn system_blocks(&self) -> Vec<String> {
        let (prefix, workspace, trailing) = self.system_prompt_parts(None, None);
        [prefix, workspace, trailing]
            .into_iter()
            .flatten()
            .collect()
    }

    /// Skill categories to demote to names-only in the skill index (gated on `focus`).
    pub fn compact_skill_categories(&self) -> Vec<&'static str> {
        if !self.is_coding() || self.config_mode != CodingMode::Focus {
            return Vec::new();
        }
        self.profile.compact_skill_categories.to_vec()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind(),
            "is_coding": self.is_coding(),
            "surface": self.surface,
            "cwd": self.cwd.display().to_string(),
            "config_mode": self.config_mode.as_str(),
            "model": self.model,
            "instructions": self.instructions,
            "workspace_root": self.workspace_root.as_ref().map(|path| path.display().to_string()),
        })
    }
}

/// Resolve the posture once with explicit environment inputs.
pub fn resolve_runtime_mode_with(
    inputs: &RuntimeModeInputs<'_>,
    git: &dyn GitProbe,
) -> RuntimeMode {
    let cwd = resolve_cwd_home(inputs.cwd);
    let mode = coding_mode(inputs.config);
    let instructions = coding_instructions(inputs.config);
    let profile = detect_profile(mode, inputs.platform, &cwd, inputs.home, inputs.temp_root);
    let workspace_root = if profile.name == "coding" {
        let root = git_root(&cwd);
        root.clone()
            .or_else(|| marker_root(&cwd, inputs.home, inputs.temp_root))
    } else {
        None
    };
    let _ = git;
    RuntimeMode {
        profile,
        surface: inputs.platform.to_owned(),
        cwd,
        config_mode: mode,
        model: inputs.model.map(str::to_owned),
        instructions,
        workspace_root,
    }
}

/// Production resolver (current dir, profile env home/temp).
pub fn resolve_runtime_mode(
    platform: &str,
    cwd: &Path,
    config: Option<&Value>,
    model: Option<&str>,
) -> RuntimeMode {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let temp_root = std::env::temp_dir();
    let inputs = RuntimeModeInputs {
        platform,
        cwd,
        config,
        model,
        home: home.as_deref(),
        temp_root: Some(temp_root.as_path()),
        workspace_snapshot_enabled: true,
    };
    resolve_runtime_mode_with(&inputs, &SystemGitProbe)
}

pub fn is_coding_context(platform: &str, cwd: &Path, config: Option<&Value>) -> bool {
    resolve_runtime_mode(platform, cwd, config, None).is_coding()
}

pub fn in_focus_workspace(platform: &str, cwd: &Path, config: Option<&Value>) -> bool {
    coding_mode(config) == CodingMode::Focus && is_coding_context(platform, cwd, config)
}

pub fn coding_selection(platform: &str, cwd: &Path, config: Option<&Value>) -> Option<Vec<String>> {
    if coding_mode(config) != CodingMode::Focus {
        return None;
    }
    resolve_runtime_mode(platform, cwd, config, None).toolset_selection(config)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectFacts {
    pub manifests: Vec<String>,
    pub package_managers: Vec<String>,
    pub verify_commands: Vec<String>,
    pub context_files: Vec<String>,
}

impl ProjectFacts {
    pub fn to_json(&self, root: &Path) -> Value {
        json!({
            "root": root.display().to_string(),
            "manifests": self.manifests,
            "packageManagers": self.package_managers,
            "verifyCommands": self.verify_commands,
            "contextFiles": self.context_files,
        })
    }
}

fn read_small(path: &Path) -> String {
    let Ok(metadata) = fs::metadata(path) else {
        return String::new();
    };
    if !metadata.is_file() || metadata.len() > MAX_FACT_FILE_BYTES {
        return String::new();
    }
    fs::read_to_string(path).unwrap_or_default()
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// Detect manifests, package manager(s), verify commands and context files (single source of
/// truth consumed by both the prompt snapshot and verify UI).
pub fn detect_project_facts(root: &Path) -> ProjectFacts {
    let mut verify = Vec::new();
    if root.join("scripts").join("run_tests.sh").is_file() {
        verify.push("scripts/run_tests.sh".to_owned());
    }
    if root.join("package.json").is_file() {
        let text = read_small(&root.join("package.json"));
        let scripts: Vec<String> = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|json| json.get("scripts").and_then(Value::as_object).cloned())
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default();
        let manager = JS_LOCKFILES
            .iter()
            .find(|(lock, _)| root.join(lock).is_file())
            .map_or("npm", |(_, manager)| *manager);
        for target in VERIFY_TARGETS {
            if scripts.iter().any(|script| script == target) {
                verify.push(format!("{manager} run {target}"));
            }
        }
    }
    if root.join("pytest.ini").is_file()
        || read_small(&root.join("pyproject.toml")).contains("[tool.pytest")
    {
        verify.push("pytest".to_owned());
    }
    let makefile = read_small(&root.join("Makefile"));
    if !makefile.is_empty() {
        for target in VERIFY_TARGETS {
            let pattern = format!("{target}:");
            if makefile
                .lines()
                .any(|line| line.starts_with(&pattern) || line.starts_with(&format!("{target} ")))
            {
                verify.push(format!("make {target}"));
            }
        }
    }
    let manifests = PROJECT_MARKERS
        .iter()
        .filter(|marker| !CONTEXT_FILES.contains(marker) && root.join(marker).is_file())
        .map(|marker| (*marker).to_owned())
        .collect();
    let mut package_managers = Vec::new();
    for (lock, manager) in PY_LOCKFILES.iter().chain(JS_LOCKFILES) {
        if root.join(lock).is_file() {
            push_unique(&mut package_managers, (*manager).to_owned());
        }
    }
    verify.truncate(MAX_VERIFY_COMMANDS);
    ProjectFacts {
        manifests,
        package_managers,
        verify_commands: verify,
        context_files: CONTEXT_FILES
            .iter()
            .filter(|name| root.join(name).is_file())
            .map(|name| (*name).to_owned())
            .collect(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedStatus {
    pub head: String,
    pub upstream: Option<String>,
    pub ahead: String,
    pub behind: String,
    pub staged: usize,
    pub modified: usize,
    pub untracked: usize,
    pub conflicts: usize,
}

/// Parse `git status --porcelain=2 --branch` into branch + counts.
pub fn parse_status(porcelain: &str) -> ParsedStatus {
    let mut status = ParsedStatus {
        ahead: "0".to_owned(),
        behind: "0".to_owned(),
        ..ParsedStatus::default()
    };
    for line in porcelain.lines() {
        if line.starts_with("# branch.head") {
            if let Some(value) = line.split_whitespace().nth(2) {
                status.head = value.to_owned();
            }
        } else if line.starts_with("# branch.upstream") {
            if let Some(value) = line.split_whitespace().nth(2) {
                status.upstream = Some(value.to_owned());
            }
        } else if line.starts_with("# branch.ab") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 4 {
                status.ahead = parts[2].trim_start_matches('+').to_owned();
                status.behind = parts[3].trim_start_matches('-').to_owned();
            }
        } else if line.starts_with("1 ") || line.starts_with("2 ") {
            if let Some(xy) = line.split_whitespace().nth(1) {
                let mut chars = xy.chars();
                if chars.next().is_some_and(|ch| ch != '.') {
                    status.staged += 1;
                }
                if chars.next().is_some_and(|ch| ch != '.') {
                    status.modified += 1;
                }
            }
        } else if line.starts_with("u ") {
            status.conflicts += 1;
        } else if line.starts_with("? ") {
            status.untracked += 1;
        }
    }
    status
}

pub fn workspace_roots(cwd: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let resolved = resolve_cwd_home(cwd);
    let git = git_root(&resolved);
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let marker = marker_root(&resolved, home.as_deref(), Some(&std::env::temp_dir()));
    (git.clone(), git.or(marker))
}

pub fn project_facts_for(cwd: &Path) -> Option<Value> {
    let (_, root) = workspace_roots(cwd);
    let root = root?;
    Some(detect_project_facts(&root).to_json(&root))
}

/// Workspace snapshot for the system prompt (empty outside a workspace), with injectable git.
pub fn build_coding_workspace_block_with(
    root: &Path,
    git: &dyn GitProbe,
    workspace_snapshot_enabled: bool,
) -> String {
    if !workspace_snapshot_enabled {
        return String::new();
    }
    let root = resolve_cwd_home(root);
    let git_root = git_root(&root);
    let workspace_root = git_root.clone().or_else(|| {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        marker_root(&root, home.as_deref(), Some(&std::env::temp_dir()))
    });
    let Some(workspace_root) = workspace_root else {
        return String::new();
    };
    let mut lines = vec![
        WORKSPACE_BLOCK_HEADER.to_owned(),
        format!("- Root: {}", workspace_root.display()),
    ];
    if let Some(git_root) = git_root.as_ref() {
        let status_text = git.status(git_root);
        if let Some(status_text) = status_text {
            let parsed = parse_status(&status_text);
            if parsed.head == "(detached)" {
                lines.push("- Branch: (detached HEAD)".to_owned());
            } else if !parsed.head.is_empty() {
                let upstream = parsed
                    .upstream
                    .as_ref()
                    .map(|upstream| format!(" → {upstream}"))
                    .unwrap_or_default();
                let ahead = if parsed.ahead != "0" || parsed.behind != "0" {
                    format!(" (ahead {}, behind {})", parsed.ahead, parsed.behind)
                } else {
                    String::new()
                };
                lines.push(format!("- Branch: {}{upstream}{ahead}", parsed.head));
            }
            let dirty: Vec<String> = [
                (parsed.staged, "staged"),
                (parsed.modified, "modified"),
                (parsed.untracked, "untracked"),
                (parsed.conflicts, "conflicts"),
            ]
            .into_iter()
            .filter(|(count, _)| *count > 0)
            .map(|(count, label)| format!("{count} {label}"))
            .collect();
            lines.push(format!(
                "- Status: {}",
                if dirty.is_empty() {
                    "clean".to_owned()
                } else {
                    dirty.join(", ")
                }
            ));
        }
        let git_dir = git.git(git_root, &["rev-parse", "--git-dir"]);
        let common_dir = git.git(git_root, &["rev-parse", "--git-common-dir"]);
        if !git_dir.is_empty() && !common_dir.is_empty() {
            let resolve = |value: &str| {
                let path = PathBuf::from(value);
                let path = if path.is_absolute() {
                    path
                } else {
                    git_root.join(path)
                };
                path.canonicalize().unwrap_or(path)
            };
            if resolve(&git_dir) != resolve(&common_dir) {
                let on_branch = if !parsed_head_is_detached(git_root, git) {
                    let head = parse_status(&git.status(git_root).unwrap_or_default()).head;
                    if head.is_empty() || head == "(detached)" {
                        String::new()
                    } else {
                        format!(" on branch {head}")
                    }
                } else {
                    String::new()
                };
                lines.push(format!(
                    "- Worktree: linked, isolated{on_branch} (git state shared with primary tree). Changes here do not affect the main working tree or other agents; commit and push your changes, and open a PR if appropriate."
                ));
            }
        }
        let recent = git.git(git_root, &["log", "-3", "--pretty=%h %s"]);
        if !recent.is_empty() {
            lines.push("- Recent commits:".to_owned());
            lines.extend(recent.lines().map(|line| format!("    {line}")));
        }
    }
    let facts = detect_project_facts(&workspace_root);
    if !facts.manifests.is_empty() {
        let managers = if facts.package_managers.is_empty() {
            String::new()
        } else {
            format!(" ({})", facts.package_managers.join("/"))
        };
        lines.push(format!(
            "- Project: {}{managers}",
            facts
                .manifests
                .iter()
                .take(6)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !facts.verify_commands.is_empty() {
        lines.push(format!("- Verify: {}", facts.verify_commands.join("; ")));
    }
    if !facts.context_files.is_empty() {
        lines.push(format!(
            "- Context files: {}",
            facts.context_files.join(", ")
        ));
    }
    lines.join("\n")
}

fn parsed_head_is_detached(git_root: &Path, git: &dyn GitProbe) -> bool {
    parse_status(&git.status(git_root).unwrap_or_default()).head == "(detached)"
}

pub fn build_coding_workspace_block(root: &Path) -> String {
    build_coding_workspace_block_with(root, &SystemGitProbe, true)
}

/// Project id map helper for callers that persist identities (kept ordered/deterministic).
pub fn coding_context_projection(mode: &RuntimeMode) -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    map.insert("kind".to_owned(), json!(mode.kind()));
    map.insert("is_coding".to_owned(), json!(mode.is_coding()));
    map.insert("config_mode".to_owned(), json!(mode.config_mode.as_str()));
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct FakeGit {
        status: Option<String>,
        git_dir: String,
        common_dir: String,
        log: String,
    }

    impl Default for FakeGit {
        fn default() -> Self {
            Self {
                status: Some(
                    "# branch.head main\n1 M. N... 0 0 0 a b staged.py\n1 .M N... 0 0 0 c d modified.py\n? new.py\nu UU N... 1 2 3 a b conflict.py\n"
                        .to_owned(),
                ),
                git_dir: ".git".into(),
                common_dir: ".git".into(),
                log: "abc123 init commit\n".into(),
            }
        }
    }

    impl GitProbe for FakeGit {
        fn git(&self, _cwd: &Path, args: &[&str]) -> String {
            match args.first().copied() {
                Some("rev-parse") if args.get(1) == Some(&"--git-dir") => self.git_dir.clone(),
                Some("rev-parse") if args.get(1) == Some(&"--git-common-dir") => {
                    self.common_dir.clone()
                }
                Some("log") => self.log.clone(),
                _ => String::new(),
            }
        }

        fn status(&self, _cwd: &Path) -> Option<String> {
            self.status.clone()
        }
    }

    fn repo(dir: &Path) {
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join("main.py"), "print('hi')\n").unwrap();
    }

    #[test]
    fn mode_aliases_normalize_to_auto_focus_on_off() {
        assert_eq!(CodingMode::parse("strict"), CodingMode::Focus);
        assert_eq!(CodingMode::parse("YES"), CodingMode::On);
        assert_eq!(CodingMode::parse("never"), CodingMode::Off);
        assert_eq!(CodingMode::parse("weird"), CodingMode::Auto);
        assert_eq!(
            coding_mode(Some(&json!({"agent": {"coding_context": "focus"}}))),
            CodingMode::Focus
        );
        assert_eq!(coding_mode(None), CodingMode::Auto);
    }

    #[test]
    fn detection_uses_markers_git_code_and_home_guard() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        fs::create_dir_all(&root).unwrap();
        assert!(!is_coding_context("cli", &root, None));
        fs::write(root.join("pyproject.toml"), "x").unwrap();
        assert!(is_coding_context("cli", &root, None));
        assert!(!is_coding_context("telegram", &root, None));
        assert!(is_coding_context(
            "telegram",
            &root,
            Some(&json!({"agent": {"coding_context": "on"}}))
        ));
        assert!(!is_coding_context(
            "cli",
            &root,
            Some(&json!({"agent": {"coding_context": "off"}}))
        ));

        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        repo(&home);
        let inputs = RuntimeModeInputs {
            platform: "cli",
            cwd: &home,
            home: Some(&home),
            ..RuntimeModeInputs::new("cli", &home)
        };
        assert!(!resolve_runtime_mode_with(&inputs, &FakeGit::default()).is_coding());

        let nested = home.join("www").join("app");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("package.json"), "{}").unwrap();
        let inputs = RuntimeModeInputs {
            platform: "cli",
            cwd: &nested,
            home: Some(&home),
            ..RuntimeModeInputs::new("cli", &nested)
        };
        assert!(resolve_runtime_mode_with(&inputs, &FakeGit::default()).is_coding());
    }

    #[test]
    fn bare_git_repo_without_code_stays_general_until_source_added() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("notes");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("notes.md"), "# novel\n").unwrap();
        assert!(!is_coding_context("cli", &root, None));
        fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();
        assert!(is_coding_context("cli", &root, None));
    }

    #[test]
    fn toolset_selection_only_under_focus_and_keeps_enabled_mcp_servers() {
        let dir = tempfile::tempdir().unwrap();
        repo(dir.path());
        let auto = json!({"agent": {"coding_context": "auto"}});
        assert!(coding_selection("cli", dir.path(), Some(&auto)).is_none());
        let focus = json!({
            "agent": {"coding_context": "focus"},
            "mcp_servers": {
                "zeta": {"enabled": true},
                "alpha": {"enabled": true},
                "off": {"enabled": false}
            }
        });
        let selection = coding_selection("cli", dir.path(), Some(&focus)).unwrap();
        assert_eq!(selection, ["coding", "alpha", "zeta"]);
    }

    #[test]
    fn workspace_block_reports_branch_dirty_counts_and_facts() {
        let dir = tempfile::tempdir().unwrap();
        repo(dir.path());
        fs::write(
            dir.path().join("package.json"),
            r#"{"scripts":{"test":"vitest","dev":"vite"}}"#,
        )
        .unwrap();
        fs::write(dir.path().join("pnpm-lock.yaml"), "").unwrap();
        fs::write(dir.path().join("AGENTS.md"), "rules").unwrap();
        let block = build_coding_workspace_block_with(dir.path(), &FakeGit::default(), true);
        assert!(block.contains("Workspace (snapshot"), "{block}");
        assert!(block.contains("- Branch: main"), "{block}");
        assert!(
            block.contains("1 staged, 1 modified, 1 untracked, 1 conflicts"),
            "{block}"
        );
        assert!(block.contains("Project: package.json (pnpm)"), "{block}");
        assert!(block.contains("Verify: pnpm run test"), "{block}");
        assert!(block.contains("Context files: AGENTS.md"), "{block}");
        assert!(block.contains("abc123 init commit"), "{block}");
        assert!(
            build_coding_workspace_block_with(dir.path(), &FakeGit::default(), false).is_empty()
        );
        let facts = detect_project_facts(dir.path());
        assert_eq!(facts.package_managers, ["pnpm"]);
        assert_eq!(facts.verify_commands, ["pnpm run test"]);
        assert_eq!(facts.context_files, ["AGENTS.md"]);
        let json = project_facts_for(dir.path()).unwrap();
        assert_eq!(json["packageManagers"], json!(["pnpm"]));
        assert_eq!(json["verifyCommands"], json!(["pnpm run test"]));
    }

    #[test]
    fn worktree_line_is_reported_without_primary_path() {
        let dir = tempfile::tempdir().unwrap();
        repo(dir.path());
        let git = FakeGit {
            git_dir: "/tmp/main/.git/worktrees/wt".into(),
            common_dir: "/tmp/main/.git".into(),
            ..FakeGit::default()
        };
        let block = build_coding_workspace_block_with(dir.path(), &git, true);
        assert!(
            block.contains("- Worktree: linked, isolated on branch main"),
            "{block}"
        );
        assert!(!block.contains("/tmp/main"), "{block}");
    }

    #[test]
    fn prompt_parts_order_and_edit_guidance_and_focus_categories() {
        let dir = tempfile::tempdir().unwrap();
        repo(dir.path());
        let config = json!({
            "agent": {
                "coding_context": "focus",
                "coding_instructions": ["Use rustfmt.", "  ", "Run tests."]
            }
        });
        let inputs = RuntimeModeInputs {
            platform: "cli",
            cwd: dir.path(),
            config: Some(&config),
            model: Some("openai/gpt-5.4"),
            ..RuntimeModeInputs::new("cli", dir.path())
        };
        let mode = resolve_runtime_mode_with(&inputs, &FakeGit::default());
        assert!(mode.is_coding());
        let (prefix, workspace, trailing) =
            mode.system_prompt_parts(Some(&["read_file"]), Some(""));
        assert_eq!(prefix.len(), 1);
        assert!(prefix[0].contains(EDIT_FORMAT_PATCH));
        assert!(prefix[0].contains("- Reference code as `path:line`"));
        assert!(workspace.is_empty());
        assert_eq!(
            trailing,
            ["Operator instructions (from config):\nUse rustfmt.\nRun tests."]
        );
        assert!(mode.compact_skill_categories().contains(&"social-media"));
        assert!(!mode.compact_skill_categories().contains(&"github"));
        let projected = coding_context_projection(&mode);
        assert_eq!(projected["kind"], "coding");
        assert_eq!(projected["config_mode"], "focus");

        let replace = ModelFamily::parse(Some("anthropic/claude-opus-4.8"));
        assert_eq!(replace, Some(ModelFamily::Replace));
        assert_eq!(ModelFamily::parse(Some("acme/foo-1")), None);
        let auto_config = json!({"agent": {"coding_context": "auto"}});
        let inputs = RuntimeModeInputs {
            platform: "cli",
            cwd: dir.path(),
            config: Some(&auto_config),
            ..RuntimeModeInputs::new("cli", dir.path())
        };
        let auto = resolve_runtime_mode_with(&inputs, &FakeGit::default());
        assert!(auto.compact_skill_categories().is_empty());
    }

    #[test]
    fn status_parser_matches_upstream_examples() {
        let parsed = parse_status(
            "# branch.head feature\n# branch.upstream origin/feature\n# branch.ab +2 -1\n1 M. N... 100644 100644 100644 aaa bbb staged.py\n1 .M N... 100644 100644 100644 ccc ddd modified.py\n? new.py\nu UU N... 1 2 3 abc def conflict.py\n",
        );
        assert_eq!(parsed.head, "feature");
        assert_eq!(parsed.upstream.as_deref(), Some("origin/feature"));
        assert_eq!((parsed.ahead.as_str(), parsed.behind.as_str()), ("2", "1"));
        assert_eq!(
            (
                parsed.staged,
                parsed.modified,
                parsed.untracked,
                parsed.conflicts
            ),
            (1, 1, 1, 1)
        );
    }
}
