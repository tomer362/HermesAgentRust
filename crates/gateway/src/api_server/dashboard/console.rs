//! Curated Hermes Console engine over an injectable terminal runner.
//!
//! Bounded port of upstream `hermes_cli/console_engine.py`: built-ins (`help`, `history`,
//! `clear`, `exit`/`quit`), read commands (`status`, `version`, `doctor`, `profile`,
//! `config show`, `config path`, `sessions list`, `sessions stats`, `cron list`, `cron status`,
//! `logs`), mutating commands gated on confirmation (`config set`, `sessions rename`,
//! `sessions optimize`, `sessions repair`, `cron pause`/`resume`/`run`), blocked
//! interactive/destructive commands, and profile-scoped execution. Unknown non-Hermes lines fall back to the local shell runner
//! (preserving the dashboard console's pre-existing shell behavior) while lines prefixed with
//! `hermes` or denied commands fail closed like upstream.

use std::path::{Path, PathBuf};

use hermes_config::profile_config::{read_config, set_config_value};
use hermes_sqlite::{
    SessionFilters, SessionTargetLookup, list_sessions, lookup_session_target, session_stats,
};
use serde_json::Value;

pub(super) const PROMPT: &str = "hermes> ";
pub(super) const OUTPUT_LIMIT: usize = 50_000;
const MAX_COMMAND_ARG_CHARS: usize = 4096;
const DEFAULT_LOG_LINES: usize = 50;
const MAX_LOG_LINES: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConsoleStatus {
    Ok,
    Error,
    ConfirmRequired,
    Clear,
    Exit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ConsoleResult {
    pub(super) status: ConsoleStatus,
    pub(super) output: String,
    pub(super) command: String,
    pub(super) confirmation_message: String,
}

impl ConsoleResult {
    fn ok(output: impl Into<String>) -> Self {
        Self {
            status: ConsoleStatus::Ok,
            output: output.into(),
            command: String::new(),
            confirmation_message: String::new(),
        }
    }

    fn error(output: impl Into<String>) -> Self {
        Self {
            status: ConsoleStatus::Error,
            output: output.into(),
            command: String::new(),
            confirmation_message: String::new(),
        }
    }

    fn with_command(mut self, command: &str) -> Self {
        self.command = command.to_owned();
        self
    }
}

#[derive(Clone, Debug)]
pub(super) struct ConsoleScope {
    pub(super) profile: String,
    pub(super) root: PathBuf,
}

struct CommandSpec {
    path: &'static [&'static str],
    usage: &'static str,
    summary: &'static str,
    mutating: bool,
    confirmation: &'static str,
}

const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        path: &["status"],
        usage: "status",
        summary: "Show Hermes component status.",
        mutating: false,
        confirmation: "",
    },
    CommandSpec {
        path: &["version"],
        usage: "version",
        summary: "Show Hermes version information.",
        mutating: false,
        confirmation: "",
    },
    CommandSpec {
        path: &["profile"],
        usage: "profile",
        summary: "Show active profile status.",
        mutating: false,
        confirmation: "",
    },
    CommandSpec {
        path: &["config", "show"],
        usage: "config show",
        summary: "Show current configuration.",
        mutating: false,
        confirmation: "",
    },
    CommandSpec {
        path: &["config", "path"],
        usage: "config path",
        summary: "Print config.yaml path.",
        mutating: false,
        confirmation: "",
    },
    CommandSpec {
        path: &["config", "set"],
        usage: "config set <key> <value>",
        summary: "Set a configuration value.",
        mutating: true,
        confirmation: "Update Hermes configuration?",
    },
    CommandSpec {
        path: &["sessions", "list"],
        usage: "sessions list [--limit N]",
        summary: "List recent sessions.",
        mutating: false,
        confirmation: "",
    },
    CommandSpec {
        path: &["sessions", "stats"],
        usage: "sessions stats",
        summary: "Show session store statistics.",
        mutating: false,
        confirmation: "",
    },
    CommandSpec {
        path: &["sessions", "rename"],
        usage: "sessions rename <session> <title>",
        summary: "Rename a session.",
        mutating: true,
        confirmation: "Rename this session?",
    },
    CommandSpec {
        path: &["logs"],
        usage: "logs [name] [-n N]",
        summary: "Show recent Hermes logs.",
        mutating: false,
        confirmation: "",
    },
    CommandSpec {
        path: &["doctor"],
        usage: "doctor",
        summary: "Run diagnostics without auto-fix.",
        mutating: false,
        confirmation: "",
    },
    CommandSpec {
        path: &["cron", "list"],
        usage: "cron list [--all]",
        summary: "List scheduled jobs.",
        mutating: false,
        confirmation: "",
    },
    CommandSpec {
        path: &["cron", "status"],
        usage: "cron status",
        summary: "Show cron scheduler status.",
        mutating: false,
        confirmation: "",
    },
    CommandSpec {
        path: &["cron", "pause"],
        usage: "cron pause <job>",
        summary: "Pause a scheduled job.",
        mutating: true,
        confirmation: "Pause this cron job?",
    },
    CommandSpec {
        path: &["cron", "resume"],
        usage: "cron resume <job>",
        summary: "Resume a paused cron job.",
        mutating: true,
        confirmation: "Resume this cron job?",
    },
    CommandSpec {
        path: &["cron", "run"],
        usage: "cron run <job>",
        summary: "Run a job on the next scheduler tick.",
        mutating: true,
        confirmation: "Trigger this cron job?",
    },
    CommandSpec {
        path: &["sessions", "optimize"],
        usage: "sessions optimize [--force]",
        summary: "Optimize the session store.",
        mutating: true,
        confirmation: "Optimize the session database?",
    },
    CommandSpec {
        path: &["sessions", "repair"],
        usage: "sessions repair [--check-only] [--no-backup]",
        summary: "Repair a malformed session database schema.",
        mutating: true,
        confirmation: "Repair the session database?",
    },
];

const BLOCKED_TOP: &[&str] = &[
    "acp",
    "chat",
    "claw",
    "completion",
    "dashboard",
    "desktop",
    "fallback",
    "gateway",
    "gui",
    "login",
    "logout",
    "model",
    "moa",
    "oneshot",
    "proxy",
    "serve",
    "setup",
    "uninstall",
    "update",
    "whatsapp",
    "whatsapp-cloud",
];

const BLOCKED_PAIRS: &[(&str, &str, &str)] = &[
    (
        "config",
        "edit",
        "`config edit` opens an editor and is not available in Hermes Console.",
    ),
    (
        "profile",
        "alias",
        "`profile alias` creates shell wrappers and is not available in Hermes Console.",
    ),
    (
        "skills",
        "config",
        "`skills config` is interactive and is not available in Hermes Console.",
    ),
    (
        "skills",
        "publish",
        "`skills publish` is not available in Hermes Console.",
    ),
    (
        "portal",
        "login",
        "`portal login` is interactive and is not available in Hermes Console.",
    ),
    (
        "portal",
        "open",
        "`portal open` opens a browser and is not available in Hermes Console.",
    ),
    (
        "kanban",
        "tail",
        "`kanban tail` streams output and is not available in Hermes Console.",
    ),
    (
        "kanban",
        "watch",
        "`kanban watch` streams output and is not available in Hermes Console.",
    ),
    (
        "kanban",
        "daemon",
        "`kanban daemon` starts a service and is not available in Hermes Console.",
    ),
    (
        "kanban",
        "dispatcher",
        "`kanban dispatcher` starts a worker and is not available in Hermes Console.",
    ),
    (
        "kanban",
        "swarm",
        "`kanban swarm` starts agent work and is not available in Hermes Console.",
    ),
    (
        "kanban",
        "decompose",
        "`kanban decompose` starts agent work and is not available in Hermes Console.",
    ),
    (
        "kanban",
        "specify",
        "`kanban specify` starts agent work and is not available in Hermes Console.",
    ),
    (
        "kanban",
        "gc",
        "`kanban gc` is not available in Hermes Console.",
    ),
    (
        "sessions",
        "delete",
        "`sessions delete` and `sessions prune` are not available in Hermes Console.",
    ),
    (
        "sessions",
        "prune",
        "`sessions delete` and `sessions prune` are not available in Hermes Console.",
    ),
];

const LOG_FILES: &[(&str, &str)] = &[
    ("agent", "agent.log"),
    ("errors", "errors.log"),
    ("gateway", "gateway.log"),
    ("gui", "gui.log"),
    ("desktop", "desktop.log"),
    ("update", "update.log"),
    ("handoff", "desktop-update-handoff.log"),
    ("mcp", "mcp-stderr.log"),
];

/// Split one console command line with shell-like single/double quotes while keeping Windows
/// path backslashes usable outside quotes. Rejects unterminated quotes.
fn split_command_line(line: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(active) => {
                if ch == active {
                    quote = None;
                } else if active == '"' && ch == '\\' {
                    match chars.peek().copied() {
                        Some(next @ ('"' | '\\')) => {
                            current.push(next);
                            chars.next();
                        }
                        _ => current.push(ch),
                    }
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => quote = Some(ch),
                ch if ch.is_whitespace() => {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                }
                '\\' => match chars.peek().copied() {
                    Some(next) if next.is_whitespace() || matches!(next, '\'' | '"' | '\\') => {
                        current.push(next);
                        chars.next();
                    }
                    _ => current.push(ch),
                },
                ch => current.push(ch),
            },
        }
    }
    if quote.is_some() {
        return Err("Could not parse command: No closing quotation".to_owned());
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    Ok(tokens)
}

fn resolve_command(tokens: &[String]) -> Option<(&'static CommandSpec, Vec<String>)> {
    for spec in COMMANDS {
        if tokens.len() >= spec.path.len()
            && tokens
                .iter()
                .zip(spec.path.iter())
                .all(|(token, expected)| token == expected)
        {
            return Some((spec, tokens[spec.path.len()..].to_vec()));
        }
    }
    None
}

fn rejection_for(tokens: &[String]) -> Option<String> {
    let first = tokens.first()?.as_str();
    if first.starts_with('-') {
        return Some(format!("{first} is not available in Hermes Console."));
    }
    if BLOCKED_TOP.contains(&first) {
        return Some(format!(
            "`hermes {first}` is not available in Hermes Console."
        ));
    }
    if let Some(second) = tokens.get(1)
        && let Some((_, _, message)) = BLOCKED_PAIRS
            .iter()
            .find(|(head, tail, _)| *head == first && *tail == second.as_str())
    {
        return Some((*message).to_owned());
    }
    None
}

fn is_builtin(first: &str) -> bool {
    matches!(first, "help" | "history" | "clear" | "exit" | "quit")
}

fn split_key_path(raw: &str) -> Option<(String, String)> {
    let (section, key) = raw.split_once('.')?;
    let section = section.trim();
    let key = key.trim();
    if section.is_empty() || key.is_empty() {
        return None;
    }
    Some((section.to_owned(), key.to_owned()))
}

fn tail_lines(text: &str, limit: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(limit);
    lines[start..].join("\n")
}

pub(super) struct ConsoleEngine {
    pub(super) scope: ConsoleScope,
    pub(super) output_limit: usize,
    history: Vec<String>,
}

impl ConsoleEngine {
    pub(super) fn new(scope: ConsoleScope) -> Self {
        Self {
            scope,
            output_limit: OUTPUT_LIMIT,
            history: Vec::new(),
        }
    }

    #[allow(dead_code)]
    pub(super) fn with_output_limit(mut self, limit: usize) -> Self {
        self.output_limit = limit.max(1);
        self
    }

    /// True when the line is not a built-in/curated/blocked Hermes command and should be executed
    /// by the injectable shell runner. Lines beginning with `hermes` never fall back.
    pub(super) fn should_run_in_shell(&self, line: &str) -> bool {
        let raw = line.trim();
        if raw.is_empty() {
            return false;
        }
        let Ok(tokens) = split_command_line(raw) else {
            return false;
        };
        if tokens.is_empty() {
            return false;
        }
        let (tokens, prefixed) = if tokens.first().is_some_and(|token| token == "hermes") {
            (tokens[1..].to_vec(), true)
        } else {
            (tokens, false)
        };
        if prefixed || tokens.is_empty() {
            return false;
        }
        if is_builtin(&tokens[0]) {
            return false;
        }
        if rejection_for(&tokens).is_some() {
            return false;
        }
        resolve_command(&tokens).is_none()
    }

    pub(super) async fn execute(&mut self, line: &str, confirmed: bool) -> ConsoleResult {
        let raw_line = line.trim();
        if raw_line.is_empty() {
            return ConsoleResult::ok("");
        }
        let mut tokens = match split_command_line(raw_line) {
            Ok(tokens) => tokens,
            Err(message) => return ConsoleResult::error(message).with_command(raw_line),
        };
        if tokens.first().is_some_and(|token| token == "hermes") {
            tokens.remove(0);
        }
        if tokens.is_empty() {
            let result = match self.help_text(None) {
                Ok(output) => ConsoleResult::ok(output),
                Err(message) => ConsoleResult::error(message),
            };
            return result.with_command(raw_line);
        }
        let head = tokens[0].clone();
        if head == "help" {
            let subject = tokens[1..].join(" ");
            let subject = subject.trim();
            let output = if subject.is_empty() {
                self.help_text(None)
            } else {
                self.help_text(Some(subject))
            };
            let result = match output {
                Ok(output) => ConsoleResult::ok(output),
                Err(message) => ConsoleResult::error(message),
            };
            self.history.push(raw_line.to_owned());
            return result.with_command(raw_line);
        }
        if head == "history" {
            let output = if self.history.is_empty() {
                "No history yet.".to_owned()
            } else {
                self.history
                    .iter()
                    .enumerate()
                    .map(|(index, command)| format!("{}: {command}", index + 1))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            return ConsoleResult::ok(output).with_command(raw_line);
        }
        if head == "clear" {
            return ConsoleResult {
                status: ConsoleStatus::Clear,
                output: "\x1b[2J\x1b[H".to_owned(),
                command: raw_line.to_owned(),
                confirmation_message: String::new(),
            };
        }
        if matches!(head.as_str(), "exit" | "quit") {
            self.history.push(raw_line.to_owned());
            return ConsoleResult {
                status: ConsoleStatus::Exit,
                output: String::new(),
                command: raw_line.to_owned(),
                confirmation_message: String::new(),
            };
        }
        if let Some(rejected) = rejection_for(&tokens) {
            return ConsoleResult::error(rejected).with_command(raw_line);
        }
        let Some((spec, args)) = resolve_command(&tokens) else {
            let probe = if tokens.len() > 1 {
                format!("{} {}", tokens[0], tokens[1])
            } else {
                tokens[0].clone()
            };
            return ConsoleResult::error(format!("Unsupported Hermes Console command: {probe}."))
                .with_command(raw_line);
        };
        if spec.mutating && !confirmed {
            return ConsoleResult {
                status: ConsoleStatus::ConfirmRequired,
                output: String::new(),
                command: raw_line.to_owned(),
                confirmation_message: if spec.confirmation.is_empty() {
                    format!("Run `{}`?", spec.usage)
                } else {
                    spec.confirmation.to_owned()
                },
            };
        }
        let result = match self.run_command(spec, &args).await {
            Ok(output) => ConsoleResult::ok(self.cap_output(output.trim_end().to_owned())),
            Err(message) => ConsoleResult::error(message),
        }
        .with_command(raw_line);
        if result.status == ConsoleStatus::Ok {
            self.history.push(raw_line.to_owned());
        }
        result
    }

    fn cap_output(&self, output: String) -> String {
        let length = output.chars().count();
        if length <= self.output_limit {
            return output;
        }
        let omitted = length - self.output_limit;
        let head: String = output.chars().take(self.output_limit).collect();
        format!("{head}\n... output truncated ({omitted} bytes omitted)")
    }

    fn help_text(&self, subject: Option<&str>) -> Result<String, String> {
        if let Some(subject) = subject {
            let tokens = split_command_line(subject)?;
            let tokens = if tokens.first().is_some_and(|token| token == "hermes") {
                tokens[1..].to_vec()
            } else {
                tokens
            };
            let Some((spec, _)) = resolve_command(&tokens) else {
                let probe = tokens.join(" ");
                return Err(format!("Unsupported Hermes Console command: {probe}."));
            };
            return Ok(format!("{}\n{}", spec.usage, spec.summary));
        }
        let mut rows: Vec<&CommandSpec> = COMMANDS.iter().collect();
        rows.sort_by_key(|spec| spec.usage);
        let mut lines = vec![
            "Hermes Console".to_owned(),
            String::new(),
            "Supported commands:".to_owned(),
        ];
        for spec in rows {
            let marker = if spec.mutating { " *" } else { "  " };
            lines.push(format!("{marker} {:<32} {}", spec.usage, spec.summary));
        }
        lines.push(String::new());
        lines.push("* requires confirmation".to_owned());
        lines.push("Built-ins: help, help <command>, history, clear, exit, quit".to_owned());
        Ok(lines.join("\n"))
    }

    async fn run_command(&self, spec: &CommandSpec, args: &[String]) -> Result<String, String> {
        match spec.path {
            ["status"] => self.status(),
            ["version"] => Ok(format!("Hermes Agent {}", env!("CARGO_PKG_VERSION"))),
            ["profile"] => Ok(format!(
                "Profile: {}\nHome: {}",
                self.scope.profile,
                self.scope.root.display()
            )),
            ["config", "show"] => {
                let raw = read_config(&self.scope.root).map_err(|error| error.to_string())?;
                if raw.trim().is_empty() {
                    return Ok("Configuration is empty.".to_owned());
                }
                Ok(hermes_tools::redact::redact_sensitive_text(
                    raw.trim_end(),
                    true,
                ))
            }
            ["config", "path"] => {
                if !args.is_empty() {
                    return Err("Usage: config path".to_owned());
                }
                Ok(self
                    .scope
                    .root
                    .join(hermes_config::profile_config::CONFIG_MARKER)
                    .display()
                    .to_string())
            }
            ["config", "set"] => self.config_set(args),
            ["sessions", "list"] => self.sessions_list(args),
            ["sessions", "stats"] => self.sessions_stats(args),
            ["sessions", "rename"] => self.sessions_rename(args).await,
            ["sessions", "optimize"] => self.sessions_optimize(args),
            ["sessions", "repair"] => self.sessions_repair(args),
            ["cron", "list"] => self.cron_list(args),
            ["cron", "status"] => self.cron_status(args),
            ["cron", "pause"] => self.cron_pause(args),
            ["cron", "resume"] => self.cron_resume(args),
            ["cron", "run"] => self.cron_run(args),
            ["doctor"] => self.doctor(),
            ["logs"] => self.logs(args),
            _ => Err("Unsupported Hermes Console command.".to_owned()),
        }
    }

    fn status(&self) -> Result<String, String> {
        let mut lines = vec![
            format!("Profile: {}", self.scope.profile),
            format!("Home: {}", self.scope.root.display()),
            format!("Version: {}", env!("CARGO_PKG_VERSION")),
            "Gateway: running".to_owned(),
        ];
        if let Ok(raw) = read_config(&self.scope.root)
            && let Ok(document) = hermes_config::document::parse_document(&raw)
        {
            if let Some(model) = document
                .get("model")
                .and_then(|model| model.get("default"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|model| !model.is_empty())
            {
                lines.push(format!("Model: {model}"));
            }
            if let Some(provider) = document
                .get("model")
                .and_then(|model| model.get("provider"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|provider| !provider.is_empty())
            {
                lines.push(format!("Provider: {provider}"));
            }
        }
        if let Ok(stats) = session_stats(&self.scope.root) {
            lines.push(format!("Sessions: {}", stats.sessions));
            lines.push(format!("Messages: {}", stats.messages));
        }
        Ok(lines.join("\n"))
    }

    fn config_set(&self, args: &[String]) -> Result<String, String> {
        if args.len() < 2 {
            return Err("Usage: config set <key> <value>".to_owned());
        }
        if args.join(" ").chars().count() > MAX_COMMAND_ARG_CHARS {
            return Err("config set arguments are too long.".to_owned());
        }
        let Some((section, key)) = split_key_path(&args[0]) else {
            return Err("Usage: config set <section.key> <value>".to_owned());
        };
        let value = args[1..].join(" ");
        set_config_value(&self.scope.root, &section, &key, &value)
            .map_err(|error| format!("{error:#}"))?;
        Ok(format!(
            "Updated {}.{} in {}",
            section,
            key,
            self.scope
                .root
                .join(hermes_config::profile_config::CONFIG_MARKER)
                .display()
        ))
    }

    fn sessions_list(&self, args: &[String]) -> Result<String, String> {
        let mut limit: i64 = 20;
        let mut index = 0;
        while index < args.len() {
            let arg = args[index].as_str();
            if arg == "--limit" {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err("Usage: sessions list [--limit N]".to_owned());
                };
                limit = value
                    .parse::<i64>()
                    .map_err(|_| "sessions list --limit must be between 1 and 200".to_owned())?;
            } else if let Some(value) = arg.strip_prefix("--limit=") {
                limit = value
                    .parse::<i64>()
                    .map_err(|_| "sessions list --limit must be between 1 and 200".to_owned())?;
            } else {
                return Err("Usage: sessions list [--limit N]".to_owned());
            }
            index += 1;
        }
        if !(1..=200).contains(&limit) {
            return Err("sessions list --limit must be between 1 and 200".to_owned());
        }
        let rows = list_sessions(
            &self.scope.root,
            &SessionFilters {
                limit: limit as u32,
                ..SessionFilters::default()
            },
        )
        .map_err(|error| error.to_string())?;
        if rows.is_empty() {
            return Ok("No sessions found.".to_owned());
        }
        let mut lines = vec![
            format!(
                "{:<32} {:<12} {:>5}  Title / Preview",
                "ID", "Source", "Msgs"
            ),
            "-".repeat(82),
        ];
        for entry in rows {
            let id: String = entry.session_id.chars().take(32).collect();
            let source: String = entry
                .source
                .filter(|source| !source.is_empty())
                .unwrap_or_else(|| "-".to_owned())
                .chars()
                .take(12)
                .collect();
            let title = entry
                .title
                .filter(|title| !title.trim().is_empty())
                .or(entry.preview)
                .unwrap_or_default()
                .replace(['\n', '\r'], " ");
            let title: String = title.trim().chars().take(60).collect();
            lines.push(format!(
                "{id:<32} {source:<12} {:>5}  {title}",
                entry.message_count
            ));
        }
        Ok(lines.join("\n"))
    }

    fn sessions_stats(&self, args: &[String]) -> Result<String, String> {
        if !args.is_empty() {
            return Err("Usage: sessions stats".to_owned());
        }
        let stats = session_stats(&self.scope.root).map_err(|error| error.to_string())?;
        let mut lines = vec![
            format!("Total sessions: {}", stats.sessions),
            format!("Listable sessions: {}", stats.sessions),
            format!("Total messages: {}", stats.messages),
        ];
        for (source, count) in stats.sources {
            if count > 0 {
                lines.push(format!("  {source}: {count}"));
            }
        }
        Ok(lines.join("\n"))
    }

    async fn sessions_rename(&self, args: &[String]) -> Result<String, String> {
        if args.len() < 2 {
            return Err("Usage: sessions rename <session> <title>".to_owned());
        }
        let target = args[0].as_str();
        let title = args[1..].join(" ");
        let id = match lookup_session_target(&self.scope.root, target)
            .map_err(|error| error.to_string())?
        {
            SessionTargetLookup::Resolved(id) => id,
            SessionTargetLookup::NotFound => {
                return Err(format!("Session '{target}' not found."));
            }
            SessionTargetLookup::AmbiguousPrefix => {
                return Err(format!("Session '{target}' is ambiguous."));
            }
        };
        let parsed = id
            .parse::<hermes_contracts::SessionId>()
            .map_err(|_| format!("Session '{target}' has an invalid id."))?;
        let conflict = hermes_sqlite::set_session_title(self.scope.root.clone(), parsed, &title)
            .await
            .map_err(|error| error.to_string())?;
        if let Some(owner) = conflict.filter(|owner| owner != &id) {
            return Err(format!("Title already in use by session {owner}"));
        }
        Ok(format!("Session '{id}' renamed to: {title}"))
    }

    fn doctor(&self) -> Result<String, String> {
        let mut lines = vec![
            "Hermes Doctor (bounded local diagnostics)".to_owned(),
            format!(
                "Profile: {} | Version: {}",
                self.scope.profile,
                env!("CARGO_PKG_VERSION")
            ),
            String::new(),
        ];
        let config_ok = match read_config(&self.scope.root) {
            Ok(raw) => match hermes_config::document::parse_document(&raw) {
                Ok(_) => {
                    lines.push("✓ config: config.yaml parses".to_owned());
                    true
                }
                Err(error) => {
                    lines.push(format!("✗ config: config.yaml does not parse: {error}"));
                    false
                }
            },
            Err(error) => {
                lines.push(format!("✗ config: config.yaml unreadable: {error:#}"));
                false
            }
        };
        let db_path = self.scope.root.join("sessions.sqlite3");
        if db_path.is_file() {
            match hermes_sqlite::session_store_health(&db_path) {
                Ok(None) => lines.push("✓ sessions: session store opens cleanly".to_owned()),
                Ok(Some(reason)) => {
                    lines.push(format!("✗ sessions: session store is unhealthy: {reason}"));
                }
                Err(error) => lines.push(format!("✗ sessions: {error}")),
            }
        } else {
            lines.push("⚠ sessions: no session store yet".to_owned());
        }
        let logs = self.scope.root.join("logs");
        lines.push(format!(
            "{} logs: {}",
            if logs.is_dir() { "✓" } else { "⚠" },
            if logs.is_dir() {
                "logs directory present"
            } else {
                "logs directory absent"
            }
        ));
        if !config_ok {
            return Err(lines.join("\n"));
        }
        lines.push(String::new());
        lines.push("Result: all blocking checks passed".to_owned());
        Ok(lines.join("\n"))
    }

    fn cron_job_label(job: &Value) -> String {
        let id = job
            .get("id")
            .or_else(|| job.get("job_id"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        let name = job
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .unwrap_or("(unnamed)");
        let state = job
            .get("state")
            .and_then(Value::as_str)
            .or_else(|| {
                job.get("enabled")
                    .and_then(Value::as_bool)
                    .map(|enabled| if enabled { "scheduled" } else { "paused" })
            })
            .unwrap_or("scheduled");
        format!("{name} ({id}) [{state}]")
    }

    fn cron_list(&self, args: &[String]) -> Result<String, String> {
        let mut include_all = false;
        for arg in args {
            if arg == "--all" {
                include_all = true;
            } else {
                return Err("Usage: cron list [--all]".to_owned());
            }
        }
        let jobs = hermes_tools::cronjob_manage::api_cron_list(&self.scope.root, include_all)
            .map_err(|error| format!("cron list failed: {error}"))?;
        if jobs.is_empty() {
            return Ok("No scheduled jobs found.".to_owned());
        }
        Ok(jobs
            .iter()
            .map(Self::cron_job_label)
            .collect::<Vec<_>>()
            .join("\n"))
    }

    fn cron_status(&self, args: &[String]) -> Result<String, String> {
        if !args.is_empty() {
            return Err("Usage: cron status".to_owned());
        }
        let jobs = hermes_tools::cronjob_manage::api_cron_list(&self.scope.root, true)
            .map_err(|error| format!("cron status failed: {error}"))?;
        let enabled = jobs
            .iter()
            .filter(|job| job.get("enabled").and_then(Value::as_bool).unwrap_or(true))
            .count();
        let paused = jobs.len().saturating_sub(enabled);
        Ok(format!(
            "Cron scheduler: idle (in-process scheduler tick is owned by the CLI daemon)\n             Jobs: {} total, {} enabled, {} paused\n             Store: {}",
            jobs.len(),
            enabled,
            paused,
            self.scope.root.join("cron").join("jobs.json").display()
        ))
    }

    fn cron_job_action(
        &self,
        args: &[String],
        usage: &str,
        action: &str,
        handler: impl FnOnce(&Path, &str) -> Result<Option<Value>, String>,
    ) -> Result<String, String> {
        if args.len() != 1 {
            return Err(format!("Usage: {usage}"));
        }
        let job_ref = args[0].trim();
        if job_ref.is_empty() {
            return Err(format!("Usage: {usage}"));
        }
        let job = handler(&self.scope.root, job_ref)
            .map_err(|error| format!("{action} failed: {error}"))?
            .ok_or_else(|| format!("Job not found: {job_ref}"))?;
        Ok(format!("{action} job: {}", Self::cron_job_label(&job)))
    }

    fn cron_pause(&self, args: &[String]) -> Result<String, String> {
        self.cron_job_action(args, "cron pause <job>", "Paused", |root, job_ref| {
            hermes_tools::cronjob_manage::api_cron_pause(
                root,
                job_ref,
                Some("paused from hermes console"),
            )
        })
    }

    fn cron_resume(&self, args: &[String]) -> Result<String, String> {
        self.cron_job_action(args, "cron resume <job>", "Resumed", |root, job_ref| {
            hermes_tools::cronjob_manage::api_cron_resume(root, job_ref)
        })
    }

    fn cron_run(&self, args: &[String]) -> Result<String, String> {
        self.cron_job_action(args, "cron run <job>", "Triggered", |root, job_ref| {
            hermes_tools::cronjob_manage::api_cron_trigger(root, job_ref, None)
        })
    }

    fn sessions_optimize(&self, args: &[String]) -> Result<String, String> {
        let mut force = false;
        for arg in args {
            if arg == "--force" {
                force = true;
            } else {
                return Err("Usage: sessions optimize [--force]".to_owned());
            }
        }
        let _ = force;
        let db_path = self.scope.root.join("sessions.sqlite3");
        if !db_path.is_file() {
            return Ok(format!(
                "No session database at {} (nothing to optimize).",
                db_path.display()
            ));
        }
        hermes_sqlite::optimize_session_store(&self.scope.root)
            .map_err(|error| format!("sessions optimize failed: {error}"))?;
        Ok("Optimized session database.".to_owned())
    }

    fn sessions_repair(&self, args: &[String]) -> Result<String, String> {
        let mut check_only = false;
        let mut no_backup = false;
        for arg in args {
            match arg.as_str() {
                "--check-only" => check_only = true,
                "--no-backup" => no_backup = true,
                _ => {
                    return Err("Usage: sessions repair [--check-only] [--no-backup]".to_owned());
                }
            }
        }
        let db_path = self.scope.root.join("sessions.sqlite3");
        if !db_path.exists() {
            return Ok(format!(
                "No session database at {} (nothing to repair).",
                db_path.display()
            ));
        }
        let reason = hermes_sqlite::session_store_health(&db_path)
            .map_err(|error| format!("Could not check {}: {error}", db_path.display()))?;
        let Some(reason) = reason else {
            return Ok(format!(
                "{} opens cleanly; no repair needed.",
                db_path.display()
            ));
        };
        if check_only {
            return Err(format!(
                "{} does not open cleanly: {reason}",
                db_path.display()
            ));
        }
        let mut backup_path = None;
        if !no_backup {
            let backup = self.scope.root.join(format!(
                "sessions.sqlite3.bak-{}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::copy(&db_path, &backup)
                .map_err(|error| format!("Could not back up {}: {error}", db_path.display()))?;
            backup_path = Some(backup);
        }
        let staged = self.scope.root.join(format!(
            "sessions.sqlite3.recovered-{}",
            uuid::Uuid::new_v4().simple()
        ));
        if let Err(error) = hermes_sqlite::recover_session_database(&db_path, &staged) {
            let _ = std::fs::remove_file(&staged);
            return Err(format!("Repair failed: {error}"));
        }
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let path = if suffix.is_empty() {
                db_path.clone()
            } else {
                self.scope.root.join(format!("sessions.sqlite3{suffix}"))
            };
            let _ = std::fs::remove_file(path);
        }
        std::fs::rename(&staged, &db_path).map_err(|error| {
            let _ = std::fs::remove_file(&staged);
            format!("Repair failed to install recovered database: {error}")
        })?;
        let mut lines = Vec::new();
        if let Some(backup) = backup_path {
            lines.push(format!("backup: {}", backup.display()));
        }
        lines.push("Repaired session database.".to_owned());
        Ok(lines.join("\n"))
    }

    fn logs(&self, args: &[String]) -> Result<String, String> {
        let mut log_name = "agent".to_owned();
        let mut lines = DEFAULT_LOG_LINES;
        let mut index = 0;
        let mut saw_name = false;
        while index < args.len() {
            let arg = args[index].as_str();
            match arg {
                "-f" | "--follow" => {
                    return Err("`logs -f` is not available in Hermes Console.".to_owned());
                }
                "-n" | "--lines" => {
                    index += 1;
                    let Some(value) = args.get(index) else {
                        return Err("Usage: logs [name] [-n N]".to_owned());
                    };
                    lines = value
                        .parse::<usize>()
                        .map_err(|_| "logs --lines must be between 1 and 500".to_owned())?;
                }
                "--level" | "--session" | "--since" | "--component" => {
                    index += 1;
                    if args.get(index).is_none() {
                        return Err(format!("{arg} requires a value"));
                    }
                }
                value if value.starts_with('-') => {
                    return Err(format!("Unsupported logs flag: {value}"));
                }
                value => {
                    if saw_name {
                        return Err("Usage: logs [name] [-n N]".to_owned());
                    }
                    log_name = value.to_owned();
                    saw_name = true;
                }
            }
            index += 1;
        }
        if !(1..=MAX_LOG_LINES).contains(&lines) {
            return Err("logs --lines must be between 1 and 500".to_owned());
        }
        let log_dir = self.scope.root.join("logs");
        if log_name == "list" {
            let Ok(entries) = std::fs::read_dir(&log_dir) else {
                return Err(format!(
                    "No logs directory at {}/logs/",
                    self.scope.root.display()
                ));
            };
            let mut names: Vec<String> = entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect();
            names.sort();
            if names.is_empty() {
                return Ok(format!(
                    "No logs directory at {}/logs/",
                    self.scope.root.display()
                ));
            }
            return Ok(format!(
                "Log files in {}/logs/:\n\n{}",
                self.scope.root.display(),
                names.join("\n")
            ));
        }
        let Some((_, file_name)) = LOG_FILES.iter().find(|(name, _)| *name == log_name) else {
            return Err(format!(
                "Unknown log: {log_name}. Known logs: {}",
                LOG_FILES
                    .iter()
                    .map(|(name, _)| *name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        let path = log_dir.join(file_name);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(format!("No log file at {}", path.display()));
            }
            Err(error) => return Err(format!("Failed to read {}: {error}", path.display())),
        };
        Ok(tail_lines(&text, lines))
    }
}

pub(super) fn profile_scope(profile: &str, root: &Path) -> ConsoleScope {
    ConsoleScope {
        profile: profile.to_owned(),
        root: root.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scope(root: &Path) -> ConsoleScope {
        profile_scope("tester", root)
    }

    #[tokio::test]
    async fn builtins_help_history_clear_and_exit() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = ConsoleEngine::new(scope(dir.path()));
        let help = engine.execute("help", false).await;
        assert_eq!(help.status, ConsoleStatus::Ok);
        assert!(help.output.contains("Hermes Console"));
        assert!(help.output.contains("sessions list"));
        let subject = engine.execute("help config show", false).await;
        assert!(subject.output.contains("config show"));
        let popup = engine.execute("clear", false).await;
        assert_eq!(popup.status, ConsoleStatus::Clear);
        assert_eq!(
            engine.execute("exit", false).await.status,
            ConsoleStatus::Exit
        );
        assert_eq!(
            engine.execute("quit", false).await.status,
            ConsoleStatus::Exit
        );
        let history = engine.execute("history", false).await;
        assert!(history.output.contains("help"));
        assert!(!history.output.contains("clear"));
    }

    #[tokio::test]
    async fn config_set_requires_confirmation_and_writes_profile() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.yaml"), "model:\n  default: old\n").unwrap();
        let mut engine = ConsoleEngine::new(scope(dir.path()));
        let pending = engine
            .execute("config set model.default new-model", false)
            .await;
        assert_eq!(pending.status, ConsoleStatus::ConfirmRequired);
        assert_eq!(pending.confirmation_message, "Update Hermes configuration?");
        assert_eq!(pending.command, "config set model.default new-model");
        let text = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
        assert!(text.contains("old"));
        let confirmed = engine.execute(&pending.command, true).await;
        assert_eq!(confirmed.status, ConsoleStatus::Ok, "{}", confirmed.output);
        let text = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
        assert!(text.contains("new-model"), "{text}");
        let listed = engine.execute("config show", false).await;
        assert_eq!(listed.status, ConsoleStatus::Ok);
        assert!(listed.output.contains("new-model"));
        let path = engine.execute("config path", false).await;
        assert!(path.output.ends_with("config.yaml"));
    }

    #[tokio::test]
    async fn sessions_commands_and_confirmation_flow() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let stats = ConsoleEngine::new(scope(&root))
            .execute("sessions stats", false)
            .await;
        assert_eq!(stats.status, ConsoleStatus::Ok);
        assert!(stats.output.contains("Total sessions: 0"));
        let listed = ConsoleEngine::new(scope(&root))
            .execute("sessions list --limit 5", false)
            .await;
        assert_eq!(listed.status, ConsoleStatus::Ok);
        assert_eq!(listed.output, "No sessions found.");
        let mut engine = ConsoleEngine::new(scope(&root));
        let bad = engine.execute("sessions list --limit 0", false).await;
        assert_eq!(bad.status, ConsoleStatus::Error);
        assert!(bad.output.contains("between 1 and 200"));
        let missing = engine.execute("sessions rename nope title", false).await;
        assert_eq!(missing.status, ConsoleStatus::ConfirmRequired);
        let confirmed = engine.execute("sessions rename nope title", true).await;
        assert_eq!(confirmed.status, ConsoleStatus::Error);
        assert!(confirmed.output.contains("not found"));
    }

    #[tokio::test]
    async fn blocked_and_unsupported_hermes_commands_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = ConsoleEngine::new(scope(dir.path()));
        let blocked = engine.execute("gateway start", false).await;
        assert_eq!(blocked.status, ConsoleStatus::Error);
        assert!(blocked.output.contains("not available in Hermes Console"));
        let pair = engine.execute("sessions delete abc", false).await;
        assert_eq!(pair.status, ConsoleStatus::Error);
        assert!(pair.output.contains("sessions.delete") || pair.output.contains("sessions delete"));
        let unknown = engine.execute("hermes bogus", false).await;
        assert_eq!(unknown.status, ConsoleStatus::Error);
        assert!(
            unknown
                .output
                .contains("Unsupported Hermes Console command: bogus")
        );
    }

    #[tokio::test]
    async fn shell_fallback_only_for_non_hermes_unknown_commands() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ConsoleEngine::new(scope(dir.path()));
        assert!(engine.should_run_in_shell("printf CONSOLE_OK"));
        assert!(engine.should_run_in_shell("sleep 30"));
        assert!(!engine.should_run_in_shell("help"));
        assert!(!engine.should_run_in_shell("hermes status"));
        assert!(!engine.should_run_in_shell("hermes bogus"));
        assert!(!engine.should_run_in_shell("gateway start"));
        assert!(!engine.should_run_in_shell("  "));
    }

    #[tokio::test]
    async fn logs_lists_and_tails_profile_logs() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("agent.log"), "one\ntwo\nthree\n").unwrap();
        let mut engine = ConsoleEngine::new(scope(dir.path()));
        let list = engine.execute("logs list", false).await;
        assert_eq!(list.status, ConsoleStatus::Ok);
        assert!(list.output.contains("agent.log"));
        let tail = engine.execute("logs agent -n 2", false).await;
        assert_eq!(tail.status, ConsoleStatus::Ok);
        assert_eq!(tail.output, "two\nthree");
        let follow = engine.execute("logs agent -f", false).await;
        assert_eq!(follow.status, ConsoleStatus::Error);
        assert!(follow.output.contains("not available"));
    }

    #[tokio::test]
    async fn expanded_doctor_cron_and_session_maintenance_commands() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::write(root.join("config.yaml"), "model:\n  default: demo\n").unwrap();
        hermes_sqlite::initialize_session_store(&root.join("sessions.sqlite3")).unwrap();
        let created = hermes_tools::cronjob_manage::api_cron_create(
            &root,
            &json!({"schedule": "every 1h", "prompt": "ping", "name": "Ping"}),
            None,
        )
        .unwrap();
        let job_id = created["id"].as_str().unwrap().to_owned();
        let mut engine = ConsoleEngine::new(scope(&root));

        let doctor = engine.execute("doctor", false).await;
        assert_eq!(doctor.status, ConsoleStatus::Ok, "{}", doctor.output);
        assert!(
            doctor.output.contains("config.yaml parses"),
            "{}",
            doctor.output
        );
        assert!(
            doctor.output.contains("session store opens cleanly"),
            "{}",
            doctor.output
        );

        let listed = engine.execute("cron list", false).await;
        assert_eq!(listed.status, ConsoleStatus::Ok, "{}", listed.output);
        assert!(listed.output.contains("Ping"), "{}", listed.output);
        let status = engine.execute("cron status", false).await;
        assert_eq!(status.status, ConsoleStatus::Ok, "{}", status.output);
        assert!(status.output.contains("1 total"), "{}", status.output);

        let pause = engine.execute(&format!("cron pause {job_id}"), false).await;
        assert_eq!(pause.status, ConsoleStatus::ConfirmRequired);
        assert_eq!(pause.confirmation_message, "Pause this cron job?");
        let paused = engine.execute(&pause.command, true).await;
        assert_eq!(paused.status, ConsoleStatus::Ok, "{}", paused.output);
        assert!(
            paused.output.contains("Paused job: Ping"),
            "{}",
            paused.output
        );
        let resume = engine
            .execute(&format!("cron resume {job_id}"), false)
            .await;
        assert_eq!(resume.status, ConsoleStatus::ConfirmRequired);
        let resumed = engine.execute(&resume.command, true).await;
        assert_eq!(resumed.status, ConsoleStatus::Ok, "{}", resumed.output);
        assert!(
            resumed.output.contains("Resumed job: Ping"),
            "{}",
            resumed.output
        );
        let run = engine.execute(&format!("cron run {job_id}"), false).await;
        assert_eq!(run.status, ConsoleStatus::ConfirmRequired);
        let triggered = engine.execute(&run.command, true).await;
        assert_eq!(triggered.status, ConsoleStatus::Ok, "{}", triggered.output);
        assert!(
            triggered.output.contains("Triggered job: Ping"),
            "{}",
            triggered.output
        );
        let missing = engine.execute("cron pause missing-job", true).await;
        assert_eq!(missing.status, ConsoleStatus::Error);
        assert!(
            missing.output.contains("Job not found"),
            "{}",
            missing.output
        );

        let optimize = engine.execute("sessions optimize --force", false).await;
        assert_eq!(optimize.status, ConsoleStatus::ConfirmRequired);
        assert_eq!(
            optimize.confirmation_message,
            "Optimize the session database?"
        );
        let optimized = engine.execute(&optimize.command, true).await;
        assert_eq!(optimized.status, ConsoleStatus::Ok, "{}", optimized.output);
        assert!(optimized.output.contains("Optimized session database"));

        let repair = engine
            .execute("sessions repair --check-only --no-backup", false)
            .await;
        assert_eq!(repair.status, ConsoleStatus::ConfirmRequired);
        assert_eq!(repair.confirmation_message, "Repair the session database?");
        let checked = engine.execute(&repair.command, true).await;
        assert_eq!(checked.status, ConsoleStatus::Ok, "{}", checked.output);
        assert!(checked.output.contains("opens cleanly"));

        // Corrupt stores fail check-only with the diagnostic reason instead of an oracle.
        std::fs::write(root.join("sessions.sqlite3"), b"not a sqlite database").unwrap();
        let broken = engine.execute("sessions repair --check-only", true).await;
        assert_eq!(broken.status, ConsoleStatus::Error, "{}", broken.output);
        assert!(
            broken.output.contains("does not open cleanly"),
            "{}",
            broken.output
        );
    }

    #[tokio::test]
    async fn output_is_capped_with_omitted_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = ConsoleEngine::new(scope(dir.path())).with_output_limit(5);
        std::fs::write(
            dir.path().join("config.yaml"),
            "model:\n  default: abcdefghijklmnop\n",
        )
        .unwrap();
        let result = engine.execute("config show", false).await;
        assert_eq!(result.status, ConsoleStatus::Ok);
        assert!(result.output.contains("output truncated"));
        assert!(result.output.contains("bytes omitted"));
    }
}
