//! One-line summaries of old tool results, ported from the pinned upstream
//! `_summarize_tool_result` family (`agent/context_compressor.py` and
//! `agent/context_compressor_prune.py` at 403e21026342e4fb5856fee10926213e10b9e678).
//!
//! Only the tools this port offers have a specialized summarizer: `terminal`, `read_file`,
//! `write_file`, `search_files`, `patch`, `memory`, `todo_list` and `process_manage`. Every other
//! tool takes the generic stub. Argument maps do not keep Python's insertion order, so a generic
//! stub over several arguments is not produced here (see `generic_stub`).

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

use super::{PRUNE_MIN_CHARS, elide, py_repr, thousands};

fn is_py_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

/// Python `str.split()` joined by one space.
pub(super) fn collapse(text: &str) -> String {
    text.split(is_py_space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Python `str.splitlines()`.
fn py_splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        let is_break = matches!(
            c,
            '\n' | '\r'
                | '\u{b}'
                | '\u{c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        lines.push(&text[start..index]);
        let mut end = index + c.len_utf8();
        if c == '\r'
            && let Some(&(next, '\n')) = chars.peek()
        {
            end = next + 1;
            chars.next();
        }
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn take_chars(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

/// Python `str(value)` of a parsed JSON value.
pub(super) fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => py_value_repr(other),
    }
}

fn py_value_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => py_repr(text),
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(py_value_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(map) => {
            let items: Vec<_> = map
                .iter()
                .map(|(key, value)| format!("{}: {}", py_repr(key), py_value_repr(value)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

fn py_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::Bool(true)) => true,
    }
}

/// `args.get(key, default)` rendered by `str()`.
fn arg_or(args: &Map<String, Value>, key: &str, default: &str) -> String {
    args.get(key).map_or_else(|| default.to_owned(), py_str)
}

/// Upstream `_str_arg`: a missing or null argument is `default`; other values use `str()`.
fn str_arg_or(args: &Map<String, Value>, key: &str, default: &str) -> String {
    match args.get(key) {
        None | Some(Value::Null) => default.to_owned(),
        Some(value) => py_str(value),
    }
}

/// Upstream `_str_arg` with its empty-string default.
fn str_arg(args: &Map<String, Value>, key: &str) -> String {
    str_arg_or(args, key, "")
}

fn json_dict(text: &str) -> Map<String, Value> {
    if text.is_empty() {
        return Map::new();
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// `" {label}: {reason}"` on one line, or `" {label}"` when there is no message.
fn failure_suffix(reason: Option<&Value>, label: &str) -> String {
    let preview = if py_truthy(reason) {
        take_chars(&collapse(&py_str(reason.unwrap_or(&Value::Null))), 80)
    } else {
        String::new()
    };
    if preview.is_empty() {
        format!(" {label}")
    } else {
        format!(" {label}: {preview}")
    }
}

fn payload_failure_suffix(payload: &Map<String, Value>) -> String {
    let error = payload.get("error");
    if !py_truthy(error) && payload.get("success") != Some(&Value::Bool(false)) {
        return String::new();
    }
    failure_suffix(error, "FAILED")
}

/// `_result_failure_suffix`: a refused/failed call carries its outcome into the stub.
pub(super) fn result_failure_suffix(content: &str) -> String {
    payload_failure_suffix(&json_dict(content))
}

/// Upstream `_summarize_refused_tool_result`: a call an approval or write guard refused.
fn refused_summary(tool_name: &str, args: &Map<String, Value>, content: &str) -> Option<String> {
    let payload = json_dict(content);
    let status = payload.get("status").and_then(Value::as_str);
    let mut error = match payload.get("error") {
        Some(Value::String(text)) => text.clone(),
        _ => String::new(),
    };
    if error.is_empty() && content.trim_start().starts_with("BLOCKED") {
        error = content.trim().to_owned();
    }
    let outcome = if status == Some("pending_approval") {
        "awaiting the user's approval, not run".to_owned()
    } else if !error.is_empty()
        && (status == Some("blocked") || error.trim_start().starts_with("BLOCKED"))
    {
        let mut outcome = "BLOCKED, not run".to_owned();
        if error.contains("NOT consented") {
            outcome.push_str(
                "; the user did NOT consent, do not retry or reach the same outcome another way",
            );
        }
        outcome
    } else {
        return None;
    };
    let mut target = str_arg(args, "command");
    if target.is_empty() {
        target = str_arg(args, "path");
    }
    let target = if target.is_empty() {
        String::new()
    } else if target.chars().count() <= 60 {
        format!(" `{target}`")
    } else {
        format!(" `{}...`", take_chars(&target, 57))
    };
    Some(take_chars(
        &format!("[{tool_name}]{target} {outcome}"),
        PRUNE_MIN_CHARS - 1,
    ))
}

/// Upstream `tool_output_text`: the text a terminal result shows the model.
fn tool_output_text(tool_name: &str, content: &str) -> String {
    if !matches!(tool_name, "terminal" | "execute_code") || !content.trim_start().starts_with('{') {
        return content.to_owned();
    }
    let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(content) else {
        return content.to_owned();
    };
    let parts: Vec<&str> = ["output", "stdout", "result", "text"]
        .iter()
        .filter_map(|key| parsed.get(*key).and_then(Value::as_str))
        .collect();
    if parts.is_empty() {
        content.to_owned()
    } else {
        parts.join("\n")
    }
}

fn exit_code_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""exit_code"\s*:\s*(-?\d+)"#).expect("exit code pattern"))
}

fn total_count_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""total_count"\s*:\s*(\d+)"#).expect("total count pattern"))
}

fn terminal_stub(args: &Map<String, Value>, content: &str, mut line_count: usize) -> String {
    let command = py_splitlines(&str_arg(args, "command")).join(" ");
    let command = if command.chars().count() <= 80 {
        command
    } else {
        format!("{}...", take_chars(&command, 77))
    };
    let exit_code = exit_code_regex()
        .captures(content)
        .map_or("?".to_owned(), |captures| captures[1].to_owned());
    let output = json_dict(content)
        .get("output")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let lines: Vec<&str> = output.as_deref().map(py_splitlines).unwrap_or_default();
    if output.is_some() {
        line_count = lines.len();
    }
    let mut stub = format!(
        "[terminal] ran `{command}` -> exit {exit_code}, {line_count} {} output",
        if line_count == 1 { "line" } else { "lines" }
    );
    let last = lines
        .iter()
        .rev()
        .map(|line| line.trim())
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let used = stub.chars().count() + " | last: ".len();
    let room = 120usize.min((PRUNE_MIN_CHARS - 1).saturating_sub(used));
    if exit_code != "?" && exit_code != "0" && !last.is_empty() && room >= 20 {
        stub.push_str(" | last: ");
        stub.push_str(&take_chars(last, room));
    }
    stub
}

/// Upstream `PatchShape` read from the call arguments; `None` when they fit neither shape.
fn patch_shape(args: &Map<String, Value>) -> Option<&'static str> {
    let v4a = matches!(args.get("patch"), Some(Value::String(body)) if !body.trim().is_empty());
    let replace = py_truthy(args.get("path")) || py_truthy(args.get("old_string"));
    if v4a != replace {
        return Some(if v4a { "patch" } else { "replace" });
    }
    if !v4a {
        return None;
    }
    match args.get("mode") {
        Some(Value::String(mode)) if mode == "replace" => Some("replace"),
        Some(Value::String(mode)) if mode == "patch" => Some("patch"),
        _ => None,
    }
}

fn process_stub(args: &Map<String, Value>, content: &str) -> String {
    let mut stub = format!(
        "[process] {} session={}",
        arg_or(args, "action", "?"),
        arg_or(args, "session_id", "?")
    );
    let payload = json_dict(content);
    let mut suffix = payload_failure_suffix(&payload);
    if suffix.is_empty()
        && let Some(exit_code) = payload.get("exit_code").and_then(Value::as_i64)
        && exit_code != 0
        && payload.get("completion_reason").and_then(Value::as_str) != Some("killed")
    {
        suffix = failure_suffix(
            Some(&Value::String(format!("exit code {exit_code}"))),
            "FAILED",
        );
    }
    stub.push_str(&suffix);
    stub
}

/// The generic `[{name}]{args} ({n} chars result)` stub. `None` when the arguments cannot be
/// rendered in Python order.
fn generic_stub(
    name: &str,
    args: &Map<String, Value>,
    content: &str,
    content_len: usize,
) -> Option<String> {
    let mut rendered = String::new();
    if args.len() > 1 {
        return None;
    }
    if let Some((key, value)) = args.iter().next() {
        if matches!(value, Value::Array(_) | Value::Object(_)) {
            return None;
        }
        let preview = take_chars(&py_splitlines(&py_str(value)).join(" "), 40);
        rendered = format!(" {key}={preview}");
        if rendered.chars().count() >= 120 {
            rendered = take_chars(&rendered, 120);
        }
    }
    Some(format!(
        "[{name}]{rendered} ({} chars result){}",
        thousands(content_len),
        result_failure_suffix(content)
    ))
}

pub(super) const SKILL_PRUNED_MARKER_PREFIX: &str = "[SKILL_PRUNED:";

/// `_skill_pruned_marker`: the canonical ghost-skill marker.
pub(super) fn skill_pruned_marker(skill_name: &str) -> String {
    format!(
        "{SKILL_PRUNED_MARKER_PREFIX} content lost in compression; reload with skill_view(name='{skill_name}')]"
    )
}

/// `_is_summary_stub`: an existing one-line prune summary or lean-tail demotion stub.
pub(super) fn is_summary_stub(content: &str) -> bool {
    let content = super::lean::without_skill_safety_rule(content);
    let content = content.as_str();
    (content.starts_with('[')
        && (content.contains(" chars)") || content.contains(" chars result)"))
        && content.chars().count() < 400)
        || super::lean::is_demoted_stub(content)
}

/// `_skill_view_failed`: a `skill_view` that loaded nothing.
fn skill_view_failed(content: &str) -> bool {
    !result_failure_suffix(content).is_empty()
        || (content.starts_with("[skill_view] ")
            && content
                .split(" (")
                .next()
                .is_some_and(|head| head.contains(" FAILED")))
}

/// Python `json.dumps(..., ensure_ascii=False)` for strings, arrays and objects.
fn python_json_dumps(value: &Value) -> String {
    match value {
        Value::String(text) => {
            let mut out = String::with_capacity(text.len() + 2);
            out.push('"');
            for c in text.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\u{8}' => out.push_str("\\b"),
                    '\u{c}' => out.push_str("\\f"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => {
                        out.push_str(&format!("\\u{:04x}", c as u32));
                    }
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(python_json_dumps).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(key, item)| {
                    format!(
                        "{}: {}",
                        python_json_dumps(&Value::String(key.clone())),
                        python_json_dumps(item)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        Value::Null => "null".to_owned(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        Value::Number(number) => number.to_string(),
    }
}

const CLARIFY_NON_RESPONSE_PREFIXES: [&str; 4] = [
    "The user did not provide a response",
    "[user did not respond",
    "[clarify prompt could not be delivered",
    "[oneshot mode:",
];
const CLARIFY_NON_RESPONSE_TEXTS: [&str; 1] =
    ["The user cancelled. Use your best judgement to proceed."];

fn clarify_headless_notice() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let quoted = r#"(?:'[^'\\]*(?:\\.[^'\\]*)*'|"[^"\\]*(?:\\.[^"\\]*)*")"#;
        Regex::new(&format!(
            r#"^(?s:\[(?:oneshot mode: no user available\. |single-query mode: no user available to answer {quoted}\. )(?:Make the most reasonable assumption you can and continue\.|Pick the best (?:option|subset) from \[{quoted}(?:,\s*{quoted})*\] using your own judgment and continue\.)\])$"#
        ))
        .expect("clarify headless notice pattern")
    })
}

fn is_clarify_non_response(item: &Value) -> bool {
    let Value::String(text) = item else {
        return false;
    };
    let text = text.trim_matches(is_py_space);
    CLARIFY_NON_RESPONSE_TEXTS.contains(&text)
        || CLARIFY_NON_RESPONSE_PREFIXES
            .iter()
            .any(|prefix| text.starts_with(prefix))
        || clarify_headless_notice().is_match(text)
}

fn filter_legacy_clarify_answers(values: &[Value]) -> Vec<Value> {
    let mut answers = Vec::new();
    let mut index = 0usize;
    while index < values.len() {
        if let Value::String(item) = &values[index] {
            let stripped = item.trim_matches(is_py_space);
            if stripped.starts_with("[oneshot mode: no user available.")
                || stripped.starts_with("[single-query mode: no user available to answer ")
            {
                let mut text = String::new();
                let mut notice_end = None;
                for (end, value) in values.iter().enumerate().skip(index) {
                    let Value::String(part) = value else {
                        break;
                    };
                    if end > index {
                        text.push(',');
                    }
                    text.push_str(part.trim_matches(is_py_space));
                    if clarify_headless_notice().is_match(&text) {
                        notice_end = Some(end);
                        break;
                    }
                }
                if let Some(end) = notice_end {
                    index = end + 1;
                    continue;
                }
            }
        }
        if !is_clarify_non_response(&values[index]) {
            answers.push(values[index].clone());
        }
        index += 1;
    }
    answers
}

fn sum_clarify(content: &str) -> String {
    let response_prefix = "[clarify] user responded: ";
    let max_summary_chars = PRUNE_MIN_CHARS - 1;
    let payload = json_dict(content);
    let responses: Vec<Value> = match payload.get("responses") {
        Some(Value::Array(items)) => items.clone(),
        _ if payload.contains_key("user_response") => {
            vec![Value::Object(payload.clone())]
        }
        _ => Vec::new(),
    };
    let mut answers: Vec<Value> = Vec::new();
    for entry in &responses {
        let Value::Object(entry) = entry else {
            continue;
        };
        let answered = entry.get("status").and_then(Value::as_str) == Some("answered");
        let legacy = !entry.contains_key("status") && entry.contains_key("user_response");
        if !(answered || legacy) {
            continue;
        }
        let value = entry.get("user_response").cloned().unwrap_or(Value::Null);
        let mut values = match value {
            Value::Array(items) => items,
            other => vec![other],
        };
        if legacy {
            values = filter_legacy_clarify_answers(&values);
        }
        answers.extend(values);
    }
    let answers: Vec<String> = answers
        .into_iter()
        .filter_map(|answer| match answer {
            Value::String(text) if !text.is_empty() => Some(text),
            _ => None,
        })
        .collect();
    if answers.is_empty() {
        return "[clarify] asked user a question".to_owned();
    }
    let serialized = if answers.len() == 1 {
        python_json_dumps(&Value::String(answers[0].clone()))
    } else {
        python_json_dumps(&Value::Array(
            answers.into_iter().map(Value::String).collect::<Vec<_>>(),
        ))
    };
    elide(&format!("{response_prefix}{serialized}"), max_summary_chars)
}

fn sum_browser(name: &str, args: &Map<String, Value>, content_len: usize, content: &str) -> String {
    let url = args.get("url");
    let reference = args.get("ref");
    let detail = match url {
        Some(value) if py_truthy(Some(value)) => format!(" {}", py_str(value)),
        _ => match reference {
            Some(value) if py_truthy(Some(value)) => format!(" ref={}", py_str(value)),
            _ => String::new(),
        },
    };
    format!(
        "[{name}]{detail} ({content_len} chars){}",
        result_failure_suffix(content)
    )
}

fn sum_web_extract(args: &Map<String, Value>, content_len: usize, content: &str) -> String {
    let urls = args.get("urls");
    let mut first = "?".to_owned();
    if let Some(Value::Array(items)) = urls
        && !items.is_empty()
    {
        first = match &items[0] {
            Value::String(url) => url.clone(),
            Value::Object(map) => map
                .get("url")
                .filter(|value| py_truthy(Some(value)))
                .or_else(|| map.get("href").filter(|value| py_truthy(Some(value))))
                .map_or_else(|| "?".to_owned(), py_str),
            _ => "?".to_owned(),
        };
        if items.len() > 1 {
            first.push_str(&format!(" (+{} more)", items.len() - 1));
        }
    }
    format!(
        "[web_extract] {first} ({content_len} chars){}",
        result_failure_suffix(content)
    )
}

fn delegate_stub(args: &Map<String, Value>, content_len: usize, content: &str) -> String {
    let tasks = args.get("tasks");
    let batch_items = match tasks {
        Some(Value::Array(items)) if !items.is_empty() => Some(items),
        _ => None,
    };
    let empty = Map::new();
    let first = if let Some(items) = batch_items {
        items.first().and_then(Value::as_object).unwrap_or(&empty)
    } else {
        args
    };
    let goal = py_splitlines(&str_arg(first, "goal")).join(" ");
    let goal = if goal.chars().count() <= 60 {
        goal
    } else {
        format!("{}...", take_chars(&goal, 57))
    };
    let detail = match batch_items {
        Some(items) => format!("{} tasks, first: '{goal}'", items.len()),
        None => format!("'{goal}'"),
    };
    format!(
        "[delegate_task] {detail} ({content_len} chars result){}",
        result_failure_suffix(content)
    )
}

/// One-line summary of an old tool result, or `None` when a generic call's arguments cannot be
/// rendered in Python order.
pub(super) fn summarize_tool_result(
    name: &str,
    arguments: Option<&Value>,
    content: &str,
) -> Option<String> {
    let empty = Map::new();
    let args = match arguments {
        Some(Value::Object(map)) => map,
        _ => &empty,
    };
    if let Some(refused) = refused_summary(name, args, content) {
        return Some(refused);
    }
    let content_len = content.chars().count();
    let output_text = tool_output_text(name, content);
    let line_count = if output_text.trim().is_empty() {
        0
    } else {
        output_text.matches('\n').count() + 1
    };
    let failed = || result_failure_suffix(content);
    Some(match name {
        "terminal" => terminal_stub(args, content, line_count),
        "read_file" => format!(
            "[read_file] read {} from line {} ({} chars){}",
            arg_or(args, "path", "?"),
            arg_or(args, "offset", "1"),
            thousands(content_len),
            failed()
        ),
        "write_file" => {
            let failure = failed();
            if !failure.is_empty() {
                format!("[write_file] {}{failure}", arg_or(args, "path", "?"))
            } else {
                let lines = if py_truthy(args.get("content")) {
                    (str_arg(args, "content").matches('\n').count() + 1).to_string()
                } else {
                    "?".to_owned()
                };
                format!(
                    "[write_file] wrote to {} ({lines} lines)",
                    arg_or(args, "path", "?")
                )
            }
        }
        "search_files" => {
            let count = total_count_regex()
                .captures(content)
                .map_or("?".to_owned(), |captures| captures[1].to_owned());
            format!(
                "[search_files] {} search for '{}' in {} -> {count} matches",
                arg_or(args, "target", "content"),
                arg_or(args, "pattern", "?"),
                arg_or(args, "path", ".")
            )
        }
        "patch" => format!(
            "[patch] {} in {} ({} chars result){}",
            patch_shape(args).unwrap_or("replace"),
            arg_or(args, "path", "?"),
            thousands(content_len),
            failed()
        ),
        "browser_navigate" | "browser_click" | "browser_snapshot" | "browser_type"
        | "browser_scroll" | "browser_vision" => sum_browser(name, args, content_len, content),
        "web_search" => format!(
            "[web_search] query='{}' ({} chars result){}",
            arg_or(args, "query", "?"),
            thousands(content_len),
            failed()
        ),
        "web_extract" => sum_web_extract(args, content_len, content),
        "delegate_task" => delegate_stub(args, content_len, content),
        "execute_code" => {
            let code = str_arg(args, "code");
            let chars: Vec<char> = code.chars().collect();
            let head: String = chars.iter().take(60).collect();
            let preview = head.replace('\n', " ");
            let preview = if chars.len() > 60 {
                format!("{preview}...")
            } else {
                preview
            };
            format!("[execute_code] `{preview}` ({line_count} lines output)")
        }
        "skill_view" => {
            let raw = args.get("name");
            let skill = raw.map_or_else(|| "?".to_owned(), py_str);
            let failure = failed();
            let failed_text = if !failure.is_empty() {
                failure
            } else if skill_view_failed(content) {
                " FAILED".to_owned()
            } else {
                String::new()
            };
            let question = match raw {
                None => true,
                Some(Value::String(name)) => name == "?",
                Some(_) => false,
            };
            let keep = if is_summary_stub(content) {
                content.contains(SKILL_PRUNED_MARKER_PREFIX)
            } else {
                failed_text.is_empty()
            };
            let marker = if !question && keep {
                format!(" {}", skill_pruned_marker(&skill))
            } else {
                String::new()
            };
            format!(
                "[skill_view] name={skill}{failed_text} ({} chars){marker}",
                thousands(content_len)
            )
        }
        "skills_list" => {
            let category = str_arg(args, "category");
            let scope = if category.is_empty() {
                String::new()
            } else {
                format!(" category={category}")
            };
            let payload = json_dict(content);
            let listed = match payload.get("count") {
                Some(Value::Bool(flag)) => {
                    format!(" {} skills", if *flag { "True" } else { "False" })
                }
                Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {
                    format!(" {number} skills")
                }
                _ => String::new(),
            };
            format!(
                "[skills_list]{scope}{listed}{} ({} chars)",
                failed(),
                thousands(content_len)
            )
        }
        "skill_manage" => {
            let mut summary;
            if let Some(Value::Array(ops)) = args.get("operations")
                && !ops.is_empty()
            {
                let mut rendered = Vec::new();
                for op in ops {
                    if let Value::Object(op) = op {
                        let action = str_arg_or(op, "action", "?");
                        let name = str_arg_or(op, "name", "?");
                        rendered.push(format!("{action} {name}"));
                    }
                }
                summary = format!(
                    "[skill_manage] {}",
                    rendered
                        .iter()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("; ")
                );
                if ops.len() > 3 {
                    summary.push_str(&format!(" (+{} more)", ops.len() - 3));
                }
            } else {
                summary = format!(
                    "[skill_manage] {} {}",
                    str_arg_or(args, "action", "?"),
                    str_arg_or(args, "name", "?")
                );
            }
            format!("{summary}{} ({} chars)", failed(), thousands(content_len))
        }
        "vision_analyze" => format!(
            "[vision_analyze] '{}' ({} chars){}",
            take_chars(&str_arg(args, "question"), 50),
            thousands(content_len),
            failed()
        ),
        "memory" => format!(
            "[memory] {} on {}{}",
            arg_or(args, "action", "?"),
            arg_or(args, "target", "?"),
            failed()
        ),
        "todo_list" => "[todo] updated task list".to_owned(),
        "clarify" => sum_clarify(content),
        "text_to_speech" => format!(
            "[text_to_speech] generated audio ({} chars){}",
            thousands(content_len),
            failed()
        ),
        "cronjob_manage" => {
            let action = args.get("action").map_or_else(|| "?".to_owned(), py_str);
            let payload = json_dict(content);
            let mut suffix = payload_failure_suffix(&payload);
            if suffix.is_empty() {
                let job = payload.get("job").and_then(Value::as_object);
                let error = job.and_then(|job| job.get("execution_error"));
                let skipped = job.and_then(|job| job.get("execution_skipped"));
                let success_false =
                    job.and_then(|job| job.get("execution_success")) == Some(&Value::Bool(false));
                let error_present = error.is_some_and(|value| !value.is_null());
                let skipped_absent = skipped.is_none_or(Value::is_null);
                if error_present || (skipped_absent && success_false) {
                    suffix = failure_suffix(error, "FAILED");
                } else if let Some(skipped) = skipped.filter(|value| !value.is_null()) {
                    suffix = failure_suffix(Some(skipped), "SKIPPED");
                }
            }
            format!("[cronjob] {action}{suffix}")
        }
        "process_manage" => process_stub(args, content),
        _ => return generic_stub(name, args, content, content_len),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(name: &str, args: Value, content: &str) -> String {
        summarize_tool_result(name, Some(&args), content).expect("summary")
    }

    #[test]
    fn read_file_names_path_offset_and_size() {
        let body = "x".repeat(2_345);
        assert_eq!(
            run(
                "read_file",
                json!({"path": "src/a.rs", "offset": 40}),
                &body
            ),
            "[read_file] read src/a.rs from line 40 (2,345 chars)"
        );
        assert_eq!(
            run("read_file", json!({"path": "src/a.rs"}), &body),
            "[read_file] read src/a.rs from line 1 (2,345 chars)"
        );
        let failed = json!({"error": "File not found:\n  nope.txt"}).to_string();
        assert_eq!(
            run("read_file", json!({}), &failed),
            format!(
                "[read_file] read ? from line 1 ({} chars) FAILED: File not found: nope.txt",
                failed.len()
            )
        );
    }

    #[test]
    fn search_files_reports_total_count() {
        let body = format!(
            "{{\"total_count\": 12, \"matches\": \"{}\"}}",
            "m".repeat(300)
        );
        assert_eq!(
            run(
                "search_files",
                json!({"pattern": "todo", "target": "files", "path": "src"}),
                &body
            ),
            "[search_files] files search for 'todo' in src -> 12 matches"
        );
        assert_eq!(
            run("search_files", json!({"pattern": "x"}), "no count here"),
            "[search_files] content search for 'x' in . -> ? matches"
        );
    }

    #[test]
    fn write_file_counts_lines_or_reports_failure() {
        assert_eq!(
            run(
                "write_file",
                json!({"path": "a.txt", "content": "one\ntwo\nthree"}),
                "{\"bytes_written\": 13}"
            ),
            "[write_file] wrote to a.txt (3 lines)"
        );
        assert_eq!(
            run("write_file", json!({"path": "a.txt", "content": ""}), "ok"),
            "[write_file] wrote to a.txt (? lines)"
        );
        assert_eq!(
            run(
                "write_file",
                json!({"path": "a.txt", "content": "x"}),
                &json!({"error": "stale write", "success": false}).to_string()
            ),
            "[write_file] a.txt FAILED: stale write"
        );
    }

    #[test]
    fn patch_names_shape_path_and_failure() {
        assert_eq!(
            run(
                "patch",
                json!({"path": "a.rs", "old_string": "a", "new_string": "b"}),
                &"d".repeat(1_000)
            ),
            "[patch] replace in a.rs (1,000 chars result)"
        );
        assert_eq!(
            run(
                "patch",
                json!({"patch": "*** Begin Patch\n*** End Patch"}),
                &"d".repeat(10)
            ),
            "[patch] patch in ? (10 chars result)"
        );
        assert_eq!(
            run(
                "patch",
                json!({"path": "a.rs", "old_string": "a", "new_string": "b"}),
                &json!({"success": false, "error": "no match"}).to_string()
            ),
            format!(
                "[patch] replace in a.rs ({} chars result) FAILED: no match",
                json!({"success": false, "error": "no match"})
                    .to_string()
                    .len()
            )
        );
        // Both shapes without a mode fit neither: upstream reports `replace`.
        assert_eq!(
            run("patch", json!({"path": "a", "patch": "p"}), "x"),
            "[patch] replace in a (1 chars result)"
        );
        assert_eq!(
            run(
                "patch",
                json!({"path": "a", "patch": "p", "mode": "patch"}),
                "x"
            ),
            "[patch] patch in a (1 chars result)"
        );
    }

    #[test]
    fn terminal_counts_output_lines_and_keeps_failure_tail() {
        let output = (1..=500)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let ok = json!({"output": output, "exit_code": 0}).to_string();
        assert_eq!(
            run("terminal", json!({"command": "cargo test"}), &ok),
            "[terminal] ran `cargo test` -> exit 0, 500 lines output"
        );
        let failed =
            json!({"output": format!("{output}\n  error: boom  \n\n"), "exit_code": 2}).to_string();
        assert_eq!(
            run("terminal", json!({"command": "make\n  all"}), &failed),
            "[terminal] ran `make   all` -> exit 2, 502 lines output | last: error: boom"
        );
        let long = "c".repeat(100);
        let stub = run(
            "terminal",
            json!({"command": long}),
            &json!({"output": "x\n", "exit_code": 1}).to_string(),
        );
        assert_eq!(
            stub,
            format!(
                "[terminal] ran `{}...` -> exit 1, 1 line output | last: x",
                "c".repeat(77)
            )
        );
        assert_eq!(
            run("terminal", json!({"command": "ls"}), "not json"),
            "[terminal] ran `ls` -> exit ?, 1 line output"
        );
    }

    #[test]
    fn terminal_last_line_is_bounded_below_the_prune_floor() {
        let last = "e".repeat(300);
        let stub = run(
            "terminal",
            json!({"command": "run"}),
            &json!({"output": format!("a\n{last}"), "exit_code": 1}).to_string(),
        );
        assert!(stub.chars().count() < PRUNE_MIN_CHARS);
        assert!(stub.ends_with(&"e".repeat(120)));
    }

    #[test]
    fn process_manage_marks_failed_exit_but_not_kill_or_running() {
        let finished = json!({"status": "exited", "exit_code": 3}).to_string();
        assert_eq!(
            run(
                "process_manage",
                json!({"action": "poll", "session_id": "p1"}),
                &finished
            ),
            "[process] poll session=p1 FAILED: exit code 3"
        );
        let killed = json!({"exit_code": 137, "completion_reason": "killed"}).to_string();
        assert_eq!(
            run(
                "process_manage",
                json!({"action": "kill", "session_id": "p1"}),
                &killed
            ),
            "[process] kill session=p1"
        );
        let running = json!({"status": "running"}).to_string();
        assert_eq!(
            run("process_manage", json!({"action": "poll"}), &running),
            "[process] poll session=?"
        );
        let errored = json!({"error": "no such process"}).to_string();
        assert_eq!(
            run(
                "process_manage",
                json!({"action": "log", "session_id": "p9"}),
                &errored
            ),
            "[process] log session=p9 FAILED: no such process"
        );
    }

    #[test]
    fn memory_and_todo_stubs() {
        assert_eq!(
            run(
                "memory",
                json!({"action": "add", "target": "user"}),
                "{\"success\": true}"
            ),
            "[memory] add on user"
        );
        assert_eq!(
            run(
                "memory",
                json!({"target": "memory"}),
                &json!({"success": false, "error": "full"}).to_string()
            ),
            "[memory] ? on memory FAILED: full"
        );
        assert_eq!(
            run("todo_list", json!({"todos": []}), &"t".repeat(500)),
            "[todo] updated task list"
        );
    }

    #[test]
    fn refused_calls_keep_the_do_not_retry_instruction() {
        let blocked =
            json!({"status": "blocked", "error": "BLOCKED: the user NOT consented"}).to_string();
        assert_eq!(
            run("terminal", json!({"command": "rm -rf /"}), &blocked),
            "[terminal] `rm -rf /` BLOCKED, not run; the user did NOT consent, do not retry or reach the same outcome another way"
        );
        let pending = json!({"status": "pending_approval"}).to_string();
        assert_eq!(
            run("write_file", json!({"path": "a.txt"}), &pending),
            "[write_file] `a.txt` awaiting the user's approval, not run"
        );
        assert_eq!(
            run("terminal", json!({"command": "ls"}), "BLOCKED: policy"),
            "[terminal] `ls` BLOCKED, not run"
        );
    }

    #[test]
    fn generic_stub_matches_upstream_and_skips_unorderable_calls() {
        assert_eq!(
            run("lookup", json!({"query": "q"}), &"x".repeat(1_200)),
            "[lookup] query=q (1,200 chars result)"
        );
        assert_eq!(
            run(
                "lookup",
                json!({"query": format!("{}\nsecond", "a".repeat(60))}),
                &"x".repeat(300)
            ),
            format!("[lookup] query={} (300 chars result)", "a".repeat(40))
        );
        assert_eq!(
            run(
                "lookup",
                json!({"q": "e"}),
                &json!({"error": "denied"}).to_string()
            ),
            format!(
                "[lookup] q=e ({} chars result) FAILED: denied",
                json!({"error": "denied"}).to_string().len()
            )
        );
        assert_eq!(
            summarize_tool_result("lookup", Some(&json!({"a": 1, "b": 2})), "x"),
            None
        );
        assert_eq!(
            run("web_search", json!({}), "x"),
            "[web_search] query='?' (1 chars result)"
        );
    }
    #[test]
    fn browser_web_and_vision_stubs_match_upstream() {
        assert_eq!(
            run(
                "browser_navigate",
                json!({"url": "https://example.com/a"}),
                &"x".repeat(500)
            ),
            "[browser_navigate] https://example.com/a (500 chars)"
        );
        assert_eq!(
            run("browser_click", json!({"ref": "e1"}), &"x".repeat(500)),
            "[browser_click] ref=e1 (500 chars)"
        );
        assert_eq!(
            run(
                "browser_snapshot",
                json!({}),
                &json!({"error": "page closed"}).to_string()
            ),
            format!(
                "[browser_snapshot] ({} chars) FAILED: page closed",
                json!({"error": "page closed"}).to_string().len()
            )
        );
        assert_eq!(
            run(
                "web_search",
                json!({"query": "hermes"}),
                &json!({"error": "rate limited"}).to_string()
            ),
            format!(
                "[web_search] query='hermes' ({} chars result) FAILED: rate limited",
                json!({"error": "rate limited"}).to_string().len()
            )
        );
        assert_eq!(
            run(
                "web_search",
                json!({"query": "hermes"}),
                &json!({"results": [{"title": "hit"}]}).to_string()
            ),
            format!(
                "[web_search] query='hermes' ({} chars result)",
                json!({"results": [{"title": "hit"}]}).to_string().len()
            )
        );
        assert_eq!(
            run(
                "web_extract",
                json!({"urls": [{"url": "https://example.com/a", "title": "A"}]}),
                &"x".repeat(500)
            ),
            "[web_extract] https://example.com/a (500 chars)"
        );
        assert_eq!(
            run(
                "web_extract",
                json!({"urls": [{"href": "https://example.com/h"}, {"url": "https://example.com/b"}]}),
                &"x".repeat(500)
            ),
            "[web_extract] https://example.com/h (+1 more) (500 chars)"
        );
        assert_eq!(
            run(
                "vision_analyze",
                json!({"question": "What is in the ".to_owned() + &"q".repeat(70)}),
                &"x".repeat(500)
            ),
            format!(
                "[vision_analyze] '{}' (500 chars)",
                "What is in the ".to_owned() + &"q".repeat(35)
            )
        );
        assert_eq!(
            run("text_to_speech", json!({}), &"a".repeat(31)),
            "[text_to_speech] generated audio (31 chars)"
        );
        assert_eq!(
            run(
                "text_to_speech",
                json!({}),
                &json!({"error": "no voice available"}).to_string()
            ),
            format!(
                "[text_to_speech] generated audio ({} chars) FAILED: no voice available",
                json!({"error": "no voice available"}).to_string().len()
            )
        );
    }

    #[test]
    fn delegate_and_execute_code_stubs_match_upstream() {
        assert_eq!(
            run(
                "delegate_task",
                json!({"goal": "ship it"}),
                &json!({"error": "Unknown action"}).to_string()
            ),
            format!(
                "[delegate_task] 'ship it' ({} chars result) FAILED: Unknown action",
                json!({"error": "Unknown action"}).to_string().len()
            )
        );
        assert_eq!(
            run(
                "delegate_task",
                json!({"tasks": [{"goal": "one\nline"}, {"goal": "two"}]}),
                &"z".repeat(500)
            ),
            "[delegate_task] 2 tasks, first: 'one line' (500 chars result)"
        );
        let output = (0..40)
            .map(|index| format!("row {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let content = json!({"output": output, "exit_code": 0}).to_string();
        assert_eq!(
            run("execute_code", json!({"code": "print(1)"}), &content),
            "[execute_code] `print(1)` (40 lines output)"
        );
        let long_code = format!("{}\nsecond line", "a".repeat(70));
        assert_eq!(
            run("execute_code", json!({"code": long_code}), &content),
            format!("[execute_code] `{}...` (40 lines output)", "a".repeat(60))
        );
        assert_eq!(
            run("execute_code", json!({"code": "x = 1"}), "plain not json"),
            "[execute_code] `x = 1` (1 lines output)"
        );
    }

    #[test]
    fn skill_tool_stubs_match_upstream_and_mark_pruned_bodies() {
        let marker = skill_pruned_marker("docker-management");
        assert_eq!(
            run(
                "skill_view",
                json!({"name": "docker-management"}),
                &"x".repeat(6_000)
            ),
            format!("[skill_view] name=docker-management (6,000 chars) {marker}")
        );
        let failed = json!({"success": false, "error": "Skill 'nope' not found."}).to_string();
        let failed_stub = run("skill_view", json!({"name": "nope"}), &failed);
        assert!(failed_stub.contains(" FAILED: Skill 'nope' not found."));
        assert!(!failed_stub.contains(SKILL_PRUNED_MARKER_PREFIX));
        // Re-summarizing a marker stub keeps the marker.
        let stub = format!(
            "[skill_view] name=pdf (48,201 chars) {}",
            skill_pruned_marker("pdf")
        );
        let again = run("skill_view", json!({"name": "pdf"}), &stub);
        assert!(again.contains(&skill_pruned_marker("pdf")));

        let args = json!({"operations": [
            {"action": "create", "name": "orca-ade"},
            {"action": "patch", "name": "llama-server"}
        ]});
        let error = "operations[0] (create on 'orca-ade') failed: content is required for 'create'\n— batch rolled back.";
        let failed_payload = json!({"success": false, "error": error}).to_string();
        let ok_payload = json!({"success": true, "operations_applied": 1}).to_string();
        let failed_summary = run("skill_manage", args.clone(), &failed_payload);
        let ok_summary = run("skill_manage", args, &ok_payload);
        for summary in [&failed_summary, &ok_summary] {
            assert!(summary.starts_with("[skill_manage] create orca-ade; patch llama-server"));
            assert!(!summary.contains("name=?") && !summary.contains('\n'));
        }
        assert!(failed_summary.contains("FAILED: operations[0] (create on 'orca-ade') failed"));
        assert!(!ok_summary.contains("FAILED"));
        assert_eq!(
            run(
                "skill_manage",
                json!({"action": "create", "name": "orca-ade"}),
                &ok_payload
            ),
            format!(
                "[skill_manage] create orca-ade ({} chars)",
                ok_payload.len()
            )
        );
        assert_eq!(
            run(
                "skills_list",
                json!({"category": "devops"}),
                &json!({"success": true, "skills": [{}, {}], "count": 2}).to_string()
            ),
            format!(
                "[skills_list] category=devops 2 skills ({} chars)",
                json!({"success": true, "skills": [{}, {}], "count": 2})
                    .to_string()
                    .len()
            )
        );
        let failed_list = run(
            "skills_list",
            json!({}),
            &json!({"success": false, "error": "skills dir unreadable"}).to_string(),
        );
        assert!(failed_list.starts_with("[skills_list] FAILED: skills dir unreadable"));
    }

    #[test]
    fn cronjob_stub_reports_run_failures_and_skips_without_old_job_errors() {
        assert_eq!(
            run(
                "cronjob_manage",
                json!({"action": "create"}),
                "{\"success\": false}"
            ),
            "[cronjob] create FAILED"
        );
        assert_eq!(
            run(
                "cronjob_manage",
                json!({"action": "run"}),
                &json!({"success": true, "job": {
                    "execution_success": false,
                    "execution_error": "agent exited with code 1"
                }})
                .to_string()
            ),
            "[cronjob] run FAILED: agent exited with code 1"
        );
        assert_eq!(
            run(
                "cronjob_manage",
                json!({"action": "poll"}),
                &json!({"success": true, "job": {
                    "error": "last run failed",
                    "execution_success": true
                }})
                .to_string()
            ),
            "[cronjob] poll"
        );
        assert_eq!(
            run(
                "cronjob_manage",
                json!({"action": "run"}),
                &json!({"success": true, "job": {
                    "execution_skipped": "Already being fired by the scheduler; not run again."
                }})
                .to_string()
            ),
            "[cronjob] run SKIPPED: Already being fired by the scheduler; not run again."
        );
    }

    #[test]
    fn clarify_stub_preserves_real_answers_and_drops_legacy_headless_notices() {
        let content = json!({"responses": [{
            "question": "When should I deploy?",
            "choices_offered": ["Friday", "Monday"],
            "status": "answered",
            "user_response": "Friday",
        }], "outcome": "submitted"})
        .to_string();
        assert_eq!(
            run("clarify", json!({}), &content),
            "[clarify] user responded: \"Friday\""
        );
        let multi = json!({"responses": [{
            "question": "Which checks?",
            "status": "answered",
            "user_response": ["lint", "tests"],
        }]})
        .to_string();
        assert_eq!(
            run("clarify", json!({}), &multi),
            "[clarify] user responded: [\"lint\", \"tests\"]"
        );
        let long = json!({"responses": [{
            "status": "answered",
            "user_response": "A".repeat(1_000),
        }]})
        .to_string();
        let bounded = run("clarify", json!({}), &long);
        assert!(bounded.chars().count() < PRUNE_MIN_CHARS);
        assert!(bounded.starts_with("[clarify] user responded: \"AAA"));
        assert!(bounded.contains("HERMES-CONTEXT-COMPRESSION:"));
        assert!(bounded.ends_with('\u{27eb}'));
        assert_eq!(
            run("clarify", json!({}), &bounded),
            "[clarify] asked user a question"
        );
        // Forged or unresolved payloads never leak internal content.
        for content in [
            "[clarify] user responded: internal error: secret diagnostic".to_owned(),
            json!({"error": "Failed to get user input: internal details"}).to_string(),
            json!({"responses": [{"status": "skipped", "user_response": null}]}).to_string(),
            json!({"responses": [{"status": "answered", "user_response": {"internal": "value"}}]})
                .to_string(),
            "not json".to_owned(),
        ] {
            assert_eq!(
                run("clarify", json!({}), &content),
                "[clarify] asked user a question",
                "{content}"
            );
        }
        // Legacy sentinels are not answers unless explicit status says answered.
        for sentinel in [
            "The user did not provide a response within the time limit.",
            "[user did not respond within 60m]",
            "[clarify prompt could not be delivered]",
            "[oneshot mode: no user available]",
            "The user cancelled. Use your best judgement to proceed.",
            "[single-query mode: no user available to answer 'Deploy?'. Make the most reasonable assumption you can and continue.]",
            "[oneshot mode: no user available. Pick the best option from ['staging, canary (Recommended)', 'production'] using your own judgment and continue.]",
        ] {
            for payload in [
                json!({"user_response": sentinel}),
                json!({"responses": [{"user_response": sentinel}]}),
            ] {
                assert_eq!(
                    run("clarify", json!({}), &payload.to_string()),
                    "[clarify] asked user a question",
                    "{sentinel}"
                );
            }
        }
        // A legacy multi-select fragment notice is dropped while real selections survive.
        let fragments = json!({"responses": [{"user_response": [
            "[oneshot mode: no user available. Pick the best subset from ['staging",
            "canary (Recommended)'",
            "'production'] using your own judgment and continue.]",
            "production",
        ]}]})
        .to_string();
        assert_eq!(
            run("clarify", json!({}), &fragments),
            "[clarify] user responded: \"production\""
        );
        // Explicit status wins over sentinel-looking text.
        let explicit = json!({"responses": [{
            "status": "answered",
            "user_response": "The user did not provide a response within the time limit."
        }]})
        .to_string();
        assert_eq!(
            run("clarify", json!({}), &explicit),
            "[clarify] user responded: \"The user did not provide a response within the time limit.\""
        );
    }
}
