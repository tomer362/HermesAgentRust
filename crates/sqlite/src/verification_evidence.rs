//! Persisted coding-verification evidence ledger (bounded port of
//! `agent/verification_evidence.py`).
//!
//! Records classified foreground verification commands (including piped verifiers whose own
//! status comes from `pipeline_status` / `PIPESTATUS`) and `hermes verify` runs in
//! `<profile>/verification_evidence.db`. Evidence is scoped by session + workspace root and goes
//! stale when the workspace is edited after it. Growth is bounded per (session, root), by age,
//! and globally while never dropping a row still referenced by `verification_state`.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::AdapterError;

pub const MAX_OUTPUT_SUMMARY_CHARS: usize = 2000;
pub const MAX_EVIDENCE_AGE_DAYS: i64 = 30;
pub const MAX_EVENTS_PER_SESSION_ROOT: i64 = 100;
pub const MAX_TOTAL_UNREFERENCED_EVENTS: i64 = 10_000;
pub const MAX_CHANGED_PATHS: usize = 200;
const MAX_UNATTRIBUTED_RUNS: usize = 128;
const NON_MESSAGING_SESSION_SURFACES: [&str; 12] = [
    "",
    "api_server",
    "cli",
    "codex",
    "desktop",
    "gateway",
    "kanban",
    "local",
    "msgraph_webhook",
    "tool",
    "tui",
    "webhook",
];
const VERIFY_SCHEMA_VERSION: &str = "1";
const DB_FILE: &str = "verification_evidence.db";

/// Latest verify command whose own status the shell could not attribute, keyed by
/// `(session_id, workspace_root)` with its RFC3339 timestamp (`_UNATTRIBUTED_RUNS`).
type UnattributedRun = (String, String);
type UnattributedRuns = LazyLock<Mutex<VecDeque<((String, String), UnattributedRun)>>>;
static UNATTRIBUTED_RUNS: UnattributedRuns = LazyLock::new(|| Mutex::new(VecDeque::new()));

const PROJECT_MARKERS: &[&str] = &[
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

const VERIFY_TARGETS: [&str; 8] = [
    "test",
    "tests",
    "lint",
    "typecheck",
    "check",
    "build",
    "fmt",
    "format",
];
const MAX_VERIFY_COMMANDS: usize = 8;

const SCHEMA: [&str; 4] = [
    "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS verification_events (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        created_at TEXT NOT NULL,
        session_id TEXT NOT NULL,
        cwd TEXT NOT NULL,
        root TEXT NOT NULL,
        command TEXT NOT NULL,
        canonical_command TEXT NOT NULL,
        kind TEXT NOT NULL,
        scope TEXT NOT NULL,
        status TEXT NOT NULL,
        exit_code INTEGER NOT NULL,
        output_summary TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS verification_state (
        session_id TEXT NOT NULL,
        root TEXT NOT NULL,
        last_event_id INTEGER,
        last_edit_at TEXT,
        changed_paths_json TEXT NOT NULL DEFAULT '[]',
        PRIMARY KEY (session_id, root)
    )",
    "CREATE INDEX IF NOT EXISTS idx_verification_events_session_root
        ON verification_events(session_id, root, id DESC)",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerificationEvidence {
    pub id: Option<i64>,
    pub created_at: String,
    pub command: String,
    pub canonical_command: String,
    pub kind: String,
    pub scope: String,
    pub status: String,
    pub exit_code: i64,
    pub cwd: String,
    pub root: String,
    pub session_id: String,
    pub output_summary: String,
}

impl VerificationEvidence {
    pub fn summary_json(&self) -> Value {
        json!({
            "status": self.status,
            "kind": self.kind,
            "scope": self.scope,
            "canonical_command": self.canonical_command,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectFacts {
    pub root: PathBuf,
    pub manifests: Vec<String>,
    pub package_managers: Vec<String>,
    pub verify_commands: Vec<String>,
    pub context_files: Vec<String>,
}

const CONTEXT_FILES: [&str; 3] = ["AGENTS.md", "CLAUDE.md", ".cursorrules"];
const PY_LOCKFILES: [(&str, &str); 3] = [
    ("uv.lock", "uv"),
    ("poetry.lock", "poetry"),
    ("Pipfile.lock", "pipenv"),
];
const JS_LOCKFILES: [(&str, &str); 5] = [
    ("pnpm-lock.yaml", "pnpm"),
    ("bun.lockb", "bun"),
    ("bun.lock", "bun"),
    ("yarn.lock", "yarn"),
    ("package-lock.json", "npm"),
];

impl ProjectFacts {
    /// Wire shape for RPC `project.facts` (`project_facts_for`).
    pub fn to_json(&self) -> Value {
        json!({
            "root": self.root.to_string_lossy(),
            "manifests": self.manifests,
            "packageManagers": self.package_managers,
            "verifyCommands": self.verify_commands,
            "contextFiles": self.context_files,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VerificationStatus {
    pub status: String,
    pub root: Option<String>,
    pub session_id: Option<String>,
    pub changed_paths: Vec<String>,
    pub evidence: Option<Value>,
}

impl VerificationStatus {
    pub fn to_json(&self) -> Value {
        json!({
            "status": self.status,
            "root": self.root,
            "session_id": self.session_id,
            "changed_paths": self.changed_paths,
            "evidence": self.evidence,
        })
    }
}

fn now_text() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn db_path(profile: &Path) -> PathBuf {
    profile.join(DB_FILE)
}

pub(crate) fn surface_is_messaging_for(platform: &str, source: &str) -> bool {
    [
        platform.trim().to_ascii_lowercase(),
        source.trim().to_ascii_lowercase(),
    ]
    .into_iter()
    .any(|ident| !ident.is_empty() && !NON_MESSAGING_SESSION_SURFACES.contains(&ident.as_str()))
}

fn surface_is_messaging() -> bool {
    let platform = std::env::var("HERMES_PLATFORM")
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var("HERMES_SESSION_PLATFORM").ok())
        .unwrap_or_default();
    let source = std::env::var("HERMES_SESSION_SOURCE").unwrap_or_default();
    surface_is_messaging_for(&platform, &source)
}

pub(crate) fn parse_verify_on_stop_token(token: &str, messaging_surface: bool) -> bool {
    match token
        .trim()
        .trim_matches(['"', '\''])
        .to_ascii_lowercase()
        .as_str()
    {
        "auto" => !messaging_surface,
        "1" | "true" | "yes" | "on" => true,
        _ => false,
    }
}

/// Read the profile's `agent.verify_on_stop` value: bool, `"auto"` (surface-aware), or a
/// truthy/falsy token. Missing/unrecognized values fall back OFF (upstream opt-in default).
fn profile_verify_on_stop(profile: &Path) -> bool {
    let Ok(text) = fs::read_to_string(profile.join("config.yaml")) else {
        return false;
    };
    let mut in_agent = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if !line.starts_with(' ') && !line.starts_with('\t') && !trimmed.starts_with('#') {
            in_agent = trimmed.starts_with("agent:");
            continue;
        }
        if in_agent && let Some(value) = trimmed.strip_prefix("verify_on_stop:") {
            return parse_verify_on_stop_token(value, surface_is_messaging());
        }
    }
    false
}

/// Upstream `verify_on_stop_enabled`: env wins over config; a bool forces the guard,
/// `"auto"` enables interactive/programmatic surfaces and disables messaging channels.
pub fn verify_on_stop_enabled(profile: &Path) -> bool {
    if let Ok(value) = std::env::var("HERMES_VERIFY_ON_STOP") {
        return !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        );
    }
    profile_verify_on_stop(profile)
}

/// Upstream `_ledger_enabled`: opt-in verify-on-stop guard (env wins over config).
pub fn ledger_enabled(profile: &Path) -> bool {
    verify_on_stop_enabled(profile)
}

fn connect(profile: &Path) -> Result<Connection, AdapterError> {
    fs::create_dir_all(profile).map_err(AdapterError::from)?;
    let connection = crate::connect(&db_path(profile))?;
    for ddl in SCHEMA {
        connection.execute(ddl, [])?;
    }
    connection.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES ('schema_version', ?1)",
        [VERIFY_SCHEMA_VERSION],
    )?;
    Ok(connection)
}

fn resolve_dir(path: &Path) -> PathBuf {
    if let Ok(resolved) = fs::canonicalize(path) {
        return resolved;
    }
    // Python `Path.resolve()` resolves the existing prefix even when the leaf does not exist
    // yet (e.g. a project's `src/app.ts` parent). Canonicalize the nearest existing ancestor
    // and append the remaining tail so root keys stay canonical across symlinked temp roots.
    let mut cursor = path;
    while let Some(parent) = cursor.parent() {
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(resolved) = fs::canonicalize(parent) {
            if let Ok(tail) = path.strip_prefix(parent) {
                return resolved.join(tail);
            }
            break;
        }
        cursor = parent;
    }
    path.to_path_buf()
}

fn read_small(path: &Path) -> String {
    let Ok(metadata) = fs::metadata(path) else {
        return String::new();
    };
    if !metadata.is_file() || metadata.len() > 256 * 1024 {
        return String::new();
    }
    fs::read_to_string(path)
        .map(|text| text.trim_start_matches('\u{feff}').to_owned())
        .unwrap_or_default()
}

fn marker_root(cwd: &Path) -> Option<PathBuf> {
    let current = resolve_dir(cwd);
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .and_then(|home| fs::canonicalize(home).ok());
    let temp = fs::canonicalize(std::env::temp_dir()).ok();
    for ancestor in current.ancestors().take(7) {
        if Some(ancestor.to_path_buf()) == home || Some(ancestor.to_path_buf()) == temp {
            continue;
        }
        if PROJECT_MARKERS
            .iter()
            .any(|marker| ancestor.join(marker).exists())
        {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

fn git_root(cwd: &Path) -> Option<PathBuf> {
    let current = resolve_dir(cwd);
    current
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .map(Path::to_path_buf)
}

fn detect_verify_commands(root: &Path) -> Vec<String> {
    let mut verify: Vec<String> = Vec::new();
    if root.join("scripts").join("run_tests.sh").is_file() {
        verify.push("scripts/run_tests.sh".to_owned());
    }
    if root.join("package.json").is_file()
        && let Ok(value) = serde_json::from_str::<Value>(&read_small(&root.join("package.json")))
        && let Some(scripts) = value.get("scripts").and_then(Value::as_object)
    {
        let js_pm = [
            ("pnpm-lock.yaml", "pnpm"),
            ("bun.lockb", "bun"),
            ("bun.lock", "bun"),
            ("yarn.lock", "yarn"),
            ("package-lock.json", "npm"),
        ]
        .into_iter()
        .find(|(lock, _)| root.join(lock).is_file())
        .map_or("npm", |(_, pm)| pm);
        for target in VERIFY_TARGETS {
            if scripts.contains_key(target) {
                verify.push(format!("{js_pm} run {target}"));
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
            let pattern = format!(r"(?m)^{target}\s*:");
            if Regex::new(&pattern).is_ok_and(|regex| regex.is_match(&makefile)) {
                verify.push(format!("make {target}"));
            }
        }
    }
    let mut deduped = Vec::new();
    for command in verify {
        if !deduped.contains(&command) && deduped.len() < MAX_VERIFY_COMMANDS {
            deduped.push(command);
        }
    }
    deduped
}

/// Detect workspace root, manifests, package managers, canonical verify commands and
/// context files (`project_facts_for` / `detect_project_facts`).
pub fn project_facts(cwd: &Path) -> Option<ProjectFacts> {
    let root = git_root(cwd).or_else(|| marker_root(cwd))?;
    let verify_commands = detect_verify_commands(&root);
    let manifests = PROJECT_MARKERS
        .iter()
        .filter(|marker| !CONTEXT_FILES.contains(marker))
        .filter(|marker| root.join(marker).is_file())
        .map(|marker| (*marker).to_owned())
        .collect();
    let mut package_managers = Vec::new();
    for (lockfile, manager) in PY_LOCKFILES.into_iter().chain(JS_LOCKFILES) {
        if root.join(lockfile).is_file() && !package_managers.iter().any(|item| item == manager) {
            package_managers.push(manager.to_owned());
        }
    }
    let context_files = CONTEXT_FILES
        .iter()
        .filter(|name| root.join(name).is_file())
        .map(|name| (*name).to_owned())
        .collect();
    Some(ProjectFacts {
        root,
        manifests,
        package_managers,
        verify_commands,
        context_files,
    })
}

/// `project_facts_for(cwd)` — `None` outside a code workspace.
pub fn project_facts_json(cwd: &Path) -> Option<Value> {
    project_facts(cwd).map(|facts| facts.to_json())
}

#[derive(Clone, Debug)]
struct Segment {
    tokens: Vec<String>,
    following_operator: Option<String>,
}

/// Tokenize top-level shell commands preserving control operators (`_split_shell_segments`).
fn split_shell_segments(command: &str) -> Option<Vec<Segment>> {
    let chars: Vec<char> = command.chars().collect();
    let mut raw_segments: Vec<(String, Option<String>)> = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if escaped || (ch == '\\' && quote != Some('\'')) {
            escaped = !escaped;
            index += 1;
            continue;
        }
        if quote.is_some() || ch == '\'' || ch == '"' {
            quote = if quote == Some(ch) {
                None
            } else {
                Some(quote.unwrap_or(ch))
            };
            index += 1;
            continue;
        }
        let two: String = chars[index..(index + 2).min(chars.len())].iter().collect();
        let before = index.checked_sub(1).map(|i| chars[i]);
        let after = chars.get(index + 1).copied();
        let mut operator: Option<String> = None;
        let mut width = 1usize;
        if matches!(two.as_str(), "&&" | "||" | "|&") {
            operator = Some(two.clone());
            width = 2;
        } else if ch == '\n' {
            operator = Some(";".to_owned());
        } else if ch == ';' || ch == '|' {
            operator = Some(ch.to_string());
        } else if ch == '&'
            && before != Some('>')
            && before != Some('<')
            && after != Some('>')
            && after != Some('&')
        {
            operator = Some("&".to_owned());
        }
        let Some(operator) = operator else {
            index += 1;
            continue;
        };
        let raw: String = chars[start..index].iter().collect();
        let raw = raw.trim().to_owned();
        if raw.is_empty() {
            return None;
        }
        raw_segments.push((raw, Some(operator)));
        index += width;
        start = index;
    }
    if quote.is_some() || escaped {
        return None;
    }
    let trailing: String = chars[start..].iter().collect();
    let trailing = trailing.trim().to_owned();
    if !trailing.is_empty() {
        raw_segments.push((trailing, None));
    } else if let Some((_, Some(operator))) = raw_segments.last()
        && operator != ";"
    {
        return None;
    }
    let mut segments = Vec::new();
    for (raw, operator) in raw_segments {
        let tokens = shell_words(&raw)?;
        if tokens.is_empty() {
            return None;
        }
        segments.push(Segment {
            tokens,
            following_operator: operator,
        });
    }
    Some(segments)
}

/// A small `shlex.split`-compatible POSIX word splitter for one segment.
fn shell_words(raw: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(active) => {
                if ch == active {
                    quote = None;
                    has_token = true;
                } else if ch == '\\' && active == '"' {
                    let next = chars.next()?;
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        current.push(next);
                    } else {
                        current.push('\\');
                        current.push(next);
                    }
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    has_token = true;
                }
                '\\' => {
                    let next = chars.next()?;
                    current.push(next);
                    has_token = true;
                }
                ch if ch.is_whitespace() => {
                    if has_token {
                        tokens.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                }
                ch => {
                    current.push(ch);
                    has_token = true;
                }
            },
        }
    }
    if quote.is_some() {
        return None;
    }
    if has_token {
        tokens.push(current);
    }
    Some(tokens)
}

fn segment_status(
    segments: &[Segment],
    match_index: usize,
    exit_code: i64,
    pipeline_status: Option<&[i64]>,
) -> Option<i64> {
    if segments.is_empty()
        || match_index >= segments.len()
        || segments
            .iter()
            .any(|segment| segment.following_operator.as_deref() == Some("&"))
    {
        return None;
    }
    let sequence_start = segments[..segments.len() - 1]
        .iter()
        .enumerate()
        .filter(|(_, segment)| segment.following_operator.as_deref() == Some(";"))
        .map(|(index, _)| index + 1)
        .max()
        .unwrap_or(0);
    if match_index < sequence_start {
        return None;
    }
    let operators: Vec<&str> = segments[sequence_start..segments.len() - 1]
        .iter()
        .filter_map(|segment| segment.following_operator.as_deref())
        .collect();
    if operators.contains(&"||") {
        return None;
    }
    if operators.contains(&"|") || operators.contains(&"|&") {
        let pipeline_start = (sequence_start..segments.len() - 1)
            .rfind(|index| {
                !matches!(
                    segments[*index].following_operator.as_deref(),
                    Some("|") | Some("|&")
                )
            })
            .map_or(sequence_start, |index| index + 1);
        let chain_ran = !operators.contains(&"&&") || exit_code == 0;
        if chain_ran
            && pipeline_status.is_some_and(|statuses| statuses.len() >= 2)
            && match_index == pipeline_start
        {
            return pipeline_status.map(|statuses| statuses[0]);
        }
        return None;
    }
    if operators.is_empty() {
        return Some(exit_code);
    }
    if operators.iter().all(|operator| *operator == "&&") {
        return (exit_code == 0).then_some(exit_code);
    }
    None
}

fn canonical_tokens(canonical: &str) -> Vec<String> {
    shell_words(canonical)
        .unwrap_or_default()
        .into_iter()
        .map(|token| strip_dot_slash(&token))
        .collect()
}

fn strip_dot_slash(token: &str) -> String {
    let mut text = token;
    while let Some(rest) = text.strip_prefix("./") {
        text = rest;
    }
    text.to_owned()
}

fn wrapper_width(token: &str, flags: &[&str], valued: &[&str]) -> Option<usize> {
    if flags.contains(&token) {
        return Some(1);
    }
    if valued.contains(&token) {
        return Some(2);
    }
    for value in valued {
        if value.starts_with("--") {
            if token.starts_with(&format!("{value}=")) {
                return Some(1);
            }
        } else if token.starts_with(value) {
            return Some(1);
        }
    }
    None
}

fn skip_wrapper(tokens: &[String], index: usize) -> Option<usize> {
    let mut i = index + 1;
    match tokens[index].as_str() {
        "timeout" => {
            let flags = [
                "-p",
                "--preserve-status",
                "-f",
                "--foreground",
                "-v",
                "--verbose",
            ];
            let valued = ["-s", "--signal", "-k", "--kill-after"];
            while i < tokens.len() && tokens[i].starts_with('-') && tokens[i] != "--" {
                i += wrapper_width(&tokens[i], &flags, &valued)?;
            }
            if i < tokens.len() && tokens[i] == "--" {
                i += 1;
            }
            let duration = tokens.get(i)?;
            let re = Regex::new(r"^\d+(?:\.\d+)?[smhd]?$").ok()?;
            if !re.is_match(duration) {
                return None;
            }
            Some(i + 1)
        }
        "nice" => {
            while i < tokens.len() && tokens[i].starts_with('-') && tokens[i] != "--" {
                i += wrapper_width(&tokens[i], &[], &["-n", "--adjustment"])?;
            }
            if i < tokens.len() && tokens[i] == "--" {
                i += 1;
            }
            Some(i)
        }
        "nohup" => Some(i),
        "stdbuf" => {
            while i < tokens.len() && tokens[i].starts_with('-') && tokens[i] != "--" {
                i += wrapper_width(
                    &tokens[i],
                    &[],
                    &["-i", "-o", "-e", "--input", "--output", "--error"],
                )?;
            }
            if i < tokens.len() && tokens[i] == "--" {
                i += 1;
            }
            Some(i)
        }
        _ => None,
    }
}

fn strip_command_prefix(tokens: &[String]) -> Vec<String> {
    let mut i = if tokens.first().map(String::as_str) == Some("env") {
        1
    } else {
        0
    };
    while i < tokens.len() && tokens[i].contains('=') && !tokens[i].starts_with('-') {
        i += 1;
    }
    while i < tokens.len() {
        if matches!(tokens[i].as_str(), "command" | "time" | "noglob") {
            i += 1;
        } else if matches!(tokens[i].as_str(), "timeout" | "nice" | "nohup" | "stdbuf")
            && let Some(child) = skip_wrapper(tokens, i)
        {
            i = child;
        } else {
            break;
        }
    }
    tokens[i..].to_vec()
}

fn interpreter_family(token: &str) -> Option<&'static str> {
    let name = token
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or(token)
        .trim_start_matches("./")
        .to_ascii_lowercase();
    let name = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".bat"))
        .or_else(|| name.strip_suffix(".cmd"))
        .unwrap_or(&name);
    let base = match name {
        "python" | "python3" | "py" => "python",
        "node" => "node",
        "bash" => "bash",
        "sh" => "sh",
        "ruby" => "ruby",
        "perl" => "perl",
        _ => {
            let prefix = name.trim_end_matches(|ch: char| ch.is_ascii_digit() || ch == '.');
            match prefix {
                "python" => "python",
                "node" => "node",
                "ruby" => "ruby",
                "perl" => "perl",
                _ => return None,
            }
        }
    };
    Some(base)
}

fn harmless_interpreter_flag(token: &str) -> bool {
    let re = Regex::new(r"^-(?:[IBuEsSOd]+|3(?:\.\d+)?|[WX].*)$")
        .ok()
        .unwrap();
    re.is_match(token)
}

fn normalize_tokens(tokens: &[String]) -> Vec<String> {
    let mut normalized = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let family = interpreter_family(&tokens[i]);
        normalized.push(
            family
                .map(str::to_owned)
                .unwrap_or_else(|| strip_dot_slash(&tokens[i])),
        );
        i += 1;
        if family == Some("python") {
            while i < tokens.len() && harmless_interpreter_flag(&tokens[i]) {
                i += if matches!(tokens[i].as_str(), "-W" | "-X") {
                    2
                } else {
                    1
                };
            }
        }
    }
    normalized
}

fn equivalent_needles(needle: &[String]) -> Vec<Vec<String>> {
    let mut candidates = vec![needle.to_vec()];
    if needle.len() >= 3
        && needle[1] == "run"
        && matches!(needle[0].as_str(), "npm" | "pnpm" | "yarn" | "bun")
    {
        let mut alt = vec![needle[0].clone()];
        alt.push(needle[2].clone());
        candidates.push(alt);
    }
    if needle.len() == 1 && needle[0].contains('/') {
        candidates.push(vec!["bash".to_owned(), needle[0].clone()]);
        candidates.push(vec!["sh".to_owned(), needle[0].clone()]);
    }
    if needle == ["pytest"] {
        for spelling in [
            vec!["python", "-m", "pytest"],
            vec!["python3", "-m", "pytest"],
            vec!["uv", "run", "pytest"],
            vec!["poetry", "run", "pytest"],
            vec!["pipenv", "run", "pytest"],
        ] {
            candidates.push(spelling.into_iter().map(str::to_owned).collect());
        }
    }
    candidates
}

fn find_canonical_match<'a>(
    command: &str,
    canonical_commands: &'a [String],
    exit_code: i64,
    pipeline_status: Option<&[i64]>,
    attributed: bool,
) -> Option<(&'a str, Vec<String>, Option<i64>)> {
    let segments = split_shell_segments(command)?;
    for canonical in canonical_commands {
        let needle = canonical_tokens(canonical);
        if needle.is_empty() {
            continue;
        }
        for (index, segment) in segments.iter().enumerate() {
            let candidate_tokens = normalize_tokens(&strip_command_prefix(&segment.tokens));
            let status = segment_status(&segments, index, exit_code, pipeline_status);
            if status.is_none() && attributed {
                continue;
            }
            for candidate in equivalent_needles(&needle) {
                let candidate = normalize_tokens(&candidate);
                if candidate_tokens.len() >= candidate.len()
                    && candidate_tokens[..candidate.len()] == candidate[..]
                {
                    return Some((
                        canonical.as_str(),
                        candidate_tokens[candidate.len()..].to_vec(),
                        status,
                    ));
                }
            }
        }
    }
    None
}

fn kind_for_command(canonical: &str) -> String {
    let lowered = canonical.to_ascii_lowercase();
    let groups: [(&[&str], &str); 4] = [
        (&["lint", "eslint", "ruff"], "lint"),
        (&["typecheck", "tsc", "mypy", "pyright", "ty"], "typecheck"),
        (&["build"], "build"),
        (&["fmt", "format"], "format"),
    ];
    for (words, kind) in groups {
        if words.iter().any(|word| lowered.contains(word)) {
            return kind.to_owned();
        }
    }
    if lowered.contains("check") && !lowered.contains("test") {
        "check".to_owned()
    } else {
        "test".to_owned()
    }
}

fn looks_like_target(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && !arg.contains('=')
        && (arg.contains('/')
            || arg.contains('\\')
            || arg.contains("::")
            || [".py", ".js", ".jsx", ".ts", ".tsx", ".rs", ".go", ".java"]
                .iter()
                .any(|ext| arg.ends_with(ext))
            || ["test_", "tests", "spec", "__tests__"]
                .iter()
                .any(|prefix| arg.starts_with(prefix)))
}

fn summarize_output(output: &str) -> String {
    let text = output.trim();
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= MAX_OUTPUT_SUMMARY_CHARS {
        return text.to_owned();
    }
    let head = MAX_OUTPUT_SUMMARY_CHARS / 3;
    let omitted = chars.len() - MAX_OUTPUT_SUMMARY_CHARS;
    format!(
        "{}\n... [{omitted} chars omitted] ...\n{}",
        chars[..head].iter().collect::<String>(),
        chars[chars.len() - (MAX_OUTPUT_SUMMARY_CHARS - head)..]
            .iter()
            .collect::<String>()
    )
}

fn is_temp_script(token: &str, root: &Path) -> bool {
    let path = Path::new(token);
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !(name.starts_with("hermes-verify-") || name.starts_with("hermes-ad-hoc-")) {
        return false;
    }
    let Ok(temp) = fs::canonicalize(std::env::temp_dir()) else {
        return false;
    };
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !resolved.starts_with(&temp) {
        return false;
    }
    let root = resolve_dir(root);
    !resolved.starts_with(root)
}

fn ad_hoc_args(tokens: &[String], root: &Path) -> Option<Vec<String>> {
    let candidate = strip_command_prefix(tokens);
    let command = candidate.first()?;
    if is_temp_script(command, root) {
        return Some(candidate[1..].to_vec());
    }
    let is_interpreter = |token: &str| {
        let name = token
            .replace('\\', "/")
            .rsplit('/')
            .next()
            .unwrap_or(token)
            .to_ascii_lowercase();
        let name = name
            .strip_suffix(".exe")
            .or_else(|| name.strip_suffix(".bat"))
            .or_else(|| name.strip_suffix(".cmd"))
            .unwrap_or(&name);
        name == "python"
            || name == "python3"
            || name == "py"
            || name.strip_prefix("python").is_some_and(|suffix| {
                !suffix.is_empty() && suffix.chars().all(|ch| ch.is_ascii_digit() || ch == '.')
            })
    };
    let interpreter = if Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
        == Some("env")
        && candidate.get(1).is_some_and(|token| is_interpreter(token))
    {
        1
    } else if is_interpreter(command) {
        0
    } else {
        return None;
    };
    for (index, token) in candidate.iter().enumerate().skip(interpreter + 1) {
        if is_temp_script(token, root) {
            return Some(candidate[index + 1..].to_vec());
        }
        if token != "--" && !token.starts_with('-') {
            return None;
        }
    }
    None
}

fn find_ad_hoc_match(command: &str, root: &Path, exit_code: i64) -> Option<Vec<String>> {
    let segments = split_shell_segments(command)?;
    for (index, segment) in segments.iter().enumerate() {
        if let Some(trailing) = ad_hoc_args(&segment.tokens, root)
            && segment_status(&segments, index, exit_code, None).is_some()
        {
            return Some(trailing);
        }
    }
    None
}

fn classify_in_workspace(
    command: &str,
    facts: &ProjectFacts,
    cwd: &Path,
    session_id: &str,
    exit_code: i64,
    output: &str,
    pipeline_status: Option<&[i64]>,
) -> Option<VerificationEvidence> {
    let (canonical, kind, scope, status) = if let Some((canonical, trailing, Some(status))) =
        find_canonical_match(
            command,
            &facts.verify_commands,
            exit_code,
            pipeline_status,
            true,
        ) {
        let kind = kind_for_command(canonical);
        let scope = if trailing.iter().any(|arg| looks_like_target(arg)) {
            "targeted"
        } else {
            "full"
        };
        (canonical.to_owned(), kind, scope.to_owned(), status)
    } else {
        if !facts.verify_commands.is_empty()
            || find_ad_hoc_match(command, &facts.root, exit_code).is_none()
        {
            return None;
        }
        let segments = split_shell_segments(command)?;
        let status = segments.iter().enumerate().find_map(|(index, _)| {
            ad_hoc_args(&segments[index].tokens, &facts.root).and(segment_status(
                &segments,
                index,
                exit_code,
                pipeline_status,
            ))
        })?;
        (
            "ad-hoc verification script".to_owned(),
            "ad_hoc".to_owned(),
            "targeted".to_owned(),
            status,
        )
    };
    let cwd_resolved = resolve_dir(cwd);
    Some(VerificationEvidence {
        id: None,
        created_at: String::new(),
        command: command.to_owned(),
        canonical_command: canonical,
        kind,
        scope,
        status: if status == 0 { "passed" } else { "failed" }.to_owned(),
        exit_code,
        cwd: cwd_resolved.to_string_lossy().into_owned(),
        root: facts.root.to_string_lossy().into_owned(),
        session_id: session_id.to_owned(),
        output_summary: summarize_output(output),
    })
}

/// Classify a command as verification evidence without recording it.
pub fn classify_verification_command(
    command: &str,
    cwd: &Path,
    session_id: &str,
    exit_code: i64,
    output: &str,
    pipeline_status: Option<&[i64]>,
) -> Option<VerificationEvidence> {
    if command.is_empty() {
        return None;
    }
    let facts = project_facts(cwd)?;
    classify_in_workspace(
        command,
        &facts,
        cwd,
        session_id,
        exit_code,
        output,
        pipeline_status,
    )
}

fn prune_old_events(connection: &Connection, session_id: &str, root: &str) -> rusqlite::Result<()> {
    let cutoff = (Utc::now() - ChronoDuration::days(MAX_EVIDENCE_AGE_DAYS))
        .to_rfc3339_opts(SecondsFormat::Micros, true);
    connection.execute(
        "DELETE FROM verification_events WHERE session_id = ?1 AND root = ?2 AND id NOT IN (
            SELECT id FROM verification_events WHERE session_id = ?1 AND root = ?2
            ORDER BY id DESC LIMIT ?3)",
        params![session_id, root, MAX_EVENTS_PER_SESSION_ROOT],
    )?;
    connection.execute(
        "DELETE FROM verification_state
         WHERE (last_edit_at IS NOT NULL AND last_edit_at < ?1)
            OR (last_edit_at IS NULL AND last_event_id IN (
                SELECT id FROM verification_events WHERE created_at < ?1))",
        params![cutoff],
    )?;
    connection.execute(
        "DELETE FROM verification_events WHERE created_at < ?1 AND id NOT IN (
            SELECT last_event_id FROM verification_state WHERE last_event_id IS NOT NULL)",
        params![cutoff],
    )?;
    connection.execute(
        "DELETE FROM verification_events WHERE id NOT IN (
            SELECT id FROM verification_events ORDER BY id DESC LIMIT ?1)
         AND id NOT IN (
            SELECT last_event_id FROM verification_state WHERE last_event_id IS NOT NULL)",
        params![MAX_TOTAL_UNREFERENCED_EVENTS],
    )?;
    Ok(())
}

fn insert_evidence(profile: &Path, evidence: VerificationEvidence) -> Option<VerificationEvidence> {
    let created_at = now_text();
    let connection = connect(profile).ok()?;
    connection
        .execute(
            "INSERT INTO verification_events(
                created_at, session_id, cwd, root, command, canonical_command,
                kind, scope, status, exit_code, output_summary
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                created_at,
                evidence.session_id,
                evidence.cwd,
                evidence.root,
                evidence.command,
                evidence.canonical_command,
                evidence.kind,
                evidence.scope,
                evidence.status,
                evidence.exit_code,
                evidence.output_summary,
            ],
        )
        .ok()?;
    let event_id = connection.last_insert_rowid();
    connection
        .execute(
            "INSERT INTO verification_state(
                session_id, root, last_event_id, last_edit_at, changed_paths_json
             ) VALUES (?1, ?2, ?3, NULL, '[]')
             ON CONFLICT(session_id, root) DO UPDATE SET
                last_event_id = excluded.last_event_id,
                last_edit_at = NULL,
                changed_paths_json = '[]'",
            params![evidence.session_id, evidence.root, event_id],
        )
        .ok()?;
    if evidence.kind == "verify" && evidence.status == "passed" && evidence.scope == "full" {
        let _ = connection.execute(
            "UPDATE verification_state
             SET last_event_id = ?1, last_edit_at = NULL, changed_paths_json = '[]'
             WHERE root = ?2 AND session_id != ?3",
            params![event_id, evidence.root, evidence.session_id],
        );
    }
    let _ = prune_old_events(&connection, &evidence.session_id, &evidence.root);
    forget_unattributed_run(&evidence.session_id, &evidence.root);
    Some(VerificationEvidence {
        id: Some(event_id),
        created_at,
        ..evidence
    })
}

fn remember_unattributed_run(session_id: &str, root: &str, command: &str, at: &str) {
    let key = (session_id.to_owned(), root.to_owned());
    let mut runs = UNATTRIBUTED_RUNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    runs.retain(|(existing, _)| existing != &key);
    runs.push_back((key, (command.to_owned(), at.to_owned())));
    while runs.len() > MAX_UNATTRIBUTED_RUNS {
        runs.pop_front();
    }
}

fn forget_unattributed_run(session_id: &str, root: &str) {
    let key = (session_id.to_owned(), root.to_owned());
    UNATTRIBUTED_RUNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|(existing, _)| existing != &key);
}

/// Upstream `last_unattributed_run`: the latest verify-command run in `root` whose own exit
/// status could not be attributed, unless evidence recorded at `since` came after it.
pub fn last_unattributed_run(
    session_id: &str,
    root: Option<&str>,
    since: Option<&str>,
) -> Option<String> {
    let root = root?;
    let session_id = if session_id.is_empty() {
        "default"
    } else {
        session_id
    };
    let key = (session_id.to_owned(), root.to_owned());
    let runs = UNATTRIBUTED_RUNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_, (command, at)) = runs.iter().rev().find(|(existing, _)| existing == &key)?;
    if since.is_some_and(|since| since >= at.as_str()) {
        return None;
    }
    Some(command.clone())
}

/// Record a foreground terminal result when it is verification evidence.
#[allow(clippy::too_many_arguments)]
pub fn record_terminal_result(
    profile: &Path,
    command: &str,
    cwd: &Path,
    session_id: &str,
    exit_code: i64,
    output: &str,
    pipeline_status: Option<&[i64]>,
) -> Option<VerificationEvidence> {
    if !ledger_enabled(profile) || command.is_empty() {
        return None;
    }
    let facts = project_facts(cwd)?;
    let session_id = if session_id.is_empty() {
        "default"
    } else {
        session_id
    };
    let evidence = classify_in_workspace(
        command,
        &facts,
        cwd,
        session_id,
        exit_code,
        output,
        pipeline_status,
    );
    if let Some(evidence) = evidence {
        return insert_evidence(profile, evidence);
    }
    if find_canonical_match(
        command,
        &facts.verify_commands,
        exit_code,
        pipeline_status,
        false,
    )
    .is_some()
    {
        remember_unattributed_run(
            session_id,
            &facts.root.to_string_lossy(),
            command,
            &now_text(),
        );
    }
    None
}

/// Record a completed `hermes verify` run as workspace-scoped evidence.
pub fn record_verify_run(
    profile: &Path,
    root: &Path,
    session_id: &str,
    ok: bool,
    scope: &str,
    output: &str,
) -> Option<VerificationEvidence> {
    if !ledger_enabled(profile) {
        return None;
    }
    let resolved = resolve_dir(root);
    let workspace_root = project_facts(&resolved)
        .map(|facts| facts.root)
        .unwrap_or_else(|| resolved.clone());
    let session_id = if session_id.is_empty() {
        "default"
    } else {
        session_id
    };
    let evidence = VerificationEvidence {
        id: None,
        created_at: String::new(),
        command: "hermes verify".to_owned(),
        canonical_command: "hermes verify".to_owned(),
        kind: "verify".to_owned(),
        scope: if scope == "targeted" {
            "targeted"
        } else {
            "full"
        }
        .to_owned(),
        status: if ok { "passed" } else { "failed" }.to_owned(),
        exit_code: if ok { 0 } else { 1 },
        cwd: resolved.to_string_lossy().into_owned(),
        root: workspace_root.to_string_lossy().into_owned(),
        session_id: session_id.to_owned(),
        output_summary: summarize_output(output),
    };
    insert_evidence(profile, evidence)
}

/// Mark evidence stale after a successful file edit.
pub fn mark_workspace_edited(
    profile: &Path,
    session_id: &str,
    cwd: &Path,
    paths: &[String],
) -> Option<()> {
    if !ledger_enabled(profile) {
        return None;
    }
    let facts = project_facts(cwd)?;
    let session_id = if session_id.is_empty() {
        "default"
    } else {
        session_id
    };
    let root = facts.root.to_string_lossy().into_owned();
    let changed: Vec<String> = paths
        .iter()
        .filter(|path| !path.is_empty())
        .cloned()
        .collect();
    let connection = connect(profile).ok()?;
    let existing = connection
        .query_row(
            "SELECT changed_paths_json FROM verification_state WHERE session_id = ?1 AND root = ?2",
            params![session_id, root],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default();
    let mut merged: BTreeMap<String, ()> = BTreeMap::new();
    for path in existing.into_iter().chain(changed) {
        merged.insert(path, ());
    }
    let mut merged: Vec<String> = merged.into_keys().collect();
    if merged.len() > MAX_CHANGED_PATHS {
        merged = merged.split_off(merged.len() - MAX_CHANGED_PATHS);
    }
    let edited_at = now_text();
    connection
        .execute(
            "INSERT INTO verification_state(
                session_id, root, last_event_id, last_edit_at, changed_paths_json
             ) VALUES (?1, ?2, NULL, ?3, ?4)
             ON CONFLICT(session_id, root) DO UPDATE SET
                last_edit_at = excluded.last_edit_at,
                changed_paths_json = excluded.changed_paths_json",
            params![
                session_id,
                root,
                edited_at,
                serde_json::to_string(&merged).ok()?,
            ],
        )
        .ok()?;
    Some(())
}

fn load_changed_paths(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

/// Best known verification state for a session/workspace; an older shared full `hermes verify`
/// pass satisfies a stale edit.
pub fn verification_status(profile: &Path, session_id: &str, cwd: &Path) -> VerificationStatus {
    if !ledger_enabled(profile) {
        return VerificationStatus {
            status: "disabled".to_owned(),
            root: None,
            session_id: None,
            changed_paths: Vec::new(),
            evidence: None,
        };
    }
    let Some(facts) = project_facts(cwd) else {
        return VerificationStatus {
            status: "not_applicable".to_owned(),
            root: None,
            session_id: None,
            changed_paths: Vec::new(),
            evidence: None,
        };
    };
    let session_id = if session_id.is_empty() {
        "default"
    } else {
        session_id
    };
    let root = facts.root.to_string_lossy().into_owned();
    let Ok(connection) = connect(profile) else {
        return VerificationStatus {
            status: "unverified".to_owned(),
            root: Some(root),
            session_id: Some(session_id.to_owned()),
            changed_paths: Vec::new(),
            evidence: None,
        };
    };
    let state = connection
        .query_row(
            "SELECT last_event_id, last_edit_at, changed_paths_json
             FROM verification_state WHERE session_id = ?1 AND root = ?2",
            params![session_id, root],
            |row| {
                Ok((
                    row.get::<_, Option<i64>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .ok()
        .flatten();
    let Some((last_event_id, last_edit_at, changed_raw)) = state else {
        return VerificationStatus {
            status: "unverified".to_owned(),
            root: Some(root),
            session_id: Some(session_id.to_owned()),
            changed_paths: Vec::new(),
            evidence: None,
        };
    };
    let fetch = |id: i64| -> Option<Value> {
        connection
            .query_row(
                "SELECT id, created_at, session_id, cwd, root, command, canonical_command,
                        kind, scope, status, exit_code, output_summary
                 FROM verification_events WHERE id = ?1",
                params![id],
                |row| {
                    Ok(json!({
                        "id": row.get::<_, i64>(0)?,
                        "created_at": row.get::<_, String>(1)?,
                        "session_id": row.get::<_, String>(2)?,
                        "cwd": row.get::<_, String>(3)?,
                        "root": row.get::<_, String>(4)?,
                        "command": row.get::<_, String>(5)?,
                        "canonical_command": row.get::<_, String>(6)?,
                        "kind": row.get::<_, String>(7)?,
                        "scope": row.get::<_, String>(8)?,
                        "status": row.get::<_, String>(9)?,
                        "exit_code": row.get::<_, i64>(10)?,
                        "output_summary": row.get::<_, String>(11)?,
                    }))
                },
            )
            .ok()
    };
    let mut evidence = last_event_id.and_then(fetch);
    let mut stale = evidence.as_ref().is_some_and(|event| {
        last_edit_at.as_deref().is_some_and(|edited| {
            event
                .get("created_at")
                .and_then(Value::as_str)
                .is_some_and(|created| edited > created)
        })
    });
    if evidence.is_none() || stale {
        let shared = if let Some(edited) = last_edit_at.as_deref() {
            connection
                .query_row(
                    "SELECT id FROM verification_events
                     WHERE root = ?1 AND kind = 'verify' AND status = 'passed' AND scope = 'full'
                       AND created_at >= ?2 ORDER BY id DESC LIMIT 1",
                    params![root, edited],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .ok()
                .flatten()
        } else {
            connection
                .query_row(
                    "SELECT id FROM verification_events
                     WHERE root = ?1 AND kind = 'verify' AND status = 'passed' AND scope = 'full'
                     ORDER BY id DESC LIMIT 1",
                    params![root],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .ok()
                .flatten()
        };
        if let Some(shared) = shared.and_then(fetch) {
            evidence = Some(shared);
            stale = false;
        }
    }
    let status = match &evidence {
        Some(event) if stale => "stale".to_owned(),
        Some(event) => event
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("passed")
            .to_owned(),
        None => "unverified".to_owned(),
    };
    VerificationStatus {
        status,
        root: Some(root),
        session_id: Some(session_id.to_owned()),
        changed_paths: load_changed_paths(&changed_raw),
        evidence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn python_project(root: &Path) {
        fs::write(root.join("pyproject.toml"), "[tool.pytest.ini_options]\n").unwrap();
    }

    fn node_project(root: &Path) {
        fs::write(
            root.join("package.json"),
            r#"{"scripts":{"test":"vitest","lint":"eslint .","dev":"vite"}}"#,
        )
        .unwrap();
        fs::write(root.join("pnpm-lock.yaml"), "").unwrap();
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(root.join("scripts/run_tests.sh"), "#!/bin/sh\n").unwrap();
    }

    fn enabled() -> bool {
        // Tests use the profile config switch rather than a process env mutation.
        true
    }

    fn profile_with_ledger(enabled_flag: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.yaml"),
            format!("agent:\n  verify_on_stop: {enabled_flag}\n"),
        )
        .unwrap();
        dir
    }

    #[test]
    fn classification_uses_pipeline_status_and_rejects_masking() {
        let dir = tempfile::tempdir().unwrap();
        python_project(dir.path());
        assert!(enabled());
        let passed = classify_verification_command(
            "pytest -q 2>&1 | tail -20",
            dir.path(),
            "s1",
            0,
            "12 passed",
            Some(&[0, 0]),
        )
        .unwrap();
        assert_eq!(passed.status, "passed");
        assert_eq!(passed.canonical_command, "pytest");
        let failed = classify_verification_command(
            "pytest -q 2>&1 | tail -20",
            dir.path(),
            "s1",
            0,
            "1 failed",
            Some(&[1, 0]),
        )
        .unwrap();
        assert_eq!(failed.status, "failed");
        assert!(
            classify_verification_command(
                "pytest -q 2>&1 | tail -20",
                dir.path(),
                "s1",
                0,
                "",
                None
            )
            .is_none()
        );
        for command in [
            "pytest || true",
            "pytest ; true",
            "pytest | tee log",
            "pytest &",
        ] {
            assert!(
                classify_verification_command(command, dir.path(), "s1", 0, "", None).is_none(),
                "{command}"
            );
        }
        for command in [
            "prepare && pytest",
            "pytest && report",
            "prepare; pytest",
            "./venv/bin/python3.12 -m pytest tests/test_widget.py -q",
            "timeout 300 pytest -q",
            "nice -n 5 pytest -q",
            "stdbuf -oL nohup pytest -q",
        ] {
            let evidence = classify_verification_command(command, dir.path(), "s1", 0, "", None);
            assert!(evidence.is_some(), "{command} should classify");
        }
        let targeted = classify_verification_command(
            "pytest tests/test_widget.py",
            dir.path(),
            "s1",
            0,
            "",
            None,
        )
        .unwrap();
        assert_eq!(targeted.scope, "targeted");
        assert_eq!(
            classify_verification_command("echo pytest", dir.path(), "s1", 0, "", None),
            None
        );
    }

    #[test]
    fn node_verify_commands_detect_kinds_and_wrappers() {
        let dir = tempfile::tempdir().unwrap();
        node_project(dir.path());
        let facts = project_facts(dir.path()).unwrap();
        assert!(facts.verify_commands.contains(&"pnpm run test".to_owned()));
        assert!(
            facts
                .verify_commands
                .contains(&"scripts/run_tests.sh".to_owned())
        );
        let lint =
            classify_verification_command("pnpm run lint", dir.path(), "s1", 0, "", None).unwrap();
        assert_eq!(lint.kind, "lint");
        let wrapped = classify_verification_command(
            "env CI=1 bash scripts/run_tests.sh tests/test_widget.py",
            dir.path(),
            "s1",
            0,
            "",
            None,
        )
        .unwrap();
        assert_eq!(wrapped.canonical_command, "scripts/run_tests.sh");
        assert_eq!(wrapped.scope, "targeted");
        let script =
            classify_verification_command("./scripts/run_tests.sh", dir.path(), "s1", 0, "", None)
                .unwrap();
        assert_eq!(script.canonical_command, "scripts/run_tests.sh");
    }

    #[test]
    fn ledger_persists_pipeline_evidence_staleness_pruning_and_verify_runs() {
        let profile_dir = profile_with_ledger(true);
        let profile = profile_dir.path();
        let dir = tempfile::tempdir().unwrap();
        python_project(dir.path());
        let evidence = record_terminal_result(
            profile,
            "pytest -q | tail -20",
            dir.path(),
            "s1",
            0,
            "12 passed",
            Some(&[1, 0]),
        )
        .unwrap();
        assert_eq!(evidence.status, "failed");
        assert_eq!(evidence.kind, "test");
        // Persisted across fresh connections.
        let status = verification_status(profile, "s1", dir.path());
        assert_eq!(status.status, "failed");
        assert_eq!(status.evidence.unwrap()["canonical_command"], "pytest");
        // Disabled ledger is inert and never creates the DB.
        let disabled_profile = profile_with_ledger(false);
        assert!(
            record_terminal_result(
                disabled_profile.path(),
                "pytest",
                dir.path(),
                "s1",
                0,
                "",
                None
            )
            .is_none()
        );
        assert!(!disabled_profile.path().join(DB_FILE).exists());
        assert_eq!(
            verification_status(disabled_profile.path(), "s1", dir.path()).status,
            "disabled"
        );

        // Edit marks stale; a fresh passing run clears only for the edited session.
        record_terminal_result(profile, "pytest", dir.path(), "s1", 0, "ok", None).unwrap();
        mark_workspace_edited(
            profile,
            "s1",
            dir.path(),
            &[dir.path().join("changed.py").to_string_lossy().into_owned()],
        )
        .unwrap();
        let stale = verification_status(profile, "s1", dir.path());
        assert_eq!(stale.status, "stale");
        assert_eq!(stale.changed_paths.len(), 1);
        assert_eq!(
            verification_status(profile, "other", dir.path()).status,
            "unverified"
        );
        // A full workspace verify pass clears the stale state for other sessions too.
        let verify =
            record_verify_run(profile, dir.path(), "default", true, "full", "all green").unwrap();
        assert_eq!(verify.kind, "verify");
        assert_eq!(
            verification_status(profile, "s1", dir.path()).status,
            "passed"
        );
        // Per-session/root event cap prunes old rows.
        for index in 0..110 {
            record_terminal_result(
                profile,
                "pytest",
                dir.path(),
                "cap",
                0,
                &format!("run {index}"),
                None,
            )
            .unwrap();
        }
        let connection = connect(profile).unwrap();
        let count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM verification_events WHERE session_id = 'cap'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, MAX_EVENTS_PER_SESSION_ROOT);
    }
}
