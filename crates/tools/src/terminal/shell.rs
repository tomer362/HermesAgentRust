//! Quote-aware shell lexing and command-position analysis for the approval detectors.
//!
//! A bounded port of upstream `approval/detection/{patterns,parser_budget,wrappers,env_split,
//! shell_tokens,quoted_newlines}.py`: the shared `_scan_shell` state machine, command-start and
//! command-word walks, exec-wrapper peeling, GNU `env -S` splitting, literal carrier payloads
//! (`sh -c`, `eval`, `su -c`) and the executable projections used by `approvals.deny`. The
//! `regex` crate has no lookaround, so position-sensitive behaviour lives in this walker instead
//! of regexes.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use super::allowlist::expand_ansi_c_quotes;

pub const MAX_EVAL_NESTING: usize = 8;
pub const PARSER_LIMIT_DESCRIPTION: &str = "command parser limit exceeded";
pub const MALFORMED_EXEC_DESCRIPTION: &str = "command parser limit or malformed executable payload";
pub const SCAN_INCOMPLETE_DESCRIPTION: &str =
    "command too complex to scan fully; review before running";

const MAX_DETECTION_COMMAND_CHARS: usize = 128_000;
const MAX_SEPARATOR_FREE_COMMAND_CHARS: usize = 4_096;
const MAX_DETECTION_SEGMENTS: usize = 25_000;
const MAX_SUBSTITUTION_DEPTH: usize = 32;

// ---- lexical scanner ----

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StepKind {
    Char,
    Esc,
    Quote,
    Subst,
    Comment,
}

#[derive(Clone, Copy, Debug)]
pub struct Step {
    pub kind: StepKind,
    pub i: usize,
    pub j: usize,
    pub quote: Option<char>,
    pub unterminated: bool,
}

#[derive(Clone, Copy, Default)]
struct Subst {
    unquoted: bool,
    double_quote: bool,
}

#[derive(Default)]
struct ScanCtx {
    dollar_memo: HashMap<usize, Option<usize>>,
    backtick_memo: HashMap<usize, Option<usize>>,
    budget: Option<i64>,
    exceeded: bool,
}

impl ScanCtx {
    fn with_budget(limit: i64) -> Self {
        Self {
            budget: Some(limit),
            ..Self::default()
        }
    }

    fn charge(&mut self, units: i64) -> bool {
        if self.exceeded {
            return false;
        }
        if let Some(remaining) = self.budget.as_mut() {
            *remaining -= units;
            if *remaining < 0 {
                self.exceeded = true;
                return false;
            }
        }
        true
    }
}

fn slice(chars: &[char], start: usize, end: usize) -> String {
    let start = start.min(chars.len());
    let end = end.min(chars.len()).max(start);
    chars[start..end].iter().collect()
}

fn starts_with(chars: &[char], index: usize, pattern: &str) -> bool {
    pattern
        .chars()
        .enumerate()
        .all(|(offset, ch)| chars.get(index + offset) == Some(&ch))
}

fn find_char(chars: &[char], start: usize, end: usize, wanted: char) -> Option<usize> {
    (start..end.min(chars.len())).find(|index| chars[*index] == wanted)
}

fn byte_offsets(chars: &[char]) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(chars.len() + 1);
    let mut offset = 0usize;
    for ch in chars {
        offsets.push(offset);
        offset += ch.len_utf8();
    }
    offsets.push(offset);
    offsets
}

/// Upstream `_is_shell_comment_start`.
pub fn is_comment_start(chars: &[char], index: usize) -> bool {
    if chars.get(index) != Some(&'#') {
        return false;
    }
    if index == 0 {
        return true;
    }
    let previous = chars[index - 1];
    if !(previous.is_whitespace() || ";&|()<>".contains(previous)) {
        return false;
    }
    let mut back = index - 1;
    let mut slashes = 0usize;
    while back > 0 && chars[back - 1] == '\\' {
        slashes += 1;
        back -= 1;
    }
    slashes.is_multiple_of(2)
}

fn scan_dollar_paren_end(chars: &[char], start: usize, ctx: &mut ScanCtx) -> Option<usize> {
    if let Some(cached) = ctx.dollar_memo.get(&start) {
        return *cached;
    }
    let result = dollar_paren_end(chars, start, ctx);
    ctx.dollar_memo.insert(start, result);
    result
}

fn dollar_paren_end(chars: &[char], start: usize, ctx: &mut ScanCtx) -> Option<usize> {
    let mut depth = 1i32;
    let mut quote: Option<char> = None;
    let mut index = start + 2;
    while index < chars.len() {
        if !ctx.charge(1) {
            return None;
        }
        let ch = chars[index];
        if quote != Some('\'') && ch == '\\' && index + 1 < chars.len() {
            index += 2;
            continue;
        }
        if quote == Some(ch) || (quote.is_none() && (ch == '\'' || ch == '"')) {
            quote = if quote.is_some() { None } else { Some(ch) };
            index += 1;
            continue;
        }
        if quote.is_none() {
            if starts_with(chars, index, "$(") {
                depth += 1;
            } else if ch == ')' {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
        }
        index += 1;
    }
    None
}

fn scan_backtick_end(chars: &[char], start: usize, ctx: &mut ScanCtx) -> Option<usize> {
    if let Some(cached) = ctx.backtick_memo.get(&start) {
        return *cached;
    }
    let mut index = start + 1;
    let mut result = None;
    while index < chars.len() {
        if !ctx.charge(1) {
            break;
        }
        if chars[index] == '\\' && index + 1 < chars.len() {
            index += 2;
            continue;
        }
        if chars[index] == '`' {
            result = Some(index + 1);
            break;
        }
        index += 1;
    }
    ctx.backtick_memo.insert(start, result);
    result
}

#[allow(clippy::too_many_arguments)]
fn scan_shell(
    chars: &[char],
    start: usize,
    end: usize,
    subst: Subst,
    brace: bool,
    stop_unterminated: bool,
    naive_backtick: bool,
    comments: bool,
    ctx: &mut ScanCtx,
) -> Vec<Step> {
    let n = end.min(chars.len());
    let mut quote: Option<char> = None;
    let mut steps = Vec::new();
    let mut index = start;
    while index < n && !ctx.exceeded {
        let ch = chars[index];
        let mut kind = StepKind::Char;
        let mut j = index + 1;
        if comments && quote.is_none() && is_comment_start(chars, index) {
            kind = StepKind::Comment;
            j = find_char(chars, index, n, '\n').unwrap_or(n);
        } else if quote != Some('\'') && ch == '\\' && index + 1 < n {
            kind = StepKind::Esc;
            j = index + 2;
        } else if quote == Some(ch) || (quote.is_none() && (ch == '\'' || ch == '"')) {
            kind = StepKind::Quote;
        } else if quote != Some('\'')
            && (if quote.is_some() {
                subst.double_quote
            } else {
                subst.unquoted
            })
            && (ch == '`'
                || starts_with(chars, index, "$(")
                || (brace && quote.is_none() && starts_with(chars, index, "${")))
        {
            let close = if ch == '`' {
                if naive_backtick {
                    find_char(chars, index + 1, n, '`').map(|found| found + 1)
                } else {
                    scan_backtick_end(chars, index, ctx)
                }
            } else if starts_with(chars, index, "$(") {
                scan_dollar_paren_end(chars, index, ctx)
            } else {
                find_char(chars, index + 2, n, '}').map(|found| found + 1)
            };
            if let Some(close) = close {
                kind = StepKind::Subst;
                j = close;
            } else if stop_unterminated {
                steps.push(Step {
                    kind: StepKind::Subst,
                    i: index,
                    j: index,
                    quote,
                    unterminated: true,
                });
                return steps;
            }
        }
        steps.push(Step {
            kind,
            i: index,
            j,
            quote,
            unterminated: false,
        });
        if kind == StepKind::Quote {
            quote = if quote.is_some() { None } else { Some(ch) };
        }
        if !ctx.charge(1) {
            break;
        }
        index = j;
    }
    steps
}

/// Upstream `_mask_quoted_newlines`: raw newlines inside quotes become spaces, while
/// substitutions nested in double quotes are rescanned as executable code.
pub fn mask_quoted_newlines(command: &str) -> String {
    if !command.contains('\n') && !command.contains('\r') {
        return command.to_owned();
    }
    let chars: Vec<char> = command.chars().collect();
    let mut ctx = ScanCtx::default();
    mask_quoted_newlines_span(&chars, 0, chars.len(), &mut ctx)
}

fn mask_quoted_newlines_span(
    chars: &[char],
    start: usize,
    end: usize,
    ctx: &mut ScanCtx,
) -> String {
    let mut out = String::new();
    let subst = Subst {
        unquoted: false,
        double_quote: true,
    };
    for step in scan_shell(chars, start, end, subst, false, false, false, true, ctx) {
        if step.kind == StepKind::Subst && !step.unterminated {
            let body_start = step.i
                + if starts_with(chars, step.i, "$(") {
                    2
                } else {
                    1
                };
            let body_end = step.j.saturating_sub(1);
            out.push_str(&slice(chars, step.i, body_start));
            out.push_str(&mask_quoted_newlines_span(chars, body_start, body_end, ctx));
            out.push_str(&slice(chars, body_end, step.j));
        } else if step.quote.is_some()
            && step.kind == StepKind::Char
            && matches!(chars.get(step.i), Some('\r' | '\n'))
        {
            out.push(' ');
        } else {
            out.push_str(&slice(chars, step.i, step.j));
        }
    }
    out
}

// ---- normalization ----

static LINE_CONTINUATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)\\\r?\n").expect("line continuation"));
static ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\([^\n])").expect("escape strip"));
static EMPTY_QUOTES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"''|"""#).expect("empty quote strip"));
static IFS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{IFS\b[^}]*\}|\$IFS\b").expect("IFS pattern"));

/// Upstream `_normalize_command_for_detection`: ANSI-C expansion, ANSI stripping, NFKC, line
/// continuation collapse, resolved-home folding, shell escape/empty-quote stripping and IFS
/// collapsing to one space.
pub fn normalize_command_for_detection(command: &str) -> String {
    static HOME_HERMES: LazyLock<Option<String>> = LazyLock::new(|| {
        std::env::var("HERMES_HOME")
            .ok()
            .filter(|home| !home.is_empty())
    });
    let expanded = expand_ansi_c_quotes(command);
    let stripped = hermes_exec::strip_ansi(&expanded.replace('\0', ""));
    let mut text: String = stripped.nfkc().collect();
    text = LINE_CONTINUATION.replace_all(&text, "").into_owned();
    if let Some(hermes) = HOME_HERMES.as_deref()
        && hermes.len() > 1
    {
        let trimmed = hermes.trim_end_matches('/');
        if !trimmed.is_empty() && trimmed != "/" {
            text = text.replace(&format!("{trimmed}/"), "~/.hermes/");
            let backslash = format!("{trimmed}\\");
            if backslash.len() > 2 {
                text = text.replace(&backslash, "~/.hermes/");
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME").and_then(|home| home.into_string().ok())
        && home.len() > 1
        && home != "/"
    {
        let trimmed = home.trim_end_matches('/');
        if !trimmed.is_empty() && trimmed != "/" {
            text = text.replace(&format!("{trimmed}/"), "~/");
            text = text.replace(&format!("{trimmed}\\"), "~/");
        }
    }
    text = ESCAPE.replace_all(&text, "$1").into_owned();
    text = EMPTY_QUOTES.replace_all(&text, "").into_owned();
    IFS.replace_all(&text, " ").into_owned()
}

// ---- shell word lexing ----

fn skip_whitespace(chars: &[char], mut pos: usize) -> usize {
    while chars.get(pos).is_some_and(|ch| ch.is_whitespace()) {
        pos += 1;
    }
    pos
}

fn read_shell_word(chars: &[char], pos: usize, ctx: &mut ScanCtx) -> (usize, usize, String) {
    let start = skip_whitespace(chars, pos);
    let mut end = start;
    let mut index = start;
    let n = chars.len();
    let mut quote: Option<char> = None;
    while index < n {
        let ch = chars[index];
        if quote != Some('\'') && ch == '\\' && index + 1 < n {
            index += 2;
            end = index;
            continue;
        }
        if quote == Some(ch) || (quote.is_none() && (ch == '\'' || ch == '"')) {
            quote = if quote.is_some() { None } else { Some(ch) };
            index += 1;
            end = index;
            continue;
        }
        if quote != Some('\'') {
            if ch == '`' {
                if let Some(close) = scan_backtick_end(chars, index, ctx) {
                    index = close;
                    end = index;
                    continue;
                }
            } else if starts_with(chars, index, "$(") {
                if let Some(close) = scan_dollar_paren_end(chars, index, ctx) {
                    index = close;
                    end = index;
                    continue;
                }
            } else if quote.is_none()
                && starts_with(chars, index, "${")
                && let Some(found) = find_char(chars, index + 2, n, '}')
            {
                index = found + 1;
                end = index;
                continue;
            }
        }
        if quote.is_none() && (ch.is_whitespace() || ";&|<>()".contains(ch)) {
            break;
        }
        index += 1;
        end = index;
    }
    (start, end, slice(chars, start, end))
}

fn shell_segment_tokens(chars: &[char], start: usize) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut index = start;
    while index < chars.len() {
        let ch = chars[index];
        if let Some(open) = quote {
            if ch == open {
                quote = None;
            } else if open == '"' && ch == '\\' {
                index += 1;
                let next = chars.get(index)?;
                if *next != '"' && *next != '\\' {
                    current.push('\\');
                }
                current.push(*next);
                started = true;
                index += 1;
                continue;
            } else {
                current.push(ch);
                started = true;
            }
            index += 1;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            started = true;
            index += 1;
            continue;
        }
        if ch == '\\' {
            let next = chars.get(index + 1)?;
            current.push(*next);
            started = true;
            index += 2;
            continue;
        }
        if ch.is_whitespace() {
            if started {
                tokens.push(std::mem::take(&mut current));
                started = false;
            }
            index += 1;
            continue;
        }
        if ch == '<' || ch == '>' {
            if started {
                tokens.push(std::mem::take(&mut current));
                started = false;
            }
            tokens.push(ch.to_string());
            index += 1;
            continue;
        }
        current.push(ch);
        started = true;
        index += 1;
    }
    if quote.is_some() {
        return None;
    }
    if started {
        tokens.push(current);
    }
    Some(tokens)
}

// ---- deobfuscation ----

static BRACE_ALTERNATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\{([A-Za-z0-9_./:%@+=^-]+(?:,[A-Za-z0-9_./:%@+=^-]+)+)\}$")
        .expect("brace alternation")
});
static PARAM_REPLACEMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\{[^}/\s]+/[^}/]*/(?P<replacement>[^}]*)\}").expect("param replacement")
});
static PARAM_DEFAULT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{[^}:}\s]+:-(?P<default>[^}]*)\}").expect("param default"));
static SIMPLE_LITERAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_./:@%+=,-]+$").expect("simple literal"));
static PARAM_FLAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-[nEe]+$").expect("echo flag"));

fn strip_shell_word_syntax(word: &str) -> String {
    let chars: Vec<char> = word.chars().collect();
    let mut ctx = ScanCtx::default();
    let mut out = String::new();
    for step in scan_shell(
        &chars,
        0,
        chars.len(),
        Subst::default(),
        false,
        false,
        false,
        false,
        &mut ctx,
    ) {
        match step.kind {
            StepKind::Esc => {
                if let Some(ch) = chars.get(step.i + 1) {
                    out.push(*ch);
                }
            }
            StepKind::Quote => {}
            _ => out.push_str(&slice(&chars, step.i, step.j)),
        }
    }
    out
}

fn literal_command_substitution_output(script: &str) -> Option<String> {
    let tokens = super::allowlist::shlex_split(script)?;
    let first = tokens.first()?;
    let command = first.to_lowercase();
    let mut args: Vec<String> = tokens[1..].to_vec();
    if command == "echo" {
        while args
            .first()
            .is_some_and(|arg| PARAM_FLAG.is_match(arg.as_str()))
        {
            args.remove(0);
        }
    } else if command != "printf" {
        return None;
    }
    if args.len() == 1 && SIMPLE_LITERAL.is_match(&args[0]) {
        return Some(args[0].clone());
    }
    if command == "printf"
        && args.len() == 2
        && args[0] == "%s"
        && SIMPLE_LITERAL.is_match(&args[1])
    {
        return Some(args[1].clone());
    }
    None
}

fn replace_simple_command_substitutions(word: &str) -> String {
    let chars: Vec<char> = word.chars().collect();
    let mut ctx = ScanCtx::default();
    let mut out = String::new();
    let mut index = 0usize;
    while index < chars.len() {
        let (opener, end) = if starts_with(&chars, index, "$(") {
            (2usize, scan_dollar_paren_end(&chars, index, &mut ctx))
        } else if chars[index] == '`' {
            (1usize, scan_backtick_end(&chars, index, &mut ctx))
        } else {
            (0usize, None)
        };
        if opener > 0
            && let Some(end) = end
            && end > index + opener
        {
            let script = slice(&chars, index + opener, end - 1);
            if let Some(replacement) = literal_command_substitution_output(&script) {
                out.push_str(&replacement);
                index = end;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn replace_simple_shell_expansions(word: &str) -> String {
    let mut text = replace_simple_command_substitutions(word);
    text = PARAM_REPLACEMENT
        .replace_all(&text, |c: &regex::Captures<'_>| c["replacement"].to_owned())
        .into_owned();
    PARAM_DEFAULT
        .replace_all(&text, |c: &regex::Captures<'_>| c["default"].to_owned())
        .into_owned()
}

/// Upstream `_deobfuscate_shell_word_for_detection`: approximates how shell quoting/escaping can
/// spell a command word. Non-executing and scoped to command-position words by callers.
pub fn deobfuscate_word(word: &str) -> String {
    if let Some(captures) = BRACE_ALTERNATION.captures(word) {
        return captures[1].replace(',', " ");
    }
    let mut current = word.to_owned();
    for _ in 0..2 {
        let previous = current.clone();
        current = strip_shell_word_syntax(&replace_simple_shell_expansions(&current));
        if current == previous {
            break;
        }
    }
    current
}

fn base_name(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

// ---- wrapper tables (approval/detection/wrappers.py) ----

const WRAPPER_WORDS: &[&str] = &[
    "sudo", "doas", "env", "exec", "nohup", "setsid", "time", "command", "builtin", "nice",
    "ionice", "stdbuf", "timeout", "xargs", "prlimit", "flock", "unbuffer", "screen",
];
const MULTI_CALL_WORDS: &[&str] = &["busybox", "toybox"];

fn wrapper_str_operands(base: &str) -> &'static [&'static str] {
    match base {
        "sudo" => &[
            "-u",
            "-g",
            "-h",
            "-p",
            "-U",
            "-D",
            "-R",
            "-T",
            "-a",
            "-c",
            "-r",
            "-t",
            "--user",
            "--group",
            "--host",
            "--prompt",
            "--chdir",
            "--auth-type",
            "--login-class",
            "--role",
            "--type",
            "--chroot",
            "--command-timeout",
            "--other-user",
        ],
        "doas" => &["-u", "-C"],
        "env" => &[
            "-u",
            "-C",
            "-a",
            "-S",
            "--unset",
            "--chdir",
            "--argv0",
            "--split-string",
        ],
        "exec" => &["-a"],
        "flock" => &["-w", "-E", "--wait", "--timeout", "--conflict-exit-code"],
        "prlimit" => &["-p", "--pid", "-o", "--output"],
        "screen" => &["-S", "-c", "-e", "-h", "-p", "-s", "-t", "-T"],
        "ionice" => &["-c", "-p", "--class", "--pid"],
        "stdbuf" => &["-i", "-o", "-e", "--input", "--output", "--error"],
        "time" => &["-f", "-o", "--format", "--output"],
        "timeout" => &["-s", "-k", "--signal", "--kill-after"],
        "xargs" => &[
            "-a",
            "-d",
            "-E",
            "-I",
            "-L",
            "-n",
            "-P",
            "-s",
            "--arg-file",
            "--delimiter",
            "--max-args",
            "--max-procs",
            "--max-chars",
            "--process-slot-var",
        ],
        _ => &[],
    }
}

fn wrapper_num_operands(base: &str) -> &'static [&'static str] {
    match base {
        "sudo" => &["-C", "--close-from"],
        "nice" => &["-n", "--adjustment"],
        "ionice" => &["-n", "--classdata"],
        _ => &[],
    }
}

fn wrapper_query_options(base: &str) -> &'static [&'static str] {
    match base {
        "command" => &["-v", "-V"],
        "ionice" => &["-p", "--pid", "--pgid", "--uid"],
        "screen" => &["-r", "-x"],
        "sudo" => &[
            "-l",
            "--list",
            "-v",
            "--validate",
            "-K",
            "--remove-timestamp",
        ],
        _ => &[],
    }
}

const SUDO_LONG_FLAGS: &[&str] = &[
    "--askpass",
    "--background",
    "--bell",
    "--preserve-env",
    "--edit",
    "--set-home",
    "--help",
    "--login",
    "--reset-timestamp",
    "--non-interactive",
    "--preserve-groups",
    "--stdin",
    "--shell",
    "--version",
];

static WRAPPER_DURATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\+?(?:(?i:inf(?:inity)?)|0[xX][0-9a-fA-F]+|(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?)[smhd]?$")
        .expect("duration")
});
static WRAPPER_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[+-]?\d+$").expect("number"));
static ENV_ASSIGNMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").expect("assignment"));

/// Upstream `_short_bundle`: leading flags, first valued option, and the rest of the word.
pub fn short_bundle(base: &str, word: &str) -> (String, Option<String>, String) {
    let mut valued: Vec<String> = wrapper_str_operands(base)
        .iter()
        .chain(wrapper_num_operands(base).iter())
        .map(|option| (*option).to_owned())
        .collect();
    // patterns.py's command wrapper table spells env's split-string as --split-string/-S too.
    if base == "env" && !valued.iter().any(|o| o == "-S") {
        valued.push("-S".to_owned());
    }
    let chars: Vec<char> = word.chars().collect();
    for (index, ch) in chars.iter().enumerate().skip(1) {
        let option = format!("-{ch}");
        if valued.contains(&option) {
            let flags: String = chars[1..index].iter().collect();
            let rest: String = chars[index + 1..].iter().collect();
            return (flags, Some(option), rest);
        }
    }
    (chars[1..].iter().collect(), None, String::new())
}

/// Upstream `_long_option`: expand an unambiguous sudo long-option prefix.
fn long_option(base: &str, word: &str) -> String {
    if base != "sudo" || !word.starts_with("--") {
        return word.to_owned();
    }
    let (name, rest) = match word.split_once('=') {
        Some((name, value)) => (name, format!("={value}")),
        None => (word, String::new()),
    };
    let mut known: Vec<&str> = Vec::new();
    for source in [
        wrapper_str_operands("sudo"),
        wrapper_num_operands("sudo"),
        wrapper_query_options("sudo"),
        SUDO_LONG_FLAGS,
    ] {
        known.extend(
            source
                .iter()
                .copied()
                .filter(|option| option.starts_with("--")),
        );
    }
    let hits: Vec<&str> = known
        .iter()
        .copied()
        .filter(|option| option.starts_with(name))
        .collect();
    if !known.contains(&name) && hits.len() == 1 {
        format!("{}{rest}", hits[0])
    } else {
        word.to_owned()
    }
}

fn option_kind(base: &str, word: &str) -> Option<&'static str> {
    let option: String = if !word.starts_with("--") {
        let (_, found, attached) = short_bundle(base, word);
        let found = found?;
        if !attached.is_empty() {
            return None;
        }
        found
    } else {
        word.to_owned()
    };
    if wrapper_str_operands(base).contains(&option.as_str()) {
        return Some("str");
    }
    if wrapper_num_operands(base).contains(&option.as_str()) {
        return Some("num");
    }
    None
}

fn is_screen_list(word: &str) -> bool {
    if word == "-wipe" {
        return true;
    }
    let Some(rest) = word.strip_prefix('-') else {
        return false;
    };
    let mut seen_list = false;
    for ch in rest.chars() {
        if matches!(ch, 'l' | 'L') {
            seen_list = true;
        } else if matches!(ch, 's' | 'i') && seen_list {
            return true;
        } else if matches!(ch, 'S' | 'c' | 'e' | 'h' | 'p' | 's' | 't' | 'T') {
            return false;
        }
    }
    false
}

fn is_query_option(base: &str, word: &str) -> bool {
    if base == "screen" && is_screen_list(word) {
        return true;
    }
    let queries = wrapper_query_options(base);
    if word.starts_with("--") {
        return queries.contains(&word.split('=').next().unwrap_or(word));
    }
    let (flags, option, _) = short_bundle(base, word);
    option.is_some_and(|option| queries.contains(&option.as_str()))
        || flags
            .chars()
            .any(|ch| queries.contains(&format!("-{ch}").as_str()))
}

fn is_env_split_option(base: &str, word: &str) -> bool {
    if base != "env" {
        return false;
    }
    if word.starts_with("--") {
        return word.split('=').next() == Some("--split-string");
    }
    short_bundle(base, word).1.as_deref() == Some("-S")
}

fn skip_redirects(chars: &[char], pos: usize, ctx: &mut ScanCtx) -> usize {
    let mut pos = pos;
    loop {
        let mut index = skip_whitespace(chars, pos);
        if matches!(chars.get(index), Some('&')) {
            index += 1;
        } else {
            while chars.get(index).is_some_and(|ch| ch.is_ascii_digit()) {
                index += 1;
            }
        }
        let operator_len = if starts_with(chars, index, "<<<") {
            3
        } else if starts_with(chars, index, ">>")
            || starts_with(chars, index, ">&")
            || starts_with(chars, index, ">|")
            || starts_with(chars, index, "<>")
            || starts_with(chars, index, "<&")
        {
            2
        } else if matches!(chars.get(index), Some('>' | '<')) {
            1
        } else {
            return pos;
        };
        let next = chars.get(index + operator_len).copied();
        if operator_len < 3 && matches!(next, Some('<' | '(')) {
            return pos;
        }
        let (ws, we, _) = read_shell_word(chars, index + operator_len, ctx);
        if ws == we {
            return pos;
        }
        pos = we;
    }
}

fn wrapper_prefix_end(
    chars: &[char],
    start: usize,
    ctx: &mut ScanCtx,
    mut wrappers: Option<&mut Vec<usize>>,
) -> usize {
    let mut pos = start;
    let mut seen_prefix = false;
    loop {
        let after = skip_redirects(chars, pos, ctx);
        if after != pos {
            pos = after;
            seen_prefix = true;
        }
        let (ws, we, word) = read_shell_word(chars, pos, ctx);
        if ws == we {
            return start;
        }
        if ENV_ASSIGNMENT.is_match(&word) {
            pos = we;
            seen_prefix = true;
            continue;
        }
        let base = base_name(&deobfuscate_word(&word)).to_lowercase();
        if MULTI_CALL_WORDS.contains(&base.as_str()) {
            let (nws, nwe, nword) = read_shell_word(chars, we, ctx);
            if nws == nwe || nword.starts_with('-') {
                return if seen_prefix { ws } else { start };
            }
            seen_prefix = true;
            pos = we;
            continue;
        }
        if !WRAPPER_WORDS.contains(&base.as_str()) {
            return if seen_prefix { ws } else { start };
        }
        let wrapper_start = if seen_prefix { ws } else { start };
        seen_prefix = true;
        pos = we;
        if let Some(list) = wrappers.as_deref_mut() {
            list.push(ws);
        }
        let mut positionals: usize = if base == "flock" { 1 } else { 0 };
        loop {
            pos = skip_redirects(chars, pos, ctx);
            let (ows, owe, mut oword) = read_shell_word(chars, pos, ctx);
            oword = long_option(&base, &oword);
            if ows == owe || oword == "--" {
                if ows != owe && base == "timeout" {
                    let (_, end, duration) = read_shell_word(chars, owe, ctx);
                    pos = if WRAPPER_DURATION.is_match(&duration) {
                        end
                    } else {
                        owe
                    };
                } else if ows != owe {
                    pos = owe;
                    for _ in 0..positionals {
                        pos = skip_redirects(chars, pos, ctx);
                        pos = read_shell_word(chars, pos, ctx).1;
                    }
                } else {
                    pos = owe;
                }
                break;
            }
            if oword.starts_with('-') && oword != "-" {
                if is_query_option(&base, &oword) {
                    return start;
                }
                if is_env_split_option(&base, &oword) {
                    return wrapper_start;
                }
                if oword.contains('=') {
                    pos = owe;
                    continue;
                }
                let kind = option_kind(&base, &oword);
                let Some(kind) = kind else {
                    pos = owe;
                    continue;
                };
                let (vws, vwe, value) = read_shell_word(chars, owe, ctx);
                if vws == vwe {
                    pos = owe;
                    continue;
                }
                if kind == "num" && !WRAPPER_NUMBER.is_match(&value) {
                    return start;
                }
                pos = vwe;
                continue;
            }
            if base == "env" && ENV_ASSIGNMENT.is_match(&oword) {
                pos = owe;
                continue;
            }
            let is_positional =
                positionals > 0 || (base == "timeout" && WRAPPER_DURATION.is_match(&oword));
            if is_positional {
                positionals = positionals.saturating_sub(1);
                pos = owe;
                continue;
            }
            break;
        }
    }
}

/// Upstream `strip_wrapper_prefixes`: blank every leading wrapper chain.
pub fn strip_wrapper_prefixes(command: &str) -> String {
    let chars: Vec<char> = command.chars().collect();
    let offsets = byte_offsets(&chars);
    let mut ctx = ScanCtx::default();
    let starts = command_starts_chars(&chars, &mut ctx);
    let mut cuts: Vec<(usize, usize)> = starts
        .into_iter()
        .filter_map(|start| {
            let end = wrapper_prefix_end(&chars, start, &mut ctx, None);
            (end > start).then_some((start, end))
        })
        .collect();
    cuts.sort();
    let mut pieces = String::new();
    let mut previous = 0usize;
    let mut last_end = 0usize;
    let mut any = false;
    for (start, end) in cuts {
        if start < last_end {
            continue;
        }
        let range_start = offsets[start];
        let range_end = offsets[end];
        if range_start < previous {
            continue;
        }
        pieces.push_str(&command[previous..range_start]);
        pieces.push(' ');
        previous = range_end;
        last_end = end;
        any = true;
    }
    if !any {
        return command.to_owned();
    }
    pieces.push_str(&command[previous..]);
    pieces
}

// ---- command starts and command words ----

fn shell_transitions(word: &str) -> bool {
    matches!(
        word,
        "if" | "then" | "else" | "elif" | "do" | "while" | "until" | "!" | "coproc"
    )
}

fn scan_starts(
    chars: &[char],
    ctx: &mut ScanCtx,
    start: usize,
    end: usize,
    starts: &mut Vec<usize>,
) {
    let subst = Subst {
        unquoted: true,
        double_quote: true,
    };
    let mut skip: Option<usize> = None;
    for step in scan_shell(chars, start, end, subst, false, true, false, true, ctx) {
        if ctx.exceeded {
            break;
        }
        match step.kind {
            StepKind::Subst => {
                let inner = step.i
                    + if chars.get(step.i) == Some(&'`') {
                        1
                    } else {
                        2
                    };
                starts.push(inner);
                let inner_end = if step.unterminated {
                    end
                } else {
                    step.j.saturating_sub(1)
                };
                scan_starts(chars, ctx, inner, inner_end, starts);
            }
            StepKind::Char if step.quote.is_none() && Some(step.i) != skip => {
                let ch = chars[step.i];
                if ch == '('
                    || ch == ';'
                    || ch == '\n'
                    || (ch == '{'
                        && (step.i == 0
                            || chars[step.i - 1].is_whitespace()
                            || "(;&|)".contains(chars[step.i - 1])))
                {
                    starts.push(step.i + 1);
                } else if ch == '&' || ch == '|' {
                    let repeated = step.j < end && chars.get(step.j) == Some(&ch);
                    if repeated {
                        skip = Some(step.i + 1);
                    }
                    starts.push(step.j + usize::from(repeated));
                }
            }
            _ => {}
        }
    }
}

fn command_starts_chars(chars: &[char], ctx: &mut ScanCtx) -> Vec<usize> {
    let mut starts = vec![0usize];
    scan_starts(chars, ctx, 0, chars.len(), &mut starts);
    let mut seen = HashSet::new();
    let mut output = Vec::new();
    let mut run_from: Option<usize> = None;
    let mut run_to = 0usize;
    let mut index = 0usize;
    while index < starts.len() && !ctx.exceeded {
        let mut start = starts[index];
        index += 1;
        if !run_from.is_some_and(|from| from <= start && start <= run_to) {
            run_from = Some(start);
            run_to = skip_whitespace(chars, start);
        }
        start = run_to;
        if start >= chars.len() || !seen.insert(start) {
            continue;
        }
        if is_comment_start(chars, start) {
            continue;
        }
        output.push(start);
        let (_, end, word) = read_shell_word(chars, start, ctx);
        if shell_transitions(&word) {
            starts.push(end);
        }
    }
    output
}

fn wrapper_query_break(wrapper: &str, option: &str, deobfuscated: &str) -> bool {
    let queries = match wrapper {
        "command" => &["-v", "-V"][..],
        "chrt" => &["-p", "--pid"],
        "ionice" => &["-p", "--pid", "--pgid", "--uid"],
        "taskset" => &["-p", "--pid"],
        "sudo" => &[
            "-l",
            "--list",
            "-v",
            "--validate",
            "-K",
            "--remove-timestamp",
        ],
        _ => &[],
    };
    if queries.contains(&option) {
        return true;
    }
    if wrapper == "command"
        && !option.starts_with("--")
        && option[1..].chars().any(|ch| ch == 'v' || ch == 'V')
    {
        return true;
    }
    wrapper == "sudo" && is_query_option("sudo", deobfuscated)
}

fn wrapper_options_with_arg(wrapper: &str) -> &'static [&'static str] {
    match wrapper {
        "chroot" => &["--groups", "--userspec"],
        "sudo" => &[
            "-c",
            "--close-from",
            "-g",
            "--group",
            "-h",
            "--host",
            "-p",
            "--prompt",
            "-u",
            "--user",
        ],
        "env" => &[
            "-a",
            "--argv0",
            "-C",
            "--chdir",
            "-S",
            "--split-string",
            "-u",
            "--unset",
        ],
        "exec" => &["-a"],
        "nice" => &["-n", "--adjustment"],
        "time" => &["-f", "--format", "-o", "--output"],
        "timeout" => &["-k", "--kill-after", "-s", "--signal"],
        "stdbuf" => &["-e", "--error", "-i", "--input", "-o", "--output"],
        "ionice" => &["-c", "--class", "-n", "--classdata"],
        _ => &[],
    }
}

fn command_wrapper_word(name: &str) -> bool {
    matches!(
        name,
        "sudo"
            | "env"
            | "exec"
            | "nohup"
            | "setsid"
            | "time"
            | "command"
            | "builtin"
            | "nice"
            | "timeout"
            | "stdbuf"
            | "ionice"
            | "chrt"
            | "taskset"
            | "chroot"
    )
}

fn wrapper_positional_args(name: &str) -> usize {
    match name {
        "chroot" | "chrt" | "taskset" | "timeout" => 1,
        _ => 0,
    }
}

static SHELL_REDIRECTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:\d+)?(?:>>|<<|<>|>&|<&|>\||[<>])").expect("redirection"));

fn command_word_spans_chars(chars: &[char], ctx: &mut ScanCtx) -> Vec<(usize, usize, String)> {
    let mut output = Vec::new();
    for start in command_starts_chars(chars, ctx) {
        if ctx.exceeded {
            break;
        }
        let mut pos = start;
        let mut wrapper: Option<String> = None;
        let mut positionals = 0usize;
        let mut options = true;
        let mut skip_arg = false;
        while pos < chars.len() && !ctx.exceeded {
            let whitespace_end = skip_whitespace(chars, pos);
            let rest = slice(chars, whitespace_end, chars.len());
            if let Some(found) = SHELL_REDIRECTION.find(&rest) {
                let after_operator = whitespace_end + rest[..found.end()].chars().count();
                let (_, end, _) = read_shell_word(chars, after_operator, ctx);
                pos = end;
                continue;
            }
            let (word_start, word_end, word) = read_shell_word(chars, pos, ctx);
            if word_start == word_end {
                break;
            }
            pos = word_end;
            let deobfuscated = deobfuscate_word(&word);
            let name = base_name(&deobfuscated).to_lowercase();
            if skip_arg {
                skip_arg = false;
                continue;
            }
            if let Some(wrapper_name) = wrapper.as_deref() {
                if options && deobfuscated == "--" {
                    options = false;
                    continue;
                }
                if options && deobfuscated.starts_with('-') {
                    let option = deobfuscated.split('=').next().unwrap_or(&deobfuscated);
                    if wrapper_name == "env"
                        && (option == "--split-string" || deobfuscated.starts_with("-S"))
                    {
                        break;
                    }
                    if wrapper_query_break(wrapper_name, option, &deobfuscated) {
                        break;
                    }
                    skip_arg = !deobfuscated.contains('=')
                        && wrapper_options_with_arg(wrapper_name).contains(&option);
                    continue;
                }
            }
            if positionals > 0 {
                positionals -= 1;
                continue;
            }
            if ENV_ASSIGNMENT.is_match(&word) {
                continue;
            }
            output.push((word_start, word_end, word));
            if !command_wrapper_word(&name) {
                break;
            }
            wrapper = Some(name.clone());
            options = true;
            positionals = wrapper_positional_args(&name);
        }
    }
    output
}

/// Command-position words that may be executable names, as `(byte_start, byte_end, word)`.
pub fn command_word_spans(command: &str) -> Vec<(usize, usize, String)> {
    let chars: Vec<char> = command.chars().collect();
    let offsets = byte_offsets(&chars);
    let mut ctx = ScanCtx::default();
    command_word_spans_chars(&chars, &mut ctx)
        .into_iter()
        .map(|(start, end, word)| (offsets[start], offsets[end], word))
        .collect()
}

fn shell_command_segment_chars(chars: &[char], ctx: &mut ScanCtx, start: usize) -> String {
    let mut end = chars.len();
    let mut redirect_end: Option<usize> = None;
    let subst = Subst {
        unquoted: true,
        double_quote: true,
    };
    for step in scan_shell(
        chars,
        start,
        chars.len(),
        subst,
        true,
        false,
        false,
        true,
        ctx,
    ) {
        if step.kind == StepKind::Char && step.quote.is_none() {
            let ch = chars[step.i];
            if (ch == '&' && (redirect_end == Some(step.i) || chars.get(step.j) == Some(&'>')))
                || (ch == '|'
                    && redirect_end == Some(step.i)
                    && step.i > 0
                    && chars[step.i - 1] == '>')
            {
                continue;
            }
        }
        redirect_end = if step.kind == StepKind::Char
            && step.quote.is_none()
            && matches!(chars[step.i], '<' | '>')
        {
            Some(step.j)
        } else {
            None
        };
        if step.kind == StepKind::Comment
            || (step.kind == StepKind::Char
                && step.quote.is_none()
                && ";&|\n)`".contains(chars[step.i]))
        {
            end = step.i;
            break;
        }
    }
    slice(chars, start, end).trim().to_owned()
}

fn top_level_segments(command: &str) -> Vec<String> {
    let chars: Vec<char> = command.chars().collect();
    let mut ctx = ScanCtx::default();
    let mut out = Vec::new();
    let mut start = 0usize;
    for step in scan_shell(
        &chars,
        0,
        chars.len(),
        Subst::default(),
        false,
        false,
        false,
        true,
        &mut ctx,
    ) {
        if step.kind == StepKind::Comment
            || (step.kind == StepKind::Char
                && step.quote.is_none()
                && ";&|\n".contains(chars[step.i]))
        {
            if start < step.i {
                out.push(slice(&chars, start, step.i));
            }
            start = step.j;
        }
    }
    if start < chars.len() {
        out.push(slice(&chars, start, chars.len()));
    }
    out
}

// ---- env -S splitter ----

static ENV_SPLIT_ASSIGNMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").expect("assignment"));

fn split_env_string(payload: &str) -> Option<Vec<String>> {
    let escapes = |ch: char| match ch {
        'f' => Some('\u{c}'),
        'n' => Some('\n'),
        'r' => Some('\r'),
        't' => Some('\t'),
        'v' => Some('\u{b}'),
        '#' => Some('#'),
        '$' => Some('$'),
        '"' => Some('"'),
        '\'' => Some('\''),
        '\\' => Some('\\'),
        _ => None,
    };
    let chars: Vec<char> = payload.chars().collect();
    let mut args: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        index += 1;
        if ch == '\\' {
            if index >= chars.len() {
                return None;
            }
            let escaped = chars[index];
            if quote == Some('\'') && escaped != '\'' && escaped != '\\' {
                word.push('\\');
                started = true;
                continue;
            }
            index += 1;
            if escaped == 'c' {
                if quote.is_some() {
                    return None;
                }
                break;
            }
            if escaped == '_' && quote.is_none() {
                if started {
                    args.push(std::mem::take(&mut word));
                }
                started = false;
                continue;
            }
            if escaped == '_' {
                word.push(' ');
                started = true;
                continue;
            }
            let decoded = escapes(escaped)?;
            word.push(decoded);
            started = true;
            continue;
        }
        if (ch == '\'' || ch == '"') && (quote.is_none() || quote == Some(ch)) {
            quote = if quote.is_none() { Some(ch) } else { None };
            started = true;
            continue;
        }
        if quote.is_none() && matches!(ch, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}') {
            if started {
                args.push(std::mem::take(&mut word));
            }
            started = false;
            continue;
        }
        if quote.is_none() && ch == '#' && !started {
            break;
        }
        if ch == '$' && quote != Some('\'') {
            return None;
        }
        word.push(ch);
        started = true;
    }
    if quote.is_some() {
        return None;
    }
    if started {
        args.push(word);
    }
    Some(args)
}

static ENV_EXPANSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{[A-Za-z_][A-Za-z0-9_]*\}").expect("env expansion"));
static ENV_MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("\x00(\\d+|Q)\x00").expect("env marker"));

fn split_env_string_unresolved(payload: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = payload.chars().collect();
    let mut out = String::new();
    let mut names: Vec<String> = Vec::new();
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    let mut word_start = true;
    while index < chars.len() {
        let ch = chars[index];
        if quote.is_none()
            && ((ch == '#' && word_start) || (ch == '\\' && chars.get(index + 1) == Some(&'c')))
        {
            if ch == '\\' {
                out.push('\\');
                if let Some(next) = chars.get(index + 1) {
                    out.push(*next);
                }
            } else {
                out.push(ch);
            }
            break;
        }
        if ch == '\\' {
            out.push('\\');
            if let Some(next) = chars.get(index + 1) {
                out.push(*next);
                word_start = quote.is_none() && *next == '_';
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        word_start = quote.is_none() && matches!(ch, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}');
        if (ch == '\'' || ch == '"') && (quote.is_none() || quote == Some(ch)) {
            if quote.is_none() {
                out.push(ch);
                out.push_str("\0Q\0");
                quote = Some(ch);
                index += 1;
                continue;
            }
            quote = None;
        } else if ch == '$' && quote != Some('\'') {
            let rest = slice(&chars, index, chars.len());
            let found = ENV_EXPANSION.find(&rest)?;
            let matched = found.as_str().to_owned();
            out.push_str(&format!("\0{}\0", names.len()));
            names.push(matched);
            index += rest[..found.end()].chars().count();
            continue;
        }
        out.push(ch);
        index += 1;
    }
    let mut args = split_env_string(&out)?;
    // Drop the executable-field prefix (assignments and vanished expansion-only fields).
    let mut first = 0usize;
    while first < args.len() {
        if ENV_SPLIT_ASSIGNMENT.is_match(&args[first]) {
            first += 1;
            continue;
        }
        let matches: Vec<regex::Captures<'_>> = ENV_MARKER.captures_iter(&args[first]).collect();
        if matches.is_empty() {
            break;
        }
        let literal = ENV_MARKER.replace_all(&args[first], "").into_owned();
        if !literal.is_empty() {
            args[first] = literal;
            break;
        }
        if matches.iter().any(|capture| &capture[1] == "Q") {
            break;
        }
        first += 1;
    }
    let expand = |caps: &regex::Captures<'_>| -> String {
        if &caps[1] == "Q" {
            return String::new();
        }
        caps[1]
            .parse::<usize>()
            .ok()
            .and_then(|index| names.get(index).cloned())
            .unwrap_or_default()
    };
    Some(
        args[first..]
            .iter()
            .map(|arg| ENV_MARKER.replace_all(arg, expand).into_owned())
            .collect(),
    )
}

fn shlex_quote(arg: &str) -> String {
    static SAFE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_@%+=:,./-]+$").expect("shlex safe"));
    if arg.is_empty() {
        return "''".to_owned();
    }
    if SAFE.is_match(arg) {
        return arg.to_owned();
    }
    format!("'{}'", arg.replace('\'', "'\"'\"'"))
}

fn shlex_join(args: &[String]) -> String {
    args.iter()
        .map(|arg| shlex_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

const MAX_ENV_SPLIT_DEPTH: usize = 8;

fn env_split_payload(
    tokens: &[String],
    depth: usize,
    unresolved: bool,
    capped: &mut Vec<String>,
) -> Option<String> {
    let mut index = 1usize;
    while index < tokens.len() {
        let token = tokens[index].clone();
        if token == "--" || !token.starts_with('-') {
            return None;
        }
        let (option, equals, value) = match token.split_once('=') {
            Some((option, value)) => (option, true, value),
            None => (token.as_str(), false, ""),
        };
        let attached: Option<String> = if option == "--split-string" {
            equals.then(|| value.to_owned())
        } else if token.starts_with("--") {
            let takes_value = matches!(option, "--argv0" | "--chdir" | "--unset");
            index += if !equals && takes_value { 2 } else { 1 };
            continue;
        } else {
            let (_, owner, rest) = short_bundle("env", &token);
            if owner.as_deref() != Some("-S") {
                index += if owner.is_some() && rest.is_empty() {
                    2
                } else {
                    1
                };
                continue;
            }
            if rest.is_empty() { None } else { Some(rest) }
        };
        if attached.is_none() {
            index += 1;
        }
        let payload = attached.unwrap_or_else(|| tokens.get(index).cloned().unwrap_or_default());
        let mut args = split_env_string(&payload);
        if args.is_none() && unresolved {
            args = split_env_string_unresolved(&payload);
        }
        let args = args?;
        let mut rebuilt = args;
        rebuilt.extend_from_slice(&tokens[index + 1..]);
        if rebuilt.first().is_some_and(|first| first.starts_with('-')) {
            if depth < MAX_ENV_SPLIT_DEPTH {
                let mut nested = vec!["env".to_owned()];
                nested.extend(rebuilt.iter().cloned());
                if let Some(payload) = env_split_payload(&nested, depth + 1, unresolved, capped) {
                    return Some(payload);
                }
            } else {
                capped.push(shlex_join(&rebuilt));
                return None;
            }
        }
        return Some(shlex_join(&rebuilt));
    }
    None
}

/// Upstream `_env_split_payload` over a command segment's tokens.
pub fn env_split_payload_public(tokens: &[String], unresolved: bool) -> Option<String> {
    let mut capped = Vec::new();
    env_split_payload(tokens, 0, unresolved, &mut capped)
}

// ---- execution-flag payloads ----

static INTERPRETER_NAMES: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    vec![
        (
            "python",
            Regex::new(r"^(?:py(?:\.exe)?|python[23]?(?:\.\d+)*(?:\.exe)?)$").expect("python"),
        ),
        (
            "node",
            Regex::new(r"^node(?:js)?(?:\.exe)?$").expect("node"),
        ),
        (
            "perl",
            Regex::new(r"^perl[0-9]*(?:\.\d+)*(?:\.exe)?$").expect("perl"),
        ),
        (
            "ruby",
            Regex::new(r"^ruby[0-9.]*(?:\.exe)?$").expect("ruby"),
        ),
        ("php", Regex::new(r"^php(?:\.exe)?$").expect("php")),
        (
            "powershell",
            Regex::new(r"^(?:powershell|pwsh)(?:\.exe)?$").expect("powershell"),
        ),
        ("bun", Regex::new(r"^bun(?:\.exe)?$").expect("bun")),
        ("deno", Regex::new(r"^deno(?:\.exe)?$").expect("deno")),
    ]
});

fn interpreter_family(executable: &str) -> Option<&'static str> {
    let name = base_name(executable).to_lowercase();
    INTERPRETER_NAMES
        .iter()
        .find(|(_, pattern)| pattern.is_match(&name))
        .map(|(family, _)| *family)
}

fn interpreter_exec_flags(family: &str) -> &'static [&'static str] {
    match family {
        "python" => &["-c"],
        "node" => &["-e", "--eval", "-p", "--print"],
        "perl" => &["-e", "--eval"],
        "ruby" => &["-e"],
        "php" => &["-r"],
        "powershell" => &["-command", "-c", "-file", "-f"],
        "bun" => &["-e", "--eval"],
        "deno" => &["eval", "-e", "--eval"],
        _ => &[],
    }
}

fn interpreter_with_arg(family: &str) -> &'static [&'static str] {
    match family {
        "python" => &["-W", "-X", "--check-hash-based-pycs"],
        "node" => &[
            "-C",
            "--conditions",
            "--cpu-prof-dir",
            "--diagnostic-dir",
            "--icu-data-dir",
            "--import",
            "--loader",
            "--openssl-config",
            "--require",
            "--title",
        ],
        "perl" => &["-0", "-F", "-I", "-M", "-m", "-x"],
        "ruby" => &["-C", "-E", "-F", "-I", "-K", "-r"],
        "php" => &["-c", "-d", "-z"],
        "powershell" => &[
            "-configurationname",
            "-custompipename",
            "-executionpolicy",
            "-inputformat",
            "-outputformat",
            "-settingsfile",
            "-version",
            "-windowstyle",
            "-workingdirectory",
        ],
        "bun" => &["--config", "--cwd", "--env-file", "--preload", "--require"],
        "deno" => &["-L", "--log-level"],
        _ => &[],
    }
}

fn interpreter_exec_flag(family: &str, args: &[String]) -> Option<String> {
    let flags = interpreter_exec_flags(family);
    let with_arg = interpreter_with_arg(family);
    let powershell = family == "powershell";
    let mut skip_value = false;
    for token in args {
        if skip_value {
            skip_value = false;
            continue;
        }
        if token == "--" || (!powershell && !token.starts_with('-')) {
            if family == "deno" && token.eq_ignore_ascii_case("eval") {
                return Some("eval".to_owned());
            }
            break;
        }
        let option = token.split('=').next().unwrap_or(token);
        let comparable = if powershell {
            option.to_lowercase()
        } else {
            option.to_owned()
        };
        if flags.contains(&comparable.as_str()) {
            return Some(comparable);
        }
        let has_attached_option_value = with_arg.iter().any(|short| {
            short.starts_with('-')
                && !short.starts_with("--")
                && option.starts_with(short)
                && option.len() > short.len()
        });
        if !powershell
            && !option.starts_with("--")
            && option.chars().count() > 2
            && !has_attached_option_value
        {
            for ch in option.chars().skip(1) {
                let candidate = format!("-{ch}");
                if flags.contains(&candidate.as_str()) {
                    return Some(candidate);
                }
            }
        }
        skip_value = !token.contains('=') && with_arg.contains(&comparable.as_str());
    }
    None
}

const BASH_SHORT_OPTION_LETTERS: &str = "ilrsDcabefhkmnptuvxBCEHPTOo";

fn bash_exec_payload(args: &[String]) -> (bool, Option<String>) {
    let mut index = 0usize;
    let mut found_c = false;
    while index < args.len() {
        let token = &args[index];
        if token == "--" {
            index += 1;
            break;
        }
        if !token.starts_with(['-', '+']) {
            break;
        }
        if matches!(
            token.as_str(),
            "-O" | "+O" | "-o" | "+o" | "--init-file" | "--rcfile"
        ) {
            index += 2;
            continue;
        }
        if token.starts_with("--") {
            index += 1;
            continue;
        }
        let chars = &token[1..];
        if !chars
            .chars()
            .all(|ch| BASH_SHORT_OPTION_LETTERS.contains(ch))
        {
            index += 1;
            continue;
        }
        found_c |= chars.contains('c');
        let consumed_option_arg = chars.contains('O') || chars.contains('o');
        index += 1 + usize::from(consumed_option_arg);
    }
    let payload = if found_c {
        args.get(index).cloned()
    } else {
        None
    };
    (found_c, payload)
}

fn powershell_command_payload(args: &[String]) -> Option<String> {
    let mut skip_value = false;
    for (index, token) in args.iter().enumerate() {
        if skip_value {
            skip_value = false;
            continue;
        }
        let option = token.to_lowercase();
        if option == "-command" || option == "-c" {
            let rest = &args[index + 1..];
            return (!rest.is_empty()).then(|| rest.join(" "));
        }
        if option == "-file" || option == "-f" || !option.starts_with('-') {
            return None;
        }
        skip_value = interpreter_with_arg("powershell").contains(&option.as_str());
    }
    None
}

fn read_tool_exec_flag(tool: &str, args: &[String]) -> Option<(String, String)> {
    let flags: &[&str] = match tool {
        "sort" => &["--compress-program"],
        "rg" => &["--pre", "--hostname-bin"],
        "ag" => &["--pager"],
        "man" => &["--pager", "--html", "-P", "-H"],
        _ => return None,
    };
    let long_with_arg: &[&str] = match tool {
        "rg" => &[
            "--after-context",
            "--before-context",
            "--color",
            "--colors",
            "--context",
            "--context-separator",
            "--dfa-size-limit",
            "--encoding",
            "--engine",
            "--field-context-separator",
            "--field-match-separator",
            "--file",
            "--generate",
            "--glob",
            "--hostname-bin",
            "--hyperlink-format",
            "--iglob",
            "--ignore-file",
            "--max-columns",
            "--max-count",
            "--max-depth",
            "--max-filesize",
            "--path-separator",
            "--pre",
            "--pre-glob",
            "--regex-size-limit",
            "--regexp",
            "--replace",
            "--sort",
            "--sortr",
            "--threads",
            "--type",
            "--type-add",
            "--type-clear",
            "--type-not",
        ],
        "sort" => &[
            "--batch-size",
            "--buffer-size",
            "--compress-program",
            "--field-separator",
            "--files0-from",
            "--key",
            "--output",
            "--parallel",
            "--random-source",
            "--sort",
            "--temporary-directory",
        ],
        "man" => &[
            "--config-file",
            "--encoding",
            "--extension",
            "--locale",
            "--manpath",
            "--pager",
            "--preprocessor",
            "--prompt",
            "--recode",
            "--sections",
            "--systems",
        ],
        "ag" => &[
            "--ackmate-dir-filter",
            "--color-line-number",
            "--color-match",
            "--color-path",
            "--depth",
            "--filename-pattern",
            "--file-search-regex",
            "--ignore",
            "--ignore-dir",
            "--max-count",
            "--pager",
            "--path-to-ignore",
            "--width",
            "--workers",
        ],
        _ => &[],
    };
    let shorts: &str = match tool {
        "rg" => "efEmjgdtTABCMr",
        "sort" => "koStT",
        "man" => "CRLmMSserEPp",
        "ag" => "gGmpW",
        _ => "",
    };
    let mut index = 0usize;
    while index < args.len() {
        let token = &args[index];
        if token == "--" {
            break;
        }
        let (option, equals, mut payload) = match token.split_once('=') {
            Some((option, value)) => (option.to_owned(), true, Some(value.to_owned())),
            None => (token.clone(), false, None),
        };
        let mut matched = flags.contains(&option.as_str()).then(|| option.clone());
        if tool == "man"
            && (token.starts_with("-P") || token.starts_with("-H"))
            && token.chars().count() > 2
        {
            matched = Some(token[..2].to_owned());
            payload = Some(token[2..].to_owned());
        }
        if let Some(matched) = matched {
            if payload.is_none() && index + 1 < args.len() {
                payload = Some(args[index + 1].clone());
            }
            let had_payload = payload.as_ref().is_some_and(|value| !value.is_empty());
            if let Some(payload) = payload
                && !payload.is_empty()
            {
                return Some((matched, payload));
            }
            index += if !equals && had_payload { 2 } else { 1 };
        } else if long_with_arg.contains(&option.as_str()) && payload.is_none() {
            index += 2;
        } else if token.starts_with('-') && !token.starts_with("--") && token.chars().count() > 1 {
            let chars: Vec<char> = token.chars().skip(1).collect();
            let owner = chars.iter().position(|ch| shorts.contains(*ch));
            index += if owner == Some(chars.len().saturating_sub(1)) {
                2
            } else {
                1
            };
        } else {
            index += 1;
        }
    }
    None
}

/// Upstream `_execution_flag_findings`: `(description, optional executable payload)`.
pub fn execution_flag_findings(command: &str) -> Vec<(String, Option<String>)> {
    let chars: Vec<char> = command.chars().collect();
    let mut ctx = ScanCtx::default();
    let mut findings = Vec::new();
    for segment in top_level_segments(command) {
        let seg_chars: Vec<char> = segment.chars().collect();
        let mut seg_ctx = ScanCtx::default();
        for (start, _, word) in command_word_spans_chars(&seg_chars, &mut seg_ctx) {
            let executable = deobfuscate_word(&word);
            let tokens = shell_segment_tokens(&seg_chars, start);
            let executable_name = base_name(&executable).to_lowercase();
            let family = interpreter_family(&executable);
            let Some(tokens) = tokens else {
                if family.is_some()
                    || matches!(executable_name.as_str(), "sort" | "rg" | "ag" | "man")
                {
                    findings.push((MALFORMED_EXEC_DESCRIPTION.to_owned(), None));
                }
                continue;
            };
            if tokens.is_empty() {
                continue;
            }
            let args = &tokens[1..];
            if let Some(family) = family
                && interpreter_exec_flag(family, args).is_some()
            {
                let payload = if family == "powershell" {
                    powershell_command_payload(args)
                } else {
                    None
                };
                findings.push(("script execution via -e/-c flag".to_owned(), payload));
            } else if family.is_some() && args.iter().any(|token| token.starts_with("<<")) {
                findings.push(("script execution via heredoc".to_owned(), None));
            } else {
                if ["bash", "sh", "zsh", "ksh", "dash"].contains(&executable_name.as_str()) {
                    let (found, payload) = bash_exec_payload(args);
                    if found {
                        findings.push(("shell command via -c/-lc flag".to_owned(), payload));
                    }
                }
                if matches!(executable_name.as_str(), "sort" | "rg" | "ag" | "man")
                    && let Some((option, payload)) = read_tool_exec_flag(&executable_name, args)
                {
                    findings.push((
                        format!("arbitrary program execution via {executable_name} {option}"),
                        Some(payload),
                    ));
                }
            }
        }
    }
    let _ = (&chars, &mut ctx);
    findings
}

/// Upstream `_eval_payloads`: code each command-position `eval` hands back to the shell.
pub fn eval_payloads(command: &str) -> Vec<String> {
    let mut payloads = Vec::new();
    for segment in top_level_segments(command) {
        let seg_chars: Vec<char> = segment.chars().collect();
        let mut ctx = ScanCtx::default();
        for (start, _, word) in command_word_spans_chars(&seg_chars, &mut ctx) {
            if base_name(&deobfuscate_word(&word)).to_lowercase() != "eval" {
                continue;
            }
            let segment_text = shell_command_segment_chars(&seg_chars, &mut ctx, start);
            let Some(tokens) = shell_segment_tokens(&segment_text.chars().collect::<Vec<_>>(), 0)
            else {
                continue;
            };
            let mut args = &tokens[1..];
            if args.first().map(String::as_str) == Some("--") {
                args = &args[1..];
            }
            let payload = args.join(" ");
            if !payload.is_empty() {
                payloads.push(payload);
            }
        }
    }
    payloads
}

/// Upstream `_nested_payloads`: program-bearing option payloads and `eval` code, bounded by the
/// eval nesting cap. `capped` records a source whose deeper eval was not surfaced.
pub fn nested_payloads(
    command: &str,
    eval_depth: usize,
    capped: &mut Vec<String>,
) -> Vec<(String, usize)> {
    let mut payloads = Vec::new();
    for (_, payload) in execution_flag_findings(command) {
        if let Some(payload) = payload
            && !payload.is_empty()
        {
            payloads.push((payload, eval_depth));
        }
    }
    let evals = eval_payloads(command);
    if eval_depth < MAX_EVAL_NESTING {
        for payload in evals {
            if !payload.is_empty() {
                payloads.push((payload, eval_depth + 1));
            }
        }
    } else if !evals.is_empty() {
        capped.push(command.to_owned());
    }
    payloads
}

/// Every executable it would run a carrier hands to a shell: `sh -c`, `env -S`, `eval`, and their
/// nested payloads. Returned in breadth-first discovery order with the eval depth.
pub fn carrier_payloads(command: &str) -> Vec<(String, usize)> {
    let mut visited: HashSet<String> = HashSet::new();
    let mut emitted: HashSet<String> = HashSet::new();
    let mut queue: Vec<(String, usize)> = vec![(command.to_owned(), 0)];
    let mut output = Vec::new();
    let mut capped = Vec::new();
    while let Some((source, depth)) = queue.pop() {
        if !visited.insert(source.clone()) {
            continue;
        }
        for (payload, payload_depth) in nested_payloads(&source, depth, &mut capped) {
            if emitted.insert(payload.clone()) {
                output.push((payload.clone(), payload_depth));
            }
            queue.push((payload, payload_depth));
        }
        if output.len() > 64 {
            break;
        }
    }
    output
}

// ---- sudo stdin walk ----

const SUDO_WORDS: &[&str] = &["sudo", "sudoedit"];
const SUDO_STDIN_DESCRIPTION: &str = "sudo password guessing via stdin (sudo -S/--stdin)";
static CASE_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bcase\b").expect("case"));
static ENV_EXPANSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{[A-Za-z_][A-Za-z0-9_]*\}").expect("env expansion"));

fn sudo_requests_stdin(segment: &str) -> bool {
    let chars: Vec<char> = segment.chars().collect();
    let mut ctx = ScanCtx::default();
    let (_, mut pos, _) = read_shell_word(&chars, 0, &mut ctx);
    loop {
        let next_pos = skip_redirects(&chars, pos, &mut ctx);
        let (start, end, word) = read_shell_word(&chars, next_pos, &mut ctx);
        if start == end {
            return false;
        }
        pos = end;
        let token = long_option("sudo", &deobfuscate_word(&word));
        if token == "--" || token == "-" {
            return false;
        }
        if !token.starts_with('-') {
            if ENV_ASSIGNMENT.is_match(&token) {
                continue;
            }
            return false;
        }
        if token.starts_with("--") {
            if token.split('=').next() == Some("--stdin") {
                return true;
            }
        } else if short_bundle("sudo", &token).0.contains('S') {
            return true;
        }
        if !token.contains('=') && option_kind("sudo", &token).is_some() {
            pos = skip_redirects(&chars, pos, &mut ctx);
            pos = read_shell_word(&chars, pos, &mut ctx).1;
        }
    }
}

fn case_bodies_marked(variant: &str) -> String {
    if !CASE_WORD.is_match(variant) {
        return variant.to_owned();
    }
    let chars: Vec<char> = variant.chars().collect();
    let mut ctx = ScanCtx::default();
    let subst = Subst {
        unquoted: true,
        double_quote: true,
    };
    let mut cuts = Vec::new();
    for step in scan_shell(
        &chars,
        0,
        chars.len(),
        subst,
        true,
        false,
        false,
        true,
        &mut ctx,
    ) {
        if step.kind == StepKind::Char && step.quote.is_none() && chars[step.i] == ')' {
            cuts.push(step.j);
        }
    }
    if cuts.is_empty() {
        return variant.to_owned();
    }
    let mut bounds = vec![0usize];
    bounds.extend(cuts);
    bounds.push(chars.len());
    bounds
        .windows(2)
        .map(|pair| slice(&chars, pair[0], pair[1]))
        .collect::<Vec<_>>()
        .join("\n")
}

fn env_split_operand(tokens: &[String]) -> Option<String> {
    let mut index = 1usize;
    while index < tokens.len() {
        let token = tokens[index].clone();
        if token == "--" || !token.starts_with('-') {
            return None;
        }
        let following = tokens.get(index + 1).cloned().unwrap_or_default();
        if token.starts_with("--") {
            let (name, equals, value) = match token.split_once('=') {
                Some((name, value)) => (name, true, value),
                None => (token.as_str(), false, ""),
            };
            if name == "--split-string" {
                return Some(if equals { value.to_owned() } else { following });
            }
            let takes_value = matches!(name, "--argv0" | "--chdir" | "--unset");
            index += if equals || !takes_value { 1 } else { 2 };
            continue;
        }
        let (_, owner, rest) = short_bundle("env", &token);
        if owner.as_deref() == Some("-S") {
            return Some(if rest.is_empty() { following } else { rest });
        }
        index += if owner.is_some() && rest.is_empty() {
            2
        } else {
            1
        };
    }
    None
}

fn unprojected_env_split_runs_sudo(variant: &str, start: usize, word: &str) -> bool {
    if base_name(&deobfuscate_word(word)).to_lowercase() != "env" {
        return false;
    }
    let chars: Vec<char> = variant.chars().collect();
    let mut ctx = ScanCtx::default();
    let segment = shell_command_segment_chars(&chars, &mut ctx, start);
    let Some(tokens) = shell_segment_tokens(&segment.chars().collect::<Vec<_>>(), 0) else {
        return false;
    };
    if tokens.is_empty() || env_split_payload(&tokens, 0, false, &mut Vec::new()).is_some() {
        return false;
    }
    let Some(operand) = env_split_operand(&tokens) else {
        return false;
    };
    if !operand.contains('$') {
        return false;
    }
    let stripped = ENV_EXPANSION_RE.replace_all(&operand, "").into_owned();
    let Some(words) = split_env_string(&stripped) else {
        return false;
    };
    let words: Vec<String> = words
        .into_iter()
        .filter(|word| !ENV_ASSIGNMENT.is_match(word))
        .collect();
    words.first().is_some_and(|first| {
        SUDO_WORDS.contains(&base_name(&deobfuscate_word(first)).to_lowercase().as_str())
    })
}

fn wrapper_chain_sudo_starts(variant: &str) -> Vec<usize> {
    let chars: Vec<char> = variant.chars().collect();
    let mut ctx = ScanCtx::default();
    let mut output = Vec::new();
    for start in command_starts_chars(&chars, &mut ctx) {
        let mut wrappers = Vec::new();
        let _ = wrapper_prefix_end(&chars, start, &mut ctx, Some(&mut wrappers));
        for offset in wrappers {
            let (_, _, word) = read_shell_word(&chars, offset, &mut ctx);
            let name = base_name(&deobfuscate_word(&word)).to_lowercase();
            if SUDO_WORDS.contains(&name.as_str()) {
                output.push(offset);
            }
        }
    }
    output
}

/// Upstream `_may_request_sudo_stdin`: cheap pre-screen so the full walk runs only when the command
/// can spell sudo reading stdin.
fn may_request_sudo_stdin(command: &str) -> bool {
    if command.chars().any(|ch| matches!(ch, '$' | '`' | '{')) {
        return true;
    }
    static HINT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"-[A-Za-z]*S|--st").expect("stdin hint"));
    let stripped: String = command
        .chars()
        .filter(|ch| !matches!(ch, '\\' | '\'' | '"'))
        .collect();
    let text = normalize_command_for_detection(&stripped);
    text.to_lowercase().contains("sudo") && HINT.is_match(&text)
}

/// Upstream `_su_command_payload`: the `-c` / `--command` string of a `su` / `runuser` argv.
fn su_command_payload(args: &[String]) -> Option<String> {
    let value_long: &[&str] = &[
        "--shell",
        "--group",
        "--supp-group",
        "--whitelist-environment",
        "--user",
    ];
    let command_long: &[&str] = &["--command", "--session-command"];
    let value_short = "sgGwu";
    let mut index = 0usize;
    while index < args.len() {
        let token = &args[index];
        index += 1;
        if token == "--" {
            return None;
        }
        let (option, equals, value) = match token.split_once('=') {
            Some((option, value)) => (option, true, value),
            None => (token.as_str(), false, ""),
        };
        if command_long.contains(&option) {
            return Some(if equals {
                value.to_owned()
            } else {
                args.get(index).cloned().unwrap_or_default()
            })
            .filter(|value| !value.is_empty());
        }
        if value_long.contains(&option) {
            if !equals {
                index += 1;
            }
            continue;
        }
        if !option.starts_with('-') || option.len() < 2 || option.starts_with("--") {
            continue;
        }
        // Short options: the first argument-taking short option owns the rest of the token.
        let chars: Vec<char> = option.chars().skip(1).collect();
        for (offset, ch) in chars.iter().enumerate() {
            if *ch == 'c' {
                let rest: String = chars[offset + 1..].iter().collect();
                let payload = if rest.is_empty() {
                    args.get(index).cloned().unwrap_or_default()
                } else {
                    rest
                };
                return (!payload.is_empty()).then_some(payload);
            }
            if value_short.contains(*ch) {
                if offset + 1 == chars.len() {
                    index += 1;
                }
                break;
            }
        }
    }
    None
}

/// Literal command strings carried by `env -S`, `su -c` / `runuser -c` or a shell `-c` flag.
fn carried_literal_payloads(command: &str) -> Vec<String> {
    let mut payloads = Vec::new();
    for (_, payload) in execution_flag_findings(command) {
        if let Some(payload) = payload
            && !payload.is_empty()
        {
            payloads.push(payload);
        }
    }
    for segment in top_level_segments(command) {
        let seg_chars: Vec<char> = segment.chars().collect();
        let mut ctx = ScanCtx::default();
        for (start, _, word) in command_word_spans_chars(&seg_chars, &mut ctx) {
            let name = base_name(&deobfuscate_word(&word)).to_lowercase();
            if !matches!(name.as_str(), "env" | "su" | "runuser") {
                continue;
            }
            let segment_text = shell_command_segment_chars(&seg_chars, &mut ctx, start);
            let seg_text_chars: Vec<char> = segment_text.chars().collect();
            let Some(tokens) = shell_segment_tokens(&seg_text_chars, 0) else {
                continue;
            };
            if tokens.is_empty() {
                continue;
            }
            let payload = if name == "env" {
                let mut capped = Vec::new();
                env_split_payload(&tokens, 0, false, &mut capped)
            } else {
                su_command_payload(&tokens[1..])
            };
            if let Some(payload) = payload
                && !payload.is_empty()
            {
                payloads.push(payload);
            }
        }
    }
    payloads
}

/// Literal carrier payloads including `env -S` / `su -c`, recursing a bounded depth.
fn carried_payload_tree(command: &str) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut frontier = vec![command.to_owned()];
    let mut output = Vec::new();
    for _ in 0..4 {
        let mut next = Vec::new();
        for source in frontier {
            for payload in carried_literal_payloads(&source) {
                if seen.insert(payload.clone()) {
                    output.push(payload.clone());
                    next.push(payload.clone());
                }
                let peeled = strip_wrapper_prefixes(&payload);
                if peeled != payload && seen.insert(peeled.clone()) {
                    output.push(peeled.clone());
                    next.push(peeled);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    output
}

static QUOTED_HEREDOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<<-?[ \t]*(?:'([A-Za-z0-9_.-]+)'|"([A-Za-z0-9_.-]+)")([^\n]*)\n"#)
        .expect("quoted heredoc")
});

/// Upstream `literal_heredoc_bodies`: spans of quoted-delimiter heredoc bodies that a literal
/// `cat`/`tee` reader only copies (never a shell, pipe, or other consumer).
pub fn literal_heredoc_body_ranges(command: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut cursor = 0usize;
    while let Some(captures) = QUOTED_HEREDOC.captures_at(command, cursor) {
        let whole = captures.get(0).expect("heredoc match");
        let opener = whole.start();
        if opener < cursor {
            break;
        }
        let line_start = command[..opener].rfind('\n').map_or(0, |index| index + 1);
        let prefix = &command[line_start..opener];
        let words: Vec<&str> = prefix
            .rsplit([';', '&', '|', '('])
            .next()
            .unwrap_or("")
            .split_whitespace()
            .collect();
        let consumer = words
            .first()
            .map(|word| base_name(word).to_lowercase())
            .unwrap_or_default();
        if !matches!(consumer.as_str(), "cat" | "tee") {
            cursor = whole.end();
            continue;
        }
        let delimiter = captures
            .get(1)
            .or_else(|| captures.get(2))
            .map_or("", |m| m.as_str());
        let mut body_start = whole.end();
        let mut header = captures.get(3).map_or("", |m| m.as_str()).to_owned();
        let mut continued = false;
        for _ in 0..8 {
            if !header.ends_with('\\') || header.contains(['|', ';', '&']) {
                break;
            }
            let line_end = command[body_start..]
                .find('\n')
                .map_or(command.len(), |index| body_start + index);
            header.pop();
            header.push_str(&command[body_start..line_end]);
            body_start = (line_end + 1).min(command.len());
            continued = true;
        }
        if continued && header.contains(['|', ';', '&']) {
            cursor = whole.end();
            continue;
        }
        let close_re =
            Regex::new(&format!("(?m)^\t*{}$", regex::escape(delimiter))).expect("heredoc close");
        if let Some(close) = close_re.find(&command[body_start..]) {
            spans.push((body_start, body_start + close.start()));
            cursor = body_start + close.end();
        } else {
            spans.push((body_start, command.len()));
            cursor = command.len();
        }
    }
    spans
}

/// Replace literal heredoc bodies with spaces (newlines preserved), matching upstream
/// `_blank_literal_heredoc_bodies` so a quote inside a data body cannot hide later commands.
pub fn blank_literal_heredoc_bodies(command: &str) -> String {
    let spans = literal_heredoc_body_ranges(command);
    if spans.is_empty() {
        return command.to_owned();
    }
    let mut result = String::with_capacity(command.len());
    let mut span_index = 0usize;
    for (offset, ch) in command.char_indices() {
        while span_index < spans.len() && offset >= spans[span_index].1 {
            span_index += 1;
        }
        if span_index < spans.len() && offset >= spans[span_index].0 && offset < spans[span_index].1
        {
            result.push(if ch == '\n' { '\n' } else { ' ' });
        } else {
            result.push(ch);
        }
    }
    result
}

/// Replace every command-position word with its deobfuscated spelling (`"reboot"`, `r\m`).
pub fn deobfuscate_command_words(command: &str) -> String {
    if command.chars().count() > 4096 {
        return command.to_owned();
    }
    let chars: Vec<char> = command.chars().collect();
    let offsets = byte_offsets(&chars);
    let mut ctx = ScanCtx::default();
    let mut spans: Vec<(usize, usize, String)> = command_word_spans_chars(&chars, &mut ctx)
        .into_iter()
        .filter_map(|(start, end, word)| {
            let deobfuscated = deobfuscate_word(&word);
            (deobfuscated != word && !deobfuscated.is_empty()).then_some((start, end, deobfuscated))
        })
        .collect();
    spans.sort_by_key(|span| (span.0, std::cmp::Reverse(span.1)));
    let mut output = String::new();
    let mut cursor = 0usize;
    let mut previous_end = 0usize;
    for (start, end, replacement) in spans {
        if start < previous_end {
            continue;
        }
        let byte_start = offsets[start];
        let byte_end = offsets[end];
        if byte_start < cursor {
            continue;
        }
        output.push_str(&command[cursor..byte_start]);
        output.push_str(&replacement);
        cursor = byte_end;
        previous_end = end;
    }
    if cursor == 0 {
        return command.to_owned();
    }
    output.push_str(&command[cursor..]);
    output
}

/// Every source variant the sudo/hardline walk inspects: raw, normalized, ANSI-C expanded,
/// wrapper-peeled and literal carrier payloads (`sh -c`, `eval`, `env -S`, `su -c`).
pub fn detection_sources(command: &str) -> Vec<String> {
    let mut output: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let push = |value: String, output: &mut Vec<String>, seen: &mut HashSet<String>| {
        if !value.is_empty() && seen.insert(value.clone()) {
            output.push(value);
        }
    };
    let heredoc_blank = blank_literal_heredoc_bodies(command);
    let masked = mask_quoted_newlines(&expand_ansi_c_quotes(&heredoc_blank));
    let normalized = normalize_command_for_detection(&masked);
    push(normalized.clone(), &mut output, &mut seen);
    if heredoc_blank != command {
        push(
            normalize_command_for_detection(command),
            &mut output,
            &mut seen,
        );
    }
    if command.contains('\\') {
        push(
            normalize_command_for_detection(command),
            &mut output,
            &mut seen,
        );
    }
    let stripped = strip_wrapper_prefixes(&masked);
    if stripped != masked {
        push(
            normalize_command_for_detection(&stripped),
            &mut output,
            &mut seen,
        );
        for (payload, _) in carrier_payloads(&stripped) {
            push(
                normalize_command_for_detection(&payload),
                &mut output,
                &mut seen,
            );
        }
    }
    for (payload, _) in carrier_payloads(&masked) {
        push(
            normalize_command_for_detection(&payload),
            &mut output,
            &mut seen,
        );
        push(payload, &mut output, &mut seen);
    }
    if masked != command {
        for (payload, _) in carrier_payloads(command) {
            push(
                normalize_command_for_detection(&payload),
                &mut output,
                &mut seen,
            );
        }
    }
    for payload in carried_payload_tree(&masked) {
        push(
            normalize_command_for_detection(&payload),
            &mut output,
            &mut seen,
        );
        push(payload, &mut output, &mut seen);
    }
    if stripped != masked {
        for payload in carried_payload_tree(&stripped) {
            push(
                normalize_command_for_detection(&payload),
                &mut output,
                &mut seen,
            );
            push(payload, &mut output, &mut seen);
        }
    }
    // Also keep the masked/dequoted raw forms for command-position walks and deobfuscate
    // command-position words (`"reboot"`, `r\m`, `busybox "reboot"`).
    let mut pending: Vec<String> = vec![masked, stripped];
    pending.extend(output.clone());
    for value in pending {
        if seen.insert(value.clone()) {
            output.push(value.clone());
        }
        if blank_literal_heredoc_bodies(&value) == value {
            let deobfuscated = deobfuscate_command_words(&value);
            if deobfuscated != value && seen.insert(deobfuscated.clone()) {
                output.push(deobfuscated);
            }
        }
    }
    output
}

/// Upstream `check_sudo_stdin_guard` state shape: `Err(PARSER_LIMIT_DESCRIPTION)` when the walk
/// could not read a carrier/eval chain to the end, `Ok(Some(desc))` when blocked, `Ok(None)`
/// otherwise. `sudo_password_configured` mirrors a bound profile with `SUDO_PASSWORD`.
pub fn sudo_stdin_guard(
    command: &str,
    sudo_password_configured: bool,
) -> Result<Option<String>, String> {
    if sudo_password_configured || !may_request_sudo_stdin(command) {
        return Ok(None);
    }
    if command_parser_limit_exceeded(command) {
        return Err(PARSER_LIMIT_DESCRIPTION.to_owned());
    }
    let sources = detection_sources(command);
    let mut capped = false;
    let mut candidates: Vec<String> = Vec::new();
    for source in &sources {
        candidates.push(source.clone());
        let marked = case_bodies_marked(source);
        if marked != *source {
            candidates.push(marked);
        }
    }
    // Check payload depth cap separately: nested eval past MAX_EVAL_NESTING flags capped.
    let mut pending: Vec<(String, usize)> = vec![(command.to_owned(), 0)];
    let mut seen: HashSet<String> = HashSet::new();
    let mut work = (MAX_EVAL_NESTING + 1) * command.chars().count() + 1024;
    while let Some((source, depth)) = pending.pop() {
        if !seen.insert(source.clone()) {
            continue;
        }
        if source != command {
            let len = source.chars().count();
            if len > work {
                capped = true;
                break;
            }
            work -= len;
        }
        let mut inner_capped = Vec::new();
        let payloads = nested_payloads(&source, depth, &mut inner_capped);
        if !inner_capped.is_empty() {
            capped = true;
        }
        for (payload, payload_depth) in payloads {
            if !seen.contains(&payload) {
                pending.push((payload, payload_depth));
            }
        }
    }
    if capped {
        return Err(PARSER_LIMIT_DESCRIPTION.to_owned());
    }
    for variant in candidates {
        let chars: Vec<char> = variant.chars().collect();
        let mut ctx = ScanCtx::default();
        for (start, _, word) in command_word_spans_chars(&chars, &mut ctx) {
            let name = base_name(&deobfuscate_word(&word)).to_lowercase();
            if SUDO_WORDS.contains(&name.as_str()) {
                let segment = shell_command_segment_chars(&chars, &mut ctx, start);
                if sudo_requests_stdin(&segment) {
                    return Ok(Some(SUDO_STDIN_DESCRIPTION.to_owned()));
                }
            }
            if unprojected_env_split_runs_sudo(&variant, start, &word) {
                return Ok(Some(SUDO_STDIN_DESCRIPTION.to_owned()));
            }
        }
        for start in wrapper_chain_sudo_starts(&variant) {
            let chars: Vec<char> = variant.chars().collect();
            let mut ctx = ScanCtx::default();
            let segment = shell_command_segment_chars(&chars, &mut ctx, start);
            if sudo_requests_stdin(&segment) {
                return Ok(Some(SUDO_STDIN_DESCRIPTION.to_owned()));
            }
        }
    }
    Ok(None)
}

// ---- deny projections ----

/// Upstream `_dequoted_escape`: what a backslash escape leaves after shell quote removal.
fn dequoted_escape(ch: char, quote: Option<char>) -> String {
    if ch == '\n' {
        return String::new();
    }
    if quote.is_none() || matches!(ch, '$' | '`' | '"' | '\\') {
        ch.to_string()
    } else {
        format!("\\{ch}")
    }
}

/// Upstream `_deny_projection_variants`: executable words and carrier payloads at command position,
/// with shell quote removal and folded basenames. Returns `(variants, capped)` where a non-empty
/// `capped` means a source was not read through (deep eval chain, spent work bound).
pub fn deny_projection_variants(command: &str) -> (Vec<String>, Vec<String>) {
    let heredoc_blank = blank_literal_heredoc_bodies(command);
    let roots: Vec<String> = vec![
        expand_ansi_c_quotes(&heredoc_blank),
        normalize_command_for_detection(&heredoc_blank),
        expand_ansi_c_quotes(command),
        normalize_command_for_detection(command),
    ];
    let roots: Vec<String> = {
        let mut seen = HashSet::new();
        roots
            .into_iter()
            .filter(|root| seen.insert(root.clone()))
            .collect()
    };
    let mut pending: Vec<(String, usize)> = roots.iter().cloned().map(|root| (root, 0)).collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut variants: Vec<String> = Vec::new();
    let mut capped: Vec<String> = Vec::new();
    let mut work: i64 = ((MAX_EVAL_NESTING as i64) + 1) * command.chars().count() as i64 + 1024;
    let mut variant_set: HashSet<String> = HashSet::new();
    while let Some((source, eval_depth)) = pending.pop() {
        if !seen.insert(source.clone()) {
            continue;
        }
        if !roots.contains(&source) {
            work -= source.chars().count() as i64;
            if work < 0 {
                capped.push(source);
                return (variants, capped);
            }
        }
        let chars: Vec<char> = source.chars().collect();
        let mut ctx = ScanCtx::default();
        let offsets = byte_offsets(&chars);
        let spans = command_word_spans_chars(&chars, &mut ctx);
        for (span_start, _, word) in spans {
            let segment = shell_command_segment_chars(&chars, &mut ctx, span_start);
            let executable = deobfuscate_word(&word);
            let segment_char_len = segment.chars().count();
            let span_byte = offsets[span_start];
            let segment_end = span_byte + segment.len();
            let tail = if segment_end <= source.len() {
                &source[span_byte..segment_end]
            } else {
                ""
            };
            // The command word may be deobfuscated differently from its raw slice; use the segment
            // tail past the raw word length when it lines up.
            let raw_word_len = word.len();
            let tail = if tail.len() >= raw_word_len {
                &tail[raw_word_len..]
            } else {
                ""
            };
            let tail_chars: Vec<char> = tail.chars().collect();
            let mut parts = String::new();
            let mut bare = String::new();
            for step in scan_shell(
                &tail_chars,
                0,
                tail_chars.len(),
                Subst::default(),
                false,
                false,
                false,
                false,
                &mut ctx,
            ) {
                if step.kind == StepKind::Char
                    && step.quote.is_none()
                    && tail_chars[step.i].is_whitespace()
                {
                    if !parts.ends_with(' ') {
                        parts.push(' ');
                        bare.push(' ');
                    }
                } else {
                    parts.push_str(&slice(&tail_chars, step.i, step.j));
                    match step.kind {
                        StepKind::Esc => {
                            if let Some(ch) = tail_chars.get(step.i + 1) {
                                bare.push_str(&dequoted_escape(*ch, step.quote));
                            }
                        }
                        StepKind::Quote => {}
                        _ => bare.push_str(&slice(&tail_chars, step.i, step.j)),
                    }
                }
            }
            let _ = segment_char_len;
            let names = [executable.clone(), base_name(&executable).to_owned()];
            for name in names {
                if name.is_empty() {
                    continue;
                }
                let candidate = format!("{name}{parts}");
                if variant_set.insert(candidate.clone()) {
                    variants.push(candidate);
                }
                let bare_candidate = format!("{name}{bare}");
                if variant_set.insert(bare_candidate.clone()) {
                    variants.push(bare_candidate.clone());
                }
                let normalized = normalize_command_for_detection(&bare_candidate);
                if variant_set.insert(normalized.clone()) {
                    variants.push(normalized);
                }
            }
            if base_name(&executable).eq_ignore_ascii_case("env")
                && let Some(tokens) = shell_segment_tokens(&segment.chars().collect::<Vec<_>>(), 0)
            {
                let mut inner_capped = Vec::new();
                if let Some(payload) = env_split_payload(&tokens, 0, true, &mut inner_capped) {
                    pending.push((payload, eval_depth));
                }
                capped.extend(inner_capped);
            }
        }
        let mut inner_capped = Vec::new();
        for (payload, payload_depth) in nested_payloads(&source, eval_depth, &mut inner_capped) {
            pending.push((payload, payload_depth));
        }
        capped.extend(inner_capped);
    }
    (variants, capped)
}

// ---- parser limits ----

/// Upstream `substitution_depth`: deepest real `$(...)` nesting under shell quoting; quoted
/// heredoc bodies are data, unquoted bodies expand.
pub fn substitution_depth(command: &str) -> usize {
    let chars: Vec<char> = command.chars().collect();
    let mut deepest = 0usize;
    substitution_depth_span(&chars, 0, chars.len(), &mut deepest);
    deepest
}

fn substitution_depth_span(chars: &[char], start: usize, end: usize, deepest: &mut usize) {
    // Frames: quote state, unquoted '(' count, is `$((`.
    let mut frames: Vec<(Option<char>, usize, bool)> = vec![(None, 0, false)];
    let mut heredocs: Vec<(String, bool, bool)> = Vec::new();
    let mut skip_spans: Vec<(usize, usize)> = Vec::new();
    let mut index = start;
    let n = end.min(chars.len());
    while index < n {
        if !skip_spans.is_empty() && index == skip_spans[0].0 {
            index = skip_spans.remove(0).1;
            continue;
        }
        let ch = chars[index];
        let frame_quote = frames.last().expect("frame").0;
        if ch == '#'
            && frame_quote.is_none()
            && index.checked_sub(1).and_then(|i| chars.get(i)) != Some(&')')
            && is_comment_start(chars, index)
        {
            index = find_char(chars, index, n, '\n').unwrap_or(n);
            if index >= n {
                break;
            }
            continue;
        }
        if starts_with(chars, index, "<<<") {
            index += 3;
            continue;
        }
        let frame_is_arith = frames.last().expect("frame").2;
        if ch == '<'
            && frame_quote.is_none()
            && !frame_is_arith
            && starts_with(chars, index, "<<")
            && !starts_with(chars, index, "<<<")
        {
            let mut cursor = index + 2;
            let strip_tabs = chars.get(cursor) == Some(&'-');
            if strip_tabs {
                cursor += 1;
            }
            while chars.get(cursor).is_some_and(|c| *c == ' ' || *c == '\t') {
                cursor += 1;
            }
            let word_start = cursor;
            while cursor < n {
                let c = chars[cursor];
                if c == '\'' || c == '"' {
                    let quote = c;
                    cursor += 1;
                    while cursor < n && chars[cursor] != quote {
                        if quote == '"' && chars[cursor] == '\\' {
                            cursor += 1;
                        }
                        cursor += 1;
                    }
                    if cursor < n {
                        cursor += 1;
                    }
                    continue;
                }
                if c == '\\' {
                    cursor += 2;
                    continue;
                }
                if c.is_whitespace() || ";&|<>()'\"\\".contains(c) {
                    break;
                }
                cursor += 1;
            }
            if cursor > word_start {
                let word = slice(chars, word_start, cursor);
                let quoted = word.contains('\'') || word.contains('"') || word.contains('\\');
                let delimiter = word
                    .chars()
                    .filter(|c| *c != '\'' && *c != '"')
                    .collect::<String>()
                    .replace("\\", "");
                heredocs.push((delimiter, strip_tabs, quoted));
                index = cursor;
                continue;
            }
        }
        if ch == '\n' && frame_quote.is_none() && !heredocs.is_empty() {
            // Quoted-delimiter heredoc bodies are skipped; unquoted bodies expand substitutions.
            let mut body_cursor = index + 1;
            for (delimiter, strip_tabs, quoted) in heredocs.drain(..) {
                let body_start = body_cursor;
                let mut line = String::new();
                let mut cursor = body_cursor;
                loop {
                    if cursor >= n {
                        break;
                    }
                    let line_end = find_char(chars, cursor, n, '\n').unwrap_or(n);
                    line.push_str(&slice(chars, cursor, line_end));
                    cursor = if line_end < n { line_end + 1 } else { n };
                    let candidate = if strip_tabs {
                        line.trim_start_matches('\t')
                    } else {
                        &line
                    };
                    if candidate == delimiter {
                        break;
                    }
                    line.clear();
                }
                if quoted {
                    skip_spans.push((body_start, cursor.saturating_sub(1)));
                }
                body_cursor = cursor;
            }
            skip_spans.sort();
        }
        let frame = frames.last_mut().expect("frame");
        if ch == '\'' && frame.0.is_none() {
            if let Some(close) = find_char(chars, index + 1, n, '\'') {
                let mut nested = 0usize;
                substitution_depth_span(chars, index + 1, close, &mut nested);
                *deepest = (*deepest).max(frames.len() - 1 + nested);
                index = close;
            } else {
                let mut nested = 0usize;
                substitution_depth_span(chars, index + 1, n, &mut nested);
                *deepest = (*deepest).max(frames.len() - 1 + nested);
                index = n;
            }
        } else if ch == '\\' {
            index += 1;
        } else if ch == '$' && chars.get(index + 1) == Some(&'(') {
            let arithmetic = chars.get(index + 2) == Some(&'(');
            frames.push((None, 0, arithmetic));
            *deepest = (*deepest).max(frames.len() - 1);
            index += 1;
        } else if frame.0 == Some('"') {
            if ch == '"' {
                frame.0 = None;
            }
        } else if ch == '"' {
            frame.0 = Some('"');
        } else if ch == '(' {
            frame.1 += 1;
        } else if ch == ')' {
            if frame.1 > 0 {
                frame.1 -= 1;
            } else if frames.len() > 1 {
                frames.pop();
            }
        }
        index += 1;
    }
}

const MAX_SCAN_UNITS: i64 = 4_000_000;
const SCAN_UNITS_PER_CHAR: i64 = 16;

/// Upstream parser-budget check: true when a detection scan of *command* exhausts its step
/// budget before reading the whole input. The normalizers' escape stripping can mint synthetic
/// `$(` nests that the budgeted scanner then walks; ordinary scripts stay well inside the bound.
pub fn scan_work_incomplete(command: &str) -> bool {
    if command_parser_limit_exceeded(command) {
        return false;
    }
    let limit = MAX_SCAN_UNITS + SCAN_UNITS_PER_CHAR * command.chars().count() as i64;
    let mut ctx = ScanCtx::with_budget(limit);
    let expanded = expand_ansi_c_quotes(command);
    let masked = mask_quoted_newlines(&expanded);
    let normalized = normalize_command_for_detection(&masked);
    for variant in [
        masked.clone(),
        normalized.clone(),
        normalize_command_for_detection(command),
    ] {
        if ctx.exceeded {
            break;
        }
        let chars: Vec<char> = variant.chars().collect();
        let starts = command_starts_chars(&chars, &mut ctx);
        for start in &starts {
            if !ctx.charge((chars.len().saturating_sub(*start)) as i64) {
                break;
            }
        }
        if ctx.exceeded {
            break;
        }
        let _ = command_word_spans_chars(&chars, &mut ctx);
        if ctx.exceeded {
            break;
        }
    }
    ctx.exceeded
}

/// Upstream `_command_parser_limit_exceeded`: size, separator-free length, real `$(...)` nesting
/// and separator count limits. Crossing one fails closed as a hardline parser-limit refusal.
pub fn command_parser_limit_exceeded(command: &str) -> bool {
    if command.chars().count() > MAX_DETECTION_COMMAND_CHARS {
        return true;
    }
    if command.chars().count() > MAX_SEPARATOR_FREE_COMMAND_CHARS
        && !command.chars().any(|ch| ";&|\n".contains(ch))
    {
        return true;
    }
    let folded: String = command.nfkc().collect();
    if substitution_depth(&folded) > MAX_SUBSTITUTION_DEPTH {
        return true;
    }
    let no_continuations = LINE_CONTINUATION.replace_all(&folded, "").into_owned();
    if substitution_depth(&no_continuations) > MAX_SUBSTITUTION_DEPTH {
        return true;
    }
    command.chars().filter(|ch| ";&|\n".contains(*ch)).count() >= MAX_DETECTION_SEGMENTS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_scanner_splits_command_position_words() {
        let words = command_word_spans("env -i FOO=bar /usr/bin/sudo -n id -u");
        assert!(words.iter().any(|w| w.2 == "/usr/bin/sudo"), "{words:?}");
        let words = command_word_spans("echo \"sudo -n id\"; git \"status\"");
        assert_eq!(
            words.iter().map(|w| w.2.as_str()).collect::<Vec<_>>(),
            ["echo", "git"]
        );
        let words = command_word_spans("command -v sudo; sudo -S id");
        assert_eq!(
            words.iter().map(|w| w.2.as_str()).collect::<Vec<_>>(),
            ["command", "sudo", "id"]
        );
        assert!(!words.iter().any(|w| w.2 == "-v"));
    }

    #[test]
    fn sudo_stdin_walk_matches_upstream_command_positions() {
        let blocked = [
            "sudo -S whoami",
            "echo hunter2 | sudo -S whoami",
            "sudo -S -u root whoami",
            "sudo -S apt-get install foo",
            "sudo -k && sudo -S whoami",
            "env sudo -S whoami",
            "env FOO=1 sudo -S whoami",
            "time sudo -S whoami",
            "nohup sudo -S whoami",
            "nice sudo -S whoami",
            "timeout 60 sudo -S whoami",
            "command sudo -S whoami",
            "sudo sudo -S whoami",
            "(sudo -S whoami)",
            "{ sudo -S whoami; }",
            "if true; then sudo -S whoami; fi",
            "x=$(sudo -S whoami)",
            "sudo -E -S whoami",
            "sudo -u root -S whoami",
            "sudo --user=root -S whoami",
            "sudo -p 'pw: ' -S whoami",
            "sudo -ES whoami",
            "sudo --stdin whoami",
            "bash -c 'sudo -S whoami'",
            "sh -c 'echo pw | sudo -S whoami'",
            "env -S 'sudo -S whoami'",
            "eval 'sudo -S whoami'",
            "builtin eval 'sudo -S whoami'",
            "sudo </tmp/in -S whoami",
            "sudo 2>/dev/null -S whoami",
            "sudo 2>&1 -S whoami",
            "sudo &>/dev/null -S whoami",
            "sudo &>>/dev/null -S whoami",
            "sudo <&0 -S whoami",
            "sudo >/dev/null 2>&1 -S whoami",
            "sudoedit -S /etc/hosts",
            "/usr/bin/sudoedit -S /etc/hosts",
            "sudo -u >/dev/null root -S whoami",
            "sudo FOO=1 -S whoami",
            "sudo -C 3 -S whoami",
            "sudo -D /tmp -S whoami",
            "sudo -R /tmp -S whoami",
            "sudo -T 5 -S whoami",
            "sudo -a auth -S whoami",
            "sudo -r role -S whoami",
            "sudo -t type -S whoami",
            "sudo -U root -S whoami",
            "sudo --chdir /tmp -S whoami",
            "sudo --chroot=/tmp -S whoami",
            "sudo --command-timeout 5 -S whoami",
            "sudo --role role -S whoami",
            "sudo --type type -S whoami",
            "sudo --other-user root -S whoami",
            "sudo --login-class cls -S whoami",
            "sudo --auth-type a -S whoami",
            "sudo --st whoami",
            "sudo --stdi whoami",
            "sudo --u root -S whoami",
            "sudo -l -S whoami",
            "sudo -lS whoami",
            "eval 'bash -c \"sudo -S whoami\"'",
            "env -S 'bash -c \"sudo -S whoami\"'",
            "env -S 'F=-S sudo ${F} whoami'",
            "env -S 'sudo -S ${DUMMY}x'",
            "env -iS'sudo -S whoami'",
            "eval $'sudo -S whoami'",
            "bash -c $'sudo -S whoami'",
            "$'s\\165do' -S whoami",
            "sudo $'-S' whoami",
            "case a in a) sudo -S whoami;; esac",
            "case a in (a) sudo -S whoami;; esac",
            "(case a in a) sudo -S whoami;; esac)",
            "bash -c 'case a in a) sudo -S whoami;; esac'",
            "env -S 'sudo\\_-S whoami${V}'",
            "s\\udo -S whoami",
            "\"sudo\" -S whoami",
            "/usr/bin/sudo -S whoami",
            "sudo -''S whoami",
            "sudo -u root sudo -S whoami",
            "chroot /tmp sudo -S whoami",
            "xargs sudo -S whoami",
            "nice -n 5 xargs -n1 sudo -S whoami",
            "coproc sudo -S whoami",
        ];
        for command in blocked {
            assert_eq!(
                sudo_stdin_guard(command, false),
                Ok(Some(SUDO_STDIN_DESCRIPTION.to_owned())),
                "expected block for {command:?}"
            );
        }
        let allowed = [
            "sudo whoami",
            "sudo apt-get update",
            "sudo -u root whoami",
            "echo -S hello",
            "some_tool -S thing",
            "echo 'use sudo -S to pipe passwords'",
            "echo sudo -S hello",
            "git commit -m 'ran sudo -S yesterday'",
            "echo '$(sudo -S whoami)'",
            "sudo -s whoami",
            "sudo -uS whoami",
            "sudo -p 'pw: ' whoami",
            "sudo --verbose -s whoami",
            "eval 'echo sudo -S'",
            "env -S 'echo hi'",
            "sudo -u >/dev/null -S whoami",
            "env -S 'echo sudo $V'",
            "ssh host sudo -S whoami",
            "/usr/bin/time -o sudo -f -S true",
            "xargs -E sudo -I -S echo",
        ];
        for command in allowed {
            assert_eq!(
                sudo_stdin_guard(command, false),
                Ok(None),
                "over-matched {command:?}"
            );
        }
    }

    #[test]
    fn nested_carrier_payloads_are_discovered() {
        let payloads: Vec<String> = carrier_payloads("eval 'bash -c \"sudo -S whoami\"'")
            .into_iter()
            .map(|(payload, _)| payload)
            .collect();
        assert!(
            payloads
                .iter()
                .any(|payload| payload.trim() == "sudo -S whoami"),
            "{payloads:?}"
        );
    }

    #[test]
    fn parser_budget_flags_upstream_unread_scripts() {
        let grep = r#"v=$(grep -o "[^\"]*" f)"#;
        let grep_500 = vec![grep; 500].join("\n");
        let bear_800 = (0..800)
            .map(|i| {
                if i % 2 == 0 {
                    format!(r#"v=$(grep -o "\"f{i}\":\"[^\"]*\"" out.json)"#)
                } else {
                    format!(r#"echo "step {i}""#)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let teknium = vec![
            r#"if [ -f "$f" ]; then v=$(grep -o "name=\"[^\"]*\"" "$f" | head -1); echo "$(date) $v" >> log.txt; fi"#;
            175
        ]
        .join("\n");
        assert!(scan_work_incomplete(&grep_500));
        assert!(scan_work_incomplete(&bear_800));
        assert!(scan_work_incomplete(&teknium));
        assert!(!scan_work_incomplete("echo ok"));
        assert!(!scan_work_incomplete("rm -rf build/"));
    }

    #[test]
    fn literal_heredoc_bodies_are_blanked_for_command_scans() {
        let command = "cat <<'EOF'\nit's; true; \"reboot\"\nEOF\ntrue; sudo -n id";
        let blanked = blank_literal_heredoc_bodies(command);
        assert!(!blanked.contains("reboot"), "{blanked}");
        assert!(blanked.contains("sudo -n id"), "{blanked}");
        assert_eq!(
            blanked.chars().filter(|ch| *ch == '\n').count(),
            command.chars().filter(|ch| *ch == '\n').count()
        );
        // `bash <<EOF` executes the body, so it stays visible.
        let shell = "bash <<'EOF'\nreboot\nEOF";
        assert_eq!(blank_literal_heredoc_bodies(shell), shell);
        // Commands after a literal heredoc stay in the deny projections even with body quotes.
        let (variants, capped) = deny_projection_variants("cat <<'EOF'\nit's\nEOF\nsudo -n id");
        assert!(capped.is_empty());
        assert!(
            variants
                .iter()
                .any(|variant| variant.trim() == "sudo -n id"),
            "{variants:?}"
        );
    }

    #[test]
    fn env_split_projects_literal_argv() {
        let tokens = vec!["env".to_owned(), "-S".to_owned(), "echo hi".to_owned()];
        assert_eq!(
            env_split_payload_public(&tokens, false).as_deref(),
            Some("echo hi")
        );
        assert_eq!(
            split_env_string(r"a\_b").as_deref(),
            Some(&["a".to_owned(), "b".to_owned()][..])
        );
        assert_eq!(
            split_env_string(r"a\cb ignored").as_deref(),
            Some(&["a".to_owned()][..])
        );
        assert_eq!(split_env_string(r"'unclosed"), None);
        assert_eq!(
            split_env_string_unresolved("${SYNTHETIC} sudo -n id").as_deref(),
            Some(&["sudo".to_owned(), "-n".to_owned(), "id".to_owned()][..])
        );
    }
}
