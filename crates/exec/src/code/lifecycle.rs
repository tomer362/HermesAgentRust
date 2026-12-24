//! Gateway-lifecycle guard for `execute_code` cells (upstream `tools/code_execution_lifecycle.py`
//! and the process-kill parts of `cron/lifecycle_guard.py`).
//!
//! A cell that merely *prints* or writes a gateway restart command as documentation is inert
//! data; a cell that can start, signal or dynamically execute code is refused when the gateway
//! process itself would be targeted. Inertness is judged conservatively from the cell's
//! straight-line top-level structure (a small Python lexer/parser in this module): no
//! def/lambda/class/comprehension/branch/loop/try, imports only from the upstream inert-module
//! allowlist, no private/dunder/process-shaped attribute access, and every loaded name must be a
//! safe builtin or have been bound by an earlier top-level statement. Anything else keeps the
//! normal refusal, and unparsable/too-complex input fails closed.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

const MAX_LIFECYCLE_MATCH_CHARS: usize = 120;
const MAX_PYTHON_TOKENS: usize = 32_768;
const MAX_BRACKET_DEPTH: usize = 256;

pub const HOST_INTERPRETER_KILL_REJECTION: &str = "Blocked: this command kills every process whose image/name matches the Python interpreter, which is the process hosting this gateway (and this command). Stop only the process you own instead: process(action=\"kill\", session_id=\"proc_…\") for a background job Hermes started, or kill/taskkill by its explicit PID.";

const INERT_IMPORTS: &[&str] = &[
    "base64",
    "collections",
    "csv",
    "dataclasses",
    "datetime",
    "decimal",
    "difflib",
    "enum",
    "fractions",
    "functools",
    "hashlib",
    "html",
    "itertools",
    "json",
    "math",
    "pathlib",
    "pprint",
    "random",
    "re",
    "statistics",
    "string",
    "textwrap",
    "time",
    "unicodedata",
];

const SAFE_BUILTINS: &[&str] = &[
    "abs",
    "all",
    "any",
    "ascii",
    "bin",
    "bool",
    "bytearray",
    "bytes",
    "chr",
    "dict",
    "divmod",
    "enumerate",
    "filter",
    "float",
    "format",
    "frozenset",
    "hash",
    "hex",
    "int",
    "isinstance",
    "issubclass",
    "iter",
    "len",
    "list",
    "map",
    "max",
    "min",
    "next",
    "oct",
    "open",
    "ord",
    "pow",
    "print",
    "range",
    "repr",
    "reversed",
    "round",
    "set",
    "slice",
    "sorted",
    "str",
    "sum",
    "tuple",
    "zip",
    "None",
    "True",
    "False",
    "Exception",
    "ValueError",
    "KeyError",
    "IndexError",
    "TypeError",
    "OSError",
    "StopIteration",
    "RuntimeError",
];

const SINK_ATTRS: &[&str] = &[
    "os",
    "sys",
    "subprocess",
    "system",
    "popen",
    "spawn",
    "exec",
    "eval",
    "kill",
    "killpg",
    "run",
    "call",
    "check_call",
    "check_output",
    "Popen",
    "import_module",
    "builtins",
];
const SINK_ATTR_PREFIXES: &[&str] = &[
    "_",
    "exec",
    "spawn",
    "posix_spawn",
    "popen",
    "kill",
    "fork",
    "startfile",
];
const INTROSPECTION_PREFIXES: &[&str] = &["gi_", "f_", "tb_", "cr_", "ag_"];
const INTROSPECTION_ATTRS: &[&str] = &["get_type_hints"];

const KEYWORDS: &[&str] = &[
    "and", "or", "not", "in", "is", "if", "else", "lambda", "for", "await", "yield", "async", "as",
    "import", "from", "with", "pass", "def", "class", "return", "raise", "assert", "del", "global",
    "nonlocal", "break", "continue", "try", "except", "finally", "while", "elif", "match", "case",
];

static GATEWAY_LIFECYCLE_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)(?:^|[^/\w.\-])hermes(?:\.(?:exe|cmd|bat|com|ps1))?\s+gateway\s+(?:restart|stop|uninstall)\b",
        r"(?i)launchctl\s+(?:kickstart|unload|load|stop|restart|submit|bootstrap|bootout|remove|disable)\b[^\n]*\bhermes[.\-]?gateway",
        r"(?i)systemctl\s+(?:-\S+\s+)*(?:restart|stop|start)\b[^\n]*\bhermes[.\-]?gateway",
        r"(?i)\b(?:p?kill|taskkill|stop-process)\b[^\n]*\bhermes\b[^\n]*\bgateway",
        r"(?i)\b(?:p?kill|taskkill|stop-process)\b[^\n]*\bgateway\b[^\n]*\bhermes",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).expect("gateway lifecycle pattern"))
    .collect()
});

static PROFILE_FLAG_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)hermes\s+(?:-\S+\s+)*(?:--profile=([^\s]+)|(?:-p|--profile)\s+([^\s]+))\s+(?:-\S+\s+)*gateway\s+(?:restart|stop)\b",
    )
    .expect("profile flag lifecycle pattern")
});

static LAUNCHCTL_VERBS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\blaunchctl\s+(?:kickstart|unload|load|stop|restart|bootout|kill|disable|remove)\b",
    )
    .expect("launchctl verbs")
});

static HERMES_GATEWAY_LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bhermes[.\-]?gateway\b").expect("hermes gateway label"));

static KILL_VERB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:kill|taskkill|stop-process)\b").expect("kill verb"));

static LINE_CONTINUATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\\r?\n[ \t]*").expect("line continuation"));
static LINE_CONTINUATION_JOINED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\\r?\n[ \t]*").expect("line continuation joined"));

static INTERPRETER_IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^pythonw?(?:\d+(?:\.\d+)*)?(?:\.exe)?$").expect("interpreter image")
});

static ERE_TAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[.*+?\\\[\](){}|].*$").expect("ere tail"));

static ERE_WILDCARD_ONLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[.*+?$\s]*$").expect("ere wildcard"));

static GATEWAY_CMDLINE_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)hermes_cli|\bhermes\b[^\n]*\bgateway\b|\bgateway\b[^\n]*\bhermes\b")
        .expect("gateway cmdline token")
});

/// Rejection text when `code` may run a gateway-lifecycle command, else `None`.
///
/// `current_profile` matches upstream's profile-flag rule: `hermes -p <other> gateway restart`
/// stays allowed because sibling-profile restarts are legitimate fleet operations.
pub fn lifecycle_guard_rejection_for(code: &str, current_profile: Option<&str>) -> Option<String> {
    if code.is_empty() || !contains_gateway_lifecycle_command_for(code, current_profile) {
        return None;
    }
    if is_inert_python(code) {
        return None;
    }
    if contains_host_interpreter_kill(code) {
        return Some(HOST_INTERPRETER_KILL_REJECTION.to_owned());
    }
    let matched = first_gateway_lifecycle_match(code, current_profile);
    let trigger = matched
        .filter(|span| !span.is_empty())
        .map(|span| {
            let clipped: String = span.chars().take(MAX_LIFECYCLE_MATCH_CHARS).collect();
            format!(" Matched `{clipped}` in the script.")
        })
        .unwrap_or_default();
    Some(format!(
        "Blocked: cannot restart or stop the gateway from inside the gateway process. The gateway would kill this script before it could complete (SIGTERM propagates to child processes).{trigger} Run the lifecycle command from a shell outside the gateway. If the script only prints or writes that text as documentation, write it as straight-line top-level code (no def, lambda, class, loop, if, try or comprehension) that imports only pure stdlib modules (json, pathlib, re, textwrap, ...) and calls no process/shell/dynamic-code API (os, subprocess, exec, terminal, helpers from earlier cells); it is then treated as inert data."
    ))
}

/// Profile-less variant (no profile-flag self-targeting match).
pub fn lifecycle_guard_rejection(code: &str) -> Option<String> {
    lifecycle_guard_rejection_for(code, None)
}

/// Whether `text` contains a gateway lifecycle command shape.
pub fn contains_gateway_lifecycle_command(text: &str) -> bool {
    contains_gateway_lifecycle_command_for(text, None)
}

pub fn contains_gateway_lifecycle_command_for(text: &str, current_profile: Option<&str>) -> bool {
    if text.is_empty() {
        return false;
    }
    let normalized = LINE_CONTINUATION.replace_all(text, " ");
    let joined = LINE_CONTINUATION_JOINED.replace_all(text, "");
    if GATEWAY_LIFECYCLE_PATTERNS
        .iter()
        .any(|pattern| pattern.is_match(&normalized) || pattern.is_match(&joined))
    {
        return true;
    }
    if let Some(profile) = current_profile
        && let Some(captures) = PROFILE_FLAG_PATTERN
            .captures(&normalized)
            .or_else(|| PROFILE_FLAG_PATTERN.captures(&joined))
    {
        let named = captures
            .get(1)
            .or_else(|| captures.get(2))
            .map(|capture| {
                capture
                    .as_str()
                    .trim()
                    .trim_matches(['"', '\''])
                    .to_lowercase()
            })
            .unwrap_or_default();
        if !named.is_empty() && named == profile.trim().to_lowercase() {
            return true;
        }
    }
    if LAUNCHCTL_VERBS.is_match(&normalized) && HERMES_GATEWAY_LABEL.is_match(&normalized) {
        return true;
    }
    for segment in shell_segments(&normalized) {
        let joined = segment.join(" ");
        if !joined.is_empty()
            && GATEWAY_LIFECYCLE_PATTERNS
                .iter()
                .any(|pattern| pattern.is_match(&joined))
        {
            return true;
        }
        let stripped = joined.replace(['[', ']', ','], " ");
        if stripped != joined
            && GATEWAY_LIFECYCLE_PATTERNS
                .iter()
                .any(|pattern| pattern.is_match(&stripped))
        {
            return true;
        }
    }
    contains_host_interpreter_kill(&normalized)
}

fn first_gateway_lifecycle_match(text: &str, current_profile: Option<&str>) -> Option<String> {
    let normalized = LINE_CONTINUATION.replace_all(text, " ");
    let joined = LINE_CONTINUATION_JOINED.replace_all(text, "");
    if let Some(span) = GATEWAY_LIFECYCLE_PATTERNS.iter().find_map(|pattern| {
        pattern
            .find(&normalized)
            .or_else(|| pattern.find(&joined))
            .map(|found| found.as_str().to_owned())
    }) {
        return Some(span);
    }
    if let Some(profile) = current_profile
        && let Some(found) = PROFILE_FLAG_PATTERN.find(&normalized)
    {
        let capture = PROFILE_FLAG_PATTERN.captures(found.as_str());
        if let Some(captures) = capture {
            let named = captures
                .get(1)
                .or_else(|| captures.get(2))
                .map(|capture| {
                    capture
                        .as_str()
                        .trim()
                        .trim_matches(['"', '\''])
                        .to_lowercase()
                })
                .unwrap_or_default();
            if !named.is_empty() && named == profile.trim().to_lowercase() {
                return Some(found.as_str().to_owned());
            }
        }
    }
    for segment in shell_segments(&normalized) {
        let joined = segment.join(" ");
        for candidate in [joined.clone(), joined.replace(['[', ']', ','], " ")] {
            if let Some(span) = GATEWAY_LIFECYCLE_PATTERNS.iter().find_map(|pattern| {
                pattern
                    .find(&candidate)
                    .map(|found| found.as_str().to_owned())
            }) {
                return Some(span);
            }
        }
    }
    None
}

/// Whether `code` is straight-line top-level Python that cannot spawn, signal or dynamically
/// execute code under the upstream conservative rules.
pub fn is_inert_python(code: &str) -> bool {
    let Ok(lines) = logical_lines(code) else {
        return false;
    };
    if lines.is_empty() {
        return true;
    }
    let mut index = 0usize;
    match parse_block(&lines, &mut index, 0, BTreeSet::new()) {
        Ok(_) => index == lines.len(),
        Err(()) => false,
    }
}

// ---------------------------------------------------------------------------
// Host interpreter kill detection (upstream Branch E subset)
// ---------------------------------------------------------------------------

fn executable_name(token: &str) -> String {
    let token = token.trim_matches(['"', '\'']);
    let name = token.rsplit(['/', '\\']).next().unwrap_or(token);
    let lower = name.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_owned()
}

fn strip_punctuation(token: &str) -> String {
    token
        .trim_matches(|ch: char| {
            matches!(
                ch,
                '[' | ']' | ',' | '(' | ')' | '{' | '}' | '"' | '\'' | ';' | '|'
            ) || ch.is_whitespace()
        })
        .trim_start_matches("$(")
        .to_owned()
}

fn shell_segments(text: &str) -> Vec<Vec<String>> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut token = String::new();
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    let flush_token = |token: &mut String, current: &mut Vec<String>| {
        let raw = std::mem::take(token);
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let cleaned = strip_punctuation(trimmed);
            if !cleaned.is_empty() {
                current.push(cleaned);
            }
        }
    };
    while let Some(ch) = chars.next() {
        match quote {
            Some(open) => {
                if ch == '\\' && open == '"' {
                    if let Some(next) = chars.next() {
                        token.push(next);
                    }
                } else if ch == open {
                    quote = None;
                } else {
                    token.push(ch);
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                }
                '\\' => {
                    if let Some(next) = chars.next()
                        && next != '\n'
                    {
                        token.push(next);
                    }
                }
                '\n' | ';' | '|' | '&' => {
                    flush_token(&mut token, &mut current);
                    if !current.is_empty() {
                        segments.push(std::mem::take(&mut current));
                    }
                }
                '[' | ']' | '(' | ')' | '{' | '}' | ',' => {
                    flush_token(&mut token, &mut current);
                }
                _ if ch.is_whitespace() => flush_token(&mut token, &mut current),
                _ => token.push(ch),
            },
        }
    }
    flush_token(&mut token, &mut current);
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

fn is_interpreter_image(value: &str, substring: bool) -> bool {
    let cleaned = value.trim().trim_matches(['"', '\'']).to_ascii_lowercase();
    let name = cleaned.strip_suffix(".exe").unwrap_or(&cleaned);
    if name.is_empty() {
        return false;
    }
    if let Some(prefix) = name.strip_suffix('*') {
        return "python".starts_with(prefix);
    }
    if INTERPRETER_IMAGE.is_match(&cleaned) {
        return true;
    }
    substring && name.len() >= 2 && "python".starts_with(name)
}

fn pattern_reaches_host_interpreter(pattern: &str, full_cmdline: bool, exact: bool) -> bool {
    let core = pattern
        .trim()
        .trim_matches(['"', '\''])
        .trim_start_matches('^')
        .trim_end_matches('$')
        .trim_end_matches('*');
    let (head, rest) = if full_cmdline {
        core.split_once(' ').unwrap_or((core, ""))
    } else {
        (core, "")
    };
    let mut head = head.trim();
    let mut rest = rest;
    let mut stripped_head = head;
    if let Some(found) = ERE_TAIL.find(head) {
        stripped_head = &head[..found.start()];
        rest = if full_cmdline {
            rest
        } else {
            &head[found.start()..]
        };
    }
    head = stripped_head;
    if !is_interpreter_image(head, !exact) {
        return full_cmdline && GATEWAY_CMDLINE_TOKEN.is_match(core);
    }
    let rest = rest.trim();
    rest.is_empty()
        || ERE_WILDCARD_ONLY.is_match(rest)
        || rest.to_ascii_lowercase().contains("hermes")
}

fn killer_targets_host_interpreter(name: &str, args: &[String]) -> bool {
    match name {
        "pkill" | "pgrep" | "killall" | "pidof" => {
            let exact = name == "pidof"
                || (name == "killall"
                    && !args
                        .iter()
                        .any(|arg| matches!(arg.as_str(), "-r" | "--regexp" | "-x" | "--exact")));
            let full_cmdline = matches!(name, "pkill" | "pgrep")
                && args
                    .iter()
                    .any(|arg| matches!(arg.as_str(), "-f" | "--full"));
            let value_options: &[&str] = match name {
                "pkill" | "pgrep" => &[
                    "-g",
                    "--pgroup",
                    "-G",
                    "--group",
                    "-P",
                    "--parent",
                    "-s",
                    "--session",
                    "-t",
                    "--terminal",
                    "-u",
                    "--euid",
                    "-U",
                    "--uid",
                    "-F",
                    "--pidfile",
                    "--ns",
                    "--nslist",
                    "-d",
                    "--delimiter",
                    "--signal",
                    "-O",
                    "--older",
                    "-r",
                    "--runstates",
                    "--cgroup",
                    "-A",
                    "--ignore-ancestors",
                ],
                "killall" => &[
                    "-s",
                    "--signal",
                    "-u",
                    "--user",
                    "-o",
                    "--older-than",
                    "-y",
                    "--younger-than",
                    "-n",
                    "--ns",
                    "-Z",
                    "--context",
                ],
                _ => &["-o", "--omit-pid", "-S", "--separator"],
            };
            let mut operands: Vec<&str> = Vec::new();
            let mut position = 0usize;
            while position < args.len() {
                let token = args[position].as_str();
                if token == "--" {
                    operands.extend(args[position + 1..].iter().map(String::as_str));
                    break;
                }
                if value_options.contains(&token) {
                    position += 2;
                    continue;
                }
                if !token.starts_with('-') {
                    operands.push(token);
                }
                position += 1;
            }
            operands
                .iter()
                .any(|operand| pattern_reaches_host_interpreter(operand, full_cmdline, exact))
        }
        "taskkill" => {
            for position in 0..args.len().saturating_sub(1) {
                let option = args[position]
                    .trim_start_matches(['/', '-'])
                    .to_ascii_lowercase();
                let value = &args[position + 1];
                if option == "im" && is_interpreter_image(value, false) {
                    return true;
                }
                if option == "fi" {
                    let lower = value.to_ascii_lowercase();
                    if let Some(rest) = lower
                        .trim_start()
                        .trim_start_matches(['"', '\''])
                        .strip_prefix("imagename")
                        && let Some(rest) = rest.trim_start().strip_prefix("eq")
                        && is_interpreter_image(rest.trim(), false)
                    {
                        return true;
                    }
                }
            }
            false
        }
        "stop-process" | "get-process" => {
            let mut values: Vec<&str> = Vec::new();
            for (position, token) in args.iter().enumerate() {
                let (option, inline) = match token.split_once(':') {
                    Some((option, inline)) => (option, inline),
                    None => (token.as_str(), ""),
                };
                let option = option.to_ascii_lowercase();
                if matches!(option.as_str(), "-name" | "-processname" | "-n") {
                    if !inline.is_empty() {
                        values.push(inline);
                    } else if let Some(next) = args.get(position + 1) {
                        values.push(next);
                    }
                } else if name == "get-process"
                    && !token.starts_with('-')
                    && (position == 0 || !args[position - 1].starts_with('-'))
                {
                    values.push(token);
                }
            }
            values.iter().any(|value| {
                value
                    .split(',')
                    .any(|part| is_interpreter_image(part, false))
            })
        }
        _ => false,
    }
}

fn segment_names_host_interpreter(tokens: &[String], killers: &[&str]) -> bool {
    for (position, token) in tokens.iter().enumerate() {
        let name = executable_name(token);
        if killers.contains(&name.as_str())
            && killer_targets_host_interpreter(&name, &tokens[position + 1..])
        {
            return true;
        }
    }
    false
}

fn quoted_string_contents(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let quote = chars[i];
        if quote != '\'' && quote != '"' {
            i += 1;
            continue;
        }
        let mut content = String::new();
        i += 1;
        while i < chars.len() && chars[i] != quote {
            if chars[i] == '\\' && i + 1 < chars.len() {
                content.push(chars[i + 1]);
                i += 2;
                continue;
            }
            content.push(chars[i]);
            i += 1;
        }
        if i < chars.len() {
            i += 1;
        }
        if content.contains(char::is_whitespace) {
            out.push(content);
        }
    }
    out
}

/// Whether `text` targets the Python interpreter hosting the gateway with a name/image killer.
pub fn contains_host_interpreter_kill(text: &str) -> bool {
    if contains_host_interpreter_kill_plain(text) {
        return true;
    }
    let normalized = LINE_CONTINUATION.replace_all(text, " ");
    quoted_string_contents(&normalized)
        .iter()
        .any(|content| contains_host_interpreter_kill_plain(content))
}

fn contains_host_interpreter_kill_plain(text: &str) -> bool {
    let normalized = LINE_CONTINUATION.replace_all(text, " ");
    let kill_verb_present = KILL_VERB.is_match(&normalized);
    let name_killers = ["pkill", "killall", "taskkill", "stop-process"];
    let name_enumerators = ["pgrep", "pidof", "get-process"];
    for segment in shell_segments(&normalized) {
        let joined = segment.join(" ");
        let stripped = joined.replace(['[', ']', ','], " ");
        let variants: Vec<Vec<String>> = if stripped != joined {
            vec![
                segment.clone(),
                stripped.split_whitespace().map(str::to_owned).collect(),
            ]
        } else {
            vec![segment.clone()]
        };
        for tokens in variants {
            if segment_names_host_interpreter(&tokens, &name_killers) {
                return true;
            }
            if kill_verb_present && segment_names_host_interpreter(&tokens, &name_enumerators) {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Conservative Python lexer / straight-line classifier
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum PyTok {
    Name(String),
    Str { formatted: bool },
    Num,
    Op(String),
}

#[derive(Clone, Debug)]
struct LogicalLine {
    indent: usize,
    tokens: Vec<PyTok>,
}

fn is_ident_start(ch: char) -> bool {
    ch == '_' || ch.is_alphabetic()
}

fn is_ident_continue(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

fn is_string_prefix(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 2
        && text
            .chars()
            .all(|ch| matches!(ch, 'r' | 'R' | 'b' | 'B' | 'u' | 'U' | 'f' | 'F'))
}

fn scan_string(
    chars: &[char],
    start: usize,
    quote: char,
    skip: usize,
) -> Result<(usize, bool, bool), ()> {
    let n = chars.len();
    let triple = skip == 3;
    let mut i = start + skip;
    if triple {
        while i + 2 < n {
            if chars[i] == quote && chars[i + 1] == quote && chars[i + 2] == quote {
                return Ok((i + 3, true, false));
            }
            i += 1;
        }
        return Err(());
    }
    while i < n {
        let ch = chars[i];
        if ch == '\\' {
            if i + 1 < n {
                i += 2;
                continue;
            }
            return Err(());
        }
        if ch == quote {
            let end = i + 1;
            return Ok((end, false, false));
        }
        if ch == '\n' || ch == '\r' {
            return Err(());
        }
        i += 1;
    }
    Err(())
}

fn logical_lines(code: &str) -> Result<Vec<LogicalLine>, ()> {
    let chars: Vec<char> = code.chars().collect();
    let n = chars.len();
    let mut lines: Vec<LogicalLine> = Vec::new();
    let mut tokens: Vec<PyTok> = Vec::new();
    let mut current_indent: Option<usize> = None;
    let mut depth: usize = 0;
    let mut i = 0usize;
    let mut at_line_start = true;
    let mut total_tokens = 0usize;
    let push_token = |tokens: &mut Vec<PyTok>, token: PyTok, total: &mut usize| -> Result<(), ()> {
        *total += 1;
        if *total > MAX_PYTHON_TOKENS {
            return Err(());
        }
        tokens.push(token);
        Ok(())
    };
    while i < n {
        if at_line_start {
            let mut indent = 0usize;
            while i < n && matches!(chars[i], ' ' | '\t') {
                indent += if chars[i] == '\t' { 8 } else { 1 };
                i += 1;
            }
            if tokens.is_empty() && depth == 0 {
                current_indent = Some(indent);
            }
            at_line_start = false;
            continue;
        }
        let ch = chars[i];
        match ch {
            '\r' => {
                i += 1;
            }
            '\n' => {
                if depth > 0 {
                    i += 1;
                    at_line_start = true;
                    continue;
                }
                if !tokens.is_empty() {
                    lines.push(LogicalLine {
                        indent: current_indent.unwrap_or(0),
                        tokens: std::mem::take(&mut tokens),
                    });
                    current_indent = None;
                } else {
                    current_indent = None;
                }
                i += 1;
                at_line_start = true;
            }
            '\\' => {
                if i + 1 < n && chars[i + 1] == '\n' {
                    i += 2;
                    at_line_start = true;
                } else if i + 2 < n && chars[i + 1] == '\r' && chars[i + 2] == '\n' {
                    i += 3;
                    at_line_start = true;
                } else {
                    return Err(());
                }
            }
            '#' => {
                while i < n && chars[i] != '\n' {
                    i += 1;
                }
            }
            ' ' | '\t' => i += 1,
            '\'' | '"' => {
                let triple = i + 2 < n && chars[i + 1] == ch && chars[i + 2] == ch;
                let (end, _, _) = scan_string(&chars, i, ch, if triple { 3 } else { 1 })?;
                push_token(
                    &mut tokens,
                    PyTok::Str { formatted: false },
                    &mut total_tokens,
                )?;
                i = end;
            }
            _ if ch.is_ascii_digit()
                || (ch == '.' && i + 1 < n && chars[i + 1].is_ascii_digit()) =>
            {
                let start = i;
                i += 1;
                while i < n
                    && (chars[i].is_ascii_alphanumeric()
                        || matches!(chars[i], '.' | '_' | 'e' | 'E' | '+' | '-')
                            && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '.' | '_')))
                {
                    i += 1;
                }
                if i == start {
                    return Err(());
                }
                push_token(&mut tokens, PyTok::Num, &mut total_tokens)?;
            }
            _ if is_ident_start(ch) => {
                let start = i;
                i += 1;
                while i < n && is_ident_continue(chars[i]) {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                if i < n && matches!(chars[i], '\'' | '"') && is_string_prefix(&word) {
                    let quote = chars[i];
                    let triple = i + 2 < n && chars[i + 1] == quote && chars[i + 2] == quote;
                    let formatted = word.chars().any(|ch| ch == 'f' || ch == 'F');
                    let (end, _, _) = scan_string(&chars, i, quote, if triple { 3 } else { 1 })?;
                    push_token(&mut tokens, PyTok::Str { formatted }, &mut total_tokens)?;
                    i = end;
                } else {
                    push_token(&mut tokens, PyTok::Name(word), &mut total_tokens)?;
                }
            }
            _ => {
                let rest: String = chars[i..n.min(i + 3)].iter().collect();
                let ops3 = ["**=", "//=", "<<=", ">>="];
                let ops2 = [
                    ":=", "==", "!=", "<=", ">=", "->", "+=", "-=", "*=", "/=", "%=", "&=", "|=",
                    "^=", "**", "//", "<<", ">>",
                ];
                let mut matched: Option<&str> = None;
                if rest.len() >= 3 && ops3.contains(&&rest[..3]) {
                    matched = Some(&rest[..3]);
                } else if rest.len() >= 2 && ops2.contains(&&rest[..2]) {
                    matched = Some(&rest[..2]);
                }
                let op = match matched {
                    Some(op) => {
                        i += op.len();
                        op.to_owned()
                    }
                    None => {
                        i += 1;
                        ch.to_string()
                    }
                };
                match op.as_str() {
                    "(" | "[" | "{" => {
                        depth += 1;
                        if depth > MAX_BRACKET_DEPTH {
                            return Err(());
                        }
                    }
                    ")" | "]" | "}" => {
                        depth = depth.checked_sub(1).ok_or(())?;
                    }
                    _ => {}
                }
                push_token(&mut tokens, PyTok::Op(op), &mut total_tokens)?;
            }
        }
    }
    if depth != 0 {
        return Err(());
    }
    if !tokens.is_empty() {
        lines.push(LogicalLine {
            indent: current_indent.unwrap_or(0),
            tokens,
        });
    }
    Ok(lines)
}

fn token_name(token: &PyTok) -> Option<&str> {
    match token {
        PyTok::Name(name) => Some(name.as_str()),
        _ => None,
    }
}

fn token_op(token: &PyTok) -> Option<&str> {
    match token {
        PyTok::Op(op) => Some(op.as_str()),
        _ => None,
    }
}

fn is_inert_import(name: &str) -> bool {
    let root = name.split('.').next().unwrap_or(name);
    INERT_IMPORTS.contains(&root)
}

fn attr_reaches_process(attr: &str) -> bool {
    SINK_ATTRS.contains(&attr)
        || INTROSPECTION_ATTRS.contains(&attr)
        || SINK_ATTR_PREFIXES
            .iter()
            .chain(INTROSPECTION_PREFIXES.iter())
            .any(|prefix| attr.starts_with(prefix))
}

/// Check a value/expression token slice: no scope/flow constructs, no f-strings, no unbound or
/// process-shaped attribute access.
fn check_expr(tokens: &[PyTok], bound: &BTreeSet<String>) -> Result<(), ()> {
    let mut i = 0usize;
    while i < tokens.len() {
        match &tokens[i] {
            PyTok::Str { formatted } => {
                if *formatted {
                    return Err(());
                }
            }
            PyTok::Op(op) => {
                if op == ":=" {
                    return Err(());
                }
            }
            PyTok::Name(name) => {
                if i > 0 && token_op(&tokens[i - 1]) == Some(".") {
                    if attr_reaches_process(name) {
                        return Err(());
                    }
                    i += 1;
                    continue;
                }
                if matches!(
                    name.as_str(),
                    "lambda" | "for" | "await" | "yield" | "async"
                ) {
                    return Err(());
                }
                if matches!(
                    name.as_str(),
                    "and" | "or" | "not" | "in" | "is" | "if" | "else"
                ) {
                    i += 1;
                    continue;
                }
                if KEYWORDS.contains(&name.as_str()) {
                    return Err(());
                }
                // A keyword argument name inside a call (`open(path, encoding="utf-8")`).
                if tokens.get(i + 1).and_then(token_op) == Some("=") {
                    i += 1;
                    continue;
                }
                if !SAFE_BUILTINS.contains(&name.as_str()) && !bound.contains(name) {
                    return Err(());
                }
            }
            PyTok::Num => {}
        }
        i += 1;
    }
    Ok(())
}

fn collect_target_names(
    tokens: &[PyTok],
    bound: &BTreeSet<String>,
) -> Result<BTreeSet<String>, ()> {
    let mut names = BTreeSet::new();
    let mut i = 0usize;
    let mut subscript_depth = 0usize;
    while i < tokens.len() {
        match &tokens[i] {
            PyTok::Op(op) if op == "[" => {
                subscript_depth += 1;
                if let Some(prev) = i.checked_sub(1).and_then(|idx| tokens.get(idx))
                    && let PyTok::Name(name) = prev
                {
                    // `a[i] = ...` loads `a` and index names from the current scope.
                    if !SAFE_BUILTINS.contains(&name.as_str()) && !bound.contains(name) {
                        return Err(());
                    }
                }
            }
            PyTok::Op(op) if op == "]" => {
                subscript_depth = subscript_depth.saturating_sub(1);
            }
            PyTok::Op(op) if op == "." => {
                let Some(PyTok::Name(attr)) = tokens.get(i + 1) else {
                    return Err(());
                };
                if attr_reaches_process(attr) {
                    return Err(());
                }
                i += 2;
                continue;
            }
            PyTok::Name(name) => {
                if i > 0 && token_op(&tokens[i - 1]) == Some(".") {
                    i += 1;
                    continue;
                }
                if subscript_depth > 0 {
                    if !SAFE_BUILTINS.contains(&name.as_str()) && !bound.contains(name) {
                        return Err(());
                    }
                } else if matches!(name.as_str(), "and" | "or" | "not" | "in" | "is") {
                    // not valid in a target, fail closed
                    return Err(());
                } else {
                    names.insert(name.clone());
                }
            }
            PyTok::Str { formatted } if *formatted => return Err(()),
            _ => {}
        }
        i += 1;
    }
    Ok(names)
}

fn split_top_level(tokens: &[PyTok], separator: &str) -> Vec<Vec<PyTok>> {
    let mut parts: Vec<Vec<PyTok>> = Vec::new();
    let mut current: Vec<PyTok> = Vec::new();
    let mut depth = 0usize;
    for token in tokens {
        match token_op(token) {
            Some("(") | Some("[") | Some("{") => depth += 1,
            Some(")") | Some("]") | Some("}") => depth = depth.saturating_sub(1),
            Some(op) if op == separator && depth == 0 => {
                parts.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(token.clone());
    }
    parts.push(current);
    parts
}

fn parse_import(tokens: &[PyTok], bound: &mut BTreeSet<String>) -> Result<(), ()> {
    if tokens.len() < 2 || token_name(&tokens[0]) != Some("import") {
        return Err(());
    }
    for part in split_top_level(&tokens[1..], ",") {
        if part.is_empty() {
            return Err(());
        }
        let mut name_tokens: Vec<&str> = Vec::new();
        let mut alias: Option<&str> = None;
        let mut i = 0usize;
        while i < part.len() {
            match &part[i] {
                PyTok::Name(word) if word == "as" => {
                    let Some(PyTok::Name(as_name)) = part.get(i + 1) else {
                        return Err(());
                    };
                    alias = Some(as_name.as_str());
                    i += 2;
                    if i != part.len() {
                        return Err(());
                    }
                    break;
                }
                PyTok::Name(word) => {
                    name_tokens.push(word.as_str());
                    if let Some(op) = part.get(i + 1).and_then(token_op) {
                        if op != "." {
                            return Err(());
                        }
                    } else if i + 1 != part.len() {
                        return Err(());
                    }
                }
                PyTok::Op(op) if op == "." => {
                    if name_tokens.is_empty() {
                        return Err(());
                    }
                }
                _ => return Err(()),
            }
            i += 1;
        }
        if name_tokens.is_empty() {
            return Err(());
        }
        // Validate dotted shape: name tokens must be separated by dots; reject `a b`.
        let mut expect_name = true;
        for token in &part {
            match token {
                PyTok::Name(word) if word == "as" => break,
                PyTok::Name(_) => {
                    if !expect_name {
                        return Err(());
                    }
                    expect_name = false;
                }
                PyTok::Op(op) if op == "." => {
                    if expect_name {
                        return Err(());
                    }
                    expect_name = true;
                }
                _ => return Err(()),
            }
        }
        if expect_name {
            return Err(());
        }
        let module = name_tokens.join(".");
        if !is_inert_import(&module) {
            return Err(());
        }
        let bound_name = alias
            .map(str::to_owned)
            .unwrap_or_else(|| name_tokens[0].to_owned());
        bound.insert(bound_name);
    }
    Ok(())
}

fn parse_from(tokens: &[PyTok], bound: &mut BTreeSet<String>) -> Result<(), ()> {
    if tokens.len() < 4 || token_name(&tokens[0]) != Some("from") {
        return Err(());
    }
    let mut i = 1usize;
    let mut module_parts: Vec<String> = Vec::new();
    let mut expect_name = true;
    let mut found_import = false;
    while i < tokens.len() {
        match &tokens[i] {
            PyTok::Name(word) if word == "import" => {
                found_import = true;
                break;
            }
            PyTok::Name(word) => {
                if !expect_name {
                    return Err(());
                }
                module_parts.push(word.clone());
                expect_name = false;
            }
            PyTok::Op(op) if op == "." => {
                if expect_name || module_parts.is_empty() {
                    // relative import or leading dot
                    return Err(());
                }
                expect_name = true;
            }
            _ => return Err(()),
        }
        i += 1;
    }
    if !found_import || expect_name {
        return Err(());
    }
    let module = module_parts.join(".");
    if module.is_empty() || !is_inert_import(&module) {
        return Err(());
    }
    let import_tokens = &tokens[i + 1..];
    if import_tokens.is_empty() {
        return Err(());
    }
    for part in split_top_level(import_tokens, ",") {
        if part.is_empty() {
            return Err(());
        }
        let mut imported: Option<&str> = None;
        let mut alias: Option<&str> = None;
        let mut j = 0usize;
        while j < part.len() {
            match &part[j] {
                PyTok::Name(word) if word == "as" => {
                    let Some(PyTok::Name(as_name)) = part.get(j + 1) else {
                        return Err(());
                    };
                    alias = Some(as_name.as_str());
                    j += 2;
                    if j != part.len() {
                        return Err(());
                    }
                    break;
                }
                PyTok::Name(word) if imported.is_none() => {
                    if word == "*" {
                        return Err(());
                    }
                    imported = Some(word.as_str());
                    j += 1;
                }
                _ => return Err(()),
            }
        }
        let Some(imported) = imported else {
            return Err(());
        };
        bound.insert(
            alias
                .unwrap_or(imported)
                .split('.')
                .next()
                .unwrap_or(imported)
                .to_owned(),
        );
    }
    Ok(())
}

fn parse_simple(tokens: &[PyTok], bound: &BTreeSet<String>) -> Result<BTreeSet<String>, ()> {
    if tokens.is_empty() {
        return Err(());
    }
    // Reject augmented assignment and statement separators at top level.
    let mut depth = 0usize;
    let mut top_eq: Vec<usize> = Vec::new();
    let mut top_colon: Option<usize> = None;
    for (index, token) in tokens.iter().enumerate() {
        match token_op(token) {
            Some("(") | Some("[") | Some("{") => depth += 1,
            Some(")") | Some("]") | Some("}") => depth = depth.saturating_sub(1),
            Some(op)
                if depth == 0
                    && matches!(
                        op,
                        "+=" | "-="
                            | "*="
                            | "/="
                            | "%="
                            | "&="
                            | "|="
                            | "^="
                            | "**="
                            | "//="
                            | "<<="
                            | ">>="
                            | ";"
                    ) =>
            {
                return Err(());
            }
            Some(":=") => return Err(()),
            Some("=") if depth == 0 => top_eq.push(index),
            Some(":") if depth == 0 && top_colon.is_none() => top_colon = Some(index),
            _ => {}
        }
    }
    if let Some(colon) = top_colon {
        // AnnAssign (optional value) or unsupported syntax; dict/slice colons are nested.
        let before_eq = top_eq.first().copied().filter(|eq| *eq > colon);
        if before_eq.is_none() && !top_eq.is_empty() {
            return Err(());
        }
        let target_tokens = &tokens[..colon];
        let value_eq = top_eq.first().copied();
        let (annotation_end, value_tokens) = match value_eq {
            Some(eq) => (eq, Some(&tokens[eq + 1..])),
            None => (tokens.len(), None),
        };
        let annotation_tokens = &tokens[colon + 1..annotation_end];
        if target_tokens.is_empty() || annotation_tokens.is_empty() {
            return Err(());
        }
        let mut new_bound = bound.clone();
        if let Some(value) = value_tokens {
            if value.is_empty() {
                return Err(());
            }
            check_expr(value, bound)?;
            let targets = collect_target_names(target_tokens, bound)?;
            new_bound.extend(targets);
        } else {
            collect_target_names(target_tokens, bound)?;
        }
        check_expr(annotation_tokens, bound)?;
        return Ok(new_bound);
    }
    if !top_eq.is_empty() {
        let mut segments: Vec<&[PyTok]> = Vec::new();
        let mut start = 0usize;
        for &eq in &top_eq {
            if eq == start {
                return Err(());
            }
            segments.push(&tokens[start..eq]);
            start = eq + 1;
        }
        if start >= tokens.len() {
            return Err(());
        }
        segments.push(&tokens[start..]);
        let value = segments.pop().ok_or(())?;
        if value.is_empty() || segments.is_empty() {
            return Err(());
        }
        check_expr(value, bound)?;
        let mut new_bound = bound.clone();
        for target in segments {
            if target.is_empty() {
                return Err(());
            }
            check_expr_target_shape(target)?;
            let names = collect_target_names(target, bound)?;
            new_bound.extend(names);
        }
        return Ok(new_bound);
    }
    check_expr(tokens, bound)?;
    Ok(bound.clone())
}

fn check_expr_target_shape(tokens: &[PyTok]) -> Result<(), ()> {
    // The target side must be a valid tuple/list/name/attribute/subscript target; reject calls
    // and operators that cannot be assignment targets.
    let mut i = 0usize;
    while i < tokens.len() {
        match &tokens[i] {
            PyTok::Name(name) => {
                if KEYWORDS.contains(&name.as_str()) {
                    return Err(());
                }
                if i > 0 && token_op(&tokens[i - 1]) == Some(".") {
                    i += 1;
                    continue;
                }
                if tokens.get(i + 1).and_then(token_op) == Some("(") {
                    return Err(());
                }
            }
            PyTok::Op(op)
                if matches!(
                    op.as_str(),
                    "(" | ")" | "[" | "]" | "{" | "}" | "," | "." | "*" | ":"
                ) => {}
            _ => return Err(()),
        }
        i += 1;
    }
    Ok(())
}

fn parse_with(
    lines: &[LogicalLine],
    index: &mut usize,
    header_tokens: &[PyTok],
    bound: BTreeSet<String>,
    indent: usize,
) -> Result<BTreeSet<String>, ()> {
    // Find the header colon at top level.
    let mut depth = 0usize;
    let mut colon = None;
    for (i, token) in header_tokens.iter().enumerate() {
        match token_op(token) {
            Some("(") | Some("[") | Some("{") => depth += 1,
            Some(")") | Some("]") | Some("}") => depth = depth.saturating_sub(1),
            Some(":") if depth == 0 => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
    }
    let colon = colon.ok_or(())?;
    let items = &header_tokens[1..colon];
    if items.is_empty() {
        return Err(());
    }
    let inline_body: Vec<PyTok> = header_tokens[colon + 1..].to_vec();
    let mut header_bindings: BTreeSet<String> = BTreeSet::new();
    for item in split_top_level(items, ",") {
        if item.is_empty() {
            return Err(());
        }
        let mut expr_tokens: Vec<PyTok> = Vec::new();
        let mut target_tokens: Vec<PyTok> = Vec::new();
        let mut in_as = false;
        let mut item_depth = 0usize;
        for token in &item {
            match token_op(token) {
                Some("(") | Some("[") | Some("{") => item_depth += 1,
                Some(")") | Some("]") | Some("}") => item_depth = item_depth.saturating_sub(1),
                _ => {}
            }
            if item_depth == 0 && token_name(token) == Some("as") {
                if in_as {
                    return Err(());
                }
                in_as = true;
                continue;
            }
            if in_as {
                target_tokens.push(token.clone());
            } else {
                expr_tokens.push(token.clone());
            }
        }
        if expr_tokens.is_empty() {
            return Err(());
        }
        check_expr(&expr_tokens, &bound)?;
        if !target_tokens.is_empty() {
            let names = collect_target_names(&target_tokens, &bound)?;
            header_bindings.extend(names);
        }
    }
    let mut inner_bound = bound.clone();
    inner_bound.extend(header_bindings);
    if !inline_body.is_empty() {
        inner_bound = parse_simple(&inline_body, &inner_bound)?;
        return Ok(inner_bound);
    }
    if *index >= lines.len() || lines[*index].indent <= indent {
        return Err(());
    }
    let body_indent = lines[*index].indent;
    inner_bound = parse_block(lines, index, body_indent, inner_bound)?;
    if *index < lines.len() && lines[*index].indent > indent {
        return Err(());
    }
    Ok(inner_bound)
}

fn parse_statement(
    lines: &[LogicalLine],
    index: &mut usize,
    line: &LogicalLine,
    bound: BTreeSet<String>,
) -> Result<BTreeSet<String>, ()> {
    let tokens = &line.tokens;
    let Some(first) = token_name(&tokens[0]) else {
        if token_op(&tokens[0]) == Some("@") {
            return Err(());
        }
        return parse_simple(tokens, &bound);
    };
    match first {
        "with" => parse_with(lines, index, tokens, bound, line.indent),
        "import" => {
            let mut new_bound = bound;
            parse_import(tokens, &mut new_bound)?;
            Ok(new_bound)
        }
        "from" => {
            let mut new_bound = bound;
            parse_from(tokens, &mut new_bound)?;
            Ok(new_bound)
        }
        "pass" => {
            if tokens.len() == 1 {
                Ok(bound)
            } else {
                Err(())
            }
        }
        "def" | "async" | "class" | "if" | "elif" | "else" | "for" | "while" | "try" | "except"
        | "finally" | "match" | "case" | "return" | "raise" | "assert" | "del" | "global"
        | "nonlocal" | "break" | "continue" | "yield" | "await" | "lambda" => Err(()),
        _ => parse_simple(tokens, &bound),
    }
}

fn parse_block(
    lines: &[LogicalLine],
    index: &mut usize,
    indent: usize,
    mut bound: BTreeSet<String>,
) -> Result<BTreeSet<String>, ()> {
    while *index < lines.len() {
        let line = &lines[*index];
        if line.indent < indent {
            break;
        }
        if line.indent > indent {
            return Err(());
        }
        *index += 1;
        bound = parse_statement(lines, index, line, bound)?;
    }
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CMD: &str = "sudo systemctl restart hermes-gateway.service";

    #[test]
    fn documentation_only_cells_are_inert() {
        for code in [
            format!("print(\"this script only prints; the command is: {CMD}\")"),
            format!(
                "doc = \"Runbook:\\n    {CMD}\\n\"\nopen(\"runbook.md\", \"w\", encoding=\"utf-8\").write(doc)"
            ),
            format!(
                "import json, pathlib\npathlib.Path(\"notes.md\").write_text(json.dumps({{\"fix\": \"{CMD}\"}}))"
            ),
            format!("with open(\"runbook.md\", \"w\") as fh:\n    fh.write(\"{CMD}\")"),
            "doc = '''line one\nline two'''\nprint(doc)".to_owned(),
        ] {
            assert!(is_inert_python(&code), "expected inert: {code}");
            assert_eq!(lifecycle_guard_rejection(&code), None, "{code}");
        }
    }

    #[test]
    fn cells_that_can_reach_a_process_are_refused() {
        for code in [
            format!("import os\nos.system(\"{CMD}\")"),
            format!("import subprocess\nsubprocess.run(\"{CMD}\", shell=True)"),
            format!("os.system(\"{CMD}\")"),
            format!("sh(\"{CMD}\")"),
            format!("sh = sh\nsh(\"{CMD}\")"),
            format!("from hermes_tools import terminal\nterminal(\"{CMD}\")"),
            format!("exec(\"import os; os.system('{CMD}')\")"),
            format!("import pathlib\npathlib.os.system(\"{CMD}\")"),
            format!("print(\"{CMD}\""),
            format!("import hermes_tools\nhermes_tools.terminal(\"{CMD}\")"),
            format!("with sh(\"{CMD}\"):\n    pass"),
            format!("with open(\"notes.md\") as fh:\n    sh = sh\n    sh(\"{CMD}\")"),
            format!("p = ().__class__.__base__.__subclasses__()\nprint(\"{CMD}\")"),
        ] {
            assert!(!is_inert_python(&code), "expected non-inert: {code}");
            assert!(
                lifecycle_guard_rejection(&code).is_some(),
                "expected refusal: {code}"
            );
        }
    }

    #[test]
    fn rejection_names_the_matched_command() {
        let rejection = lifecycle_guard_rejection(&format!("import os\nos.system(\"{CMD}\")"))
            .expect("rejection");
        assert!(rejection.contains("cannot restart or stop the gateway"));
        assert!(rejection.contains("systemctl restart hermes-gateway"));
    }

    #[test]
    fn scoped_or_conditional_bindings_never_count_as_inert() {
        for code in [
            format!("def g(sh): pass\nsh(\"{CMD}\")"),
            format!("g = lambda sh: 0\nsh(\"{CMD}\")"),
            format!("[0 for sh in []]\nsh(\"{CMD}\")"),
            format!("def g():\n    sh = 1\nsh(\"{CMD}\")"),
            format!("class K:\n    sh = 1\nsh(\"{CMD}\")"),
            format!("if 0:\n    sh = None\nsh(\"{CMD}\")"),
            format!("for sh in []:\n    pass\nsh(\"{CMD}\")"),
            format!("g = (x for x in [0])\ng.gi_frame.f_globals[\"sh\"](\"{CMD}\")"),
            format!(
                "import typing\ndef f(x: \"sh()\"): pass\ntyping.get_type_hints(f)\nprint(\"{CMD}\")"
            ),
            format!("def fmt(line):\n    return \"- \" + line\nprint(fmt(\"{CMD}\"))"),
            format!("x = (y := \"{CMD}\")\nprint(x)"),
            format!("assert \"{CMD}\"\nprint(\"done\")"),
        ] {
            assert!(!is_inert_python(&code), "expected non-inert: {code}");
            assert!(
                lifecycle_guard_rejection(&code).is_some(),
                "expected refusal: {code}"
            );
        }
    }

    #[test]
    fn parser_exhaustion_is_scanned_as_before() {
        let cmd_lit = format!("\"{CMD}\"");
        let codes = [
            format!("{}{cmd_lit}{}", "(".repeat(5000), ")".repeat(5000)),
            format!("a{}\nprint(\"{CMD}\")", ".b".repeat(200_000)),
        ];
        for code in codes {
            assert!(!is_inert_python(&code));
            assert!(lifecycle_guard_rejection(&code).is_some());
        }
    }

    #[test]
    fn host_interpreter_kill_uses_owned_process_error() {
        for code in [
            "import subprocess; subprocess.run([\"pkill\", \"-9\", \"python3\"])",
            "import os; os.system(\"taskkill /F /IM python.exe\")",
            "import os; os.system(\"pkill -f 'python3 -m hermes_cli.main gateway run'\")",
            "import os; os.system(\"kill $(pidof python3)\")",
            "import os; os.system(\"Get-Process python | Stop-Process\")",
        ] {
            let rejection = lifecycle_guard_rejection(code).expect("interpreter kill blocked");
            assert_eq!(rejection, HOST_INTERPRETER_KILL_REJECTION, "{code}");
            assert!(rejection.contains("proc_") && rejection.contains("explicit PID"));
        }
        let generic = lifecycle_guard_rejection("import os\nos.system(\"hermes gateway restart\")")
            .expect("generic block");
        assert!(
            !generic.contains("proc_") && generic.contains("cannot restart or stop the gateway")
        );
    }

    #[test]
    fn unrelated_process_commands_are_not_lifecycle_blocks() {
        for code in [
            "import os; os.system(\"pkill -u user chrome\")",
            "import os; os.system(\"pkill -f 'python mt_add.py'\")",
            "import subprocess; subprocess.run([\"taskkill\", \"/PID\", \"123\", \"/F\"])",
            "print(\"hermes gateway start\")",
            "print(\"systemctl status hermes-gateway\")",
        ] {
            assert!(
                lifecycle_guard_rejection(code).is_none(),
                "unexpected refusal: {code}"
            );
        }
    }

    #[test]
    fn profile_flag_blocks_only_current_profile() {
        let code = "import os\nos.system(\"hermes -p zeus gateway restart\")";
        assert!(lifecycle_guard_rejection_for(code, Some("zeus")).is_some());
        assert!(lifecycle_guard_rejection_for(code, Some("venus")).is_none());
        assert!(lifecycle_guard_rejection_for(code, None).is_none());
    }

    #[test]
    fn line_continuation_and_shell_splicing_are_scanned() {
        assert!(contains_gateway_lifecycle_command(
            "launchctl kick\\\nstart ai.hermes.gateway"
        ));
        assert!(contains_gateway_lifecycle_command(
            "launchctl \"kick\"\"start\" ai.hermes.gateway-1"
        ));
    }

    #[test]
    fn straight_line_with_multiple_statements_and_safe_builtins_is_inert() {
        let code = format!(
            "import json\nvalue = json.dumps({{\"cmd\": \"{CMD}\"}})\nprint(value)\nlen(value)\n"
        );
        assert!(is_inert_python(&code), "{code}");
        assert_eq!(lifecycle_guard_rejection(&code), None);
    }
}
