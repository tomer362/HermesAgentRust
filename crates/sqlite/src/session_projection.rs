//! Dashboard/API display projections over stored session message payloads.
//!
//! Mirrors the bounded read-side projections of the pinned upstream
//! `hermes_cli/web_routers/sessions.py` (`_project_for_display`): compaction handoff replacement,
//! scaffold hiding, steer/withheld prompt display, bridge tool labels, failed-turn/refusal typing,
//! and inline image stripping (`inline_images=false`). Stored payloads are never mutated.

use std::collections::HashMap;

use hermes_runtime::compaction::{SUMMARY_END_MARKER, SUMMARY_PREFIX};
use hermes_runtime::{STEER_MARKER_CLOSE, STEER_MARKER_OPEN};
use serde_json::{Map, Value, json};

pub const CONTENT_REFUSED_DISPLAY_KIND: &str = "content_refused";
pub const FAILED_TURN_DISPLAY_KIND: &str = "failed_turn";
pub const STEER_DISPLAY_KIND: &str = "steer";

const LEGACY_SUMMARY_PREFIX: &str = "[CONTEXT SUMMARY]:";
const HANDOFF_MARKER_PREFIX: &str = "[CONTEXT COMPACTION \u{2014} REFERENCE ONLY]";
const MERGED_PRIOR_CONTEXT_HEADER: &str =
    "[PRIOR CONTEXT \u{2014} for reference only; not a new message]";
const MERGED_SUMMARY_DELIMITER: &str = "[END OF PRIOR CONTEXT \u{2014} COMPACTION SUMMARY BELOW]";
const INFLIGHT_TASK_REPLAY_HEADER: &str = "[STILL IN PROGRESS — this is the active request, restated after the compaction boundary because it was not finished yet. Continue it; do not start over.]";
const INFLIGHT_TASK_RESTATEMENT: &str = "compaction_inflight_task_restatement";
const WITHHELD_PROMPT_KEY: &str = "withheld_prompt";
const STEER_FALLBACK_OPEN: &str = "[OUT-OF-BAND USER MESSAGE";
const STEER_FALLBACK_CLOSE: &str = "[/OUT-OF-BAND USER MESSAGE]";

const FAILED_TURN_NOTICE: &str =
    "Your request was not processed. Send it again if you still want me to carry it out.";
const PARTIAL_FAILED_TURN_NOTICE: &str = "This turn did not complete. Some actions may already have run; verify their effects before resending.";
const AUTOMATION_INTERRUPTED_NOTICE: &str = "An automated delivery was interrupted and was not run again. Some actions may already have run; verify their effects.";

const BRIDGE_TOOL_NAMES: [&str; 3] = ["tool_call", "tool_search", "tool_describe"];
const TEXT_PART_TYPES: [&str; 3] = ["text", "input_text", "output_text"];
const IMAGE_PART_TYPES: [&str; 4] = ["image_url", "input_image", "image", "image_ref"];
const AUDIO_PART_TYPES: [&str; 2] = ["input_audio", "audio"];

fn text_part_text(part: &Value) -> Option<&str> {
    match part {
        Value::String(text) => Some(text),
        Value::Object(object) => [
            "text",
            "content",
            "input_text",
            "output_text",
            "summary_text",
        ]
        .iter()
        .find_map(|key| object.get(*key).and_then(Value::as_str)),
        _ => None,
    }
}

fn part_type(part: &Value) -> String {
    part.get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Flatten a stored message content value into visible text, skipping non-text parts.
pub fn content_text(content: &Value) -> String {
    match content {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(text_part_text)
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(object) => text_part_text(&Value::Object(object.clone()))
            .unwrap_or_default()
            .to_owned(),
        other => other.to_string(),
    }
}

fn image_url(part: &Value) -> Option<&str> {
    let reference = part.get("image_url").or_else(|| part.get("url"))?;
    match reference {
        Value::String(url) => Some(url.as_str()),
        Value::Object(object) => object.get("url").and_then(Value::as_str),
        _ => None,
    }
}

/// Validate an image URL the same way the chat request multimodal validator does.
pub fn valid_image_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lowered = trimmed.to_ascii_lowercase();
    if lowered.starts_with("data:") {
        lowered.starts_with("data:image/") && trimmed.contains(',')
    } else {
        lowered.starts_with("http://") || lowered.starts_with("https://")
    }
}

fn dict_text(content: &Value, inline_images: bool) -> String {
    let kind = part_type(content);
    if TEXT_PART_TYPES.contains(&kind.as_str()) {
        return text_part_text(content).unwrap_or("").to_owned();
    }
    if IMAGE_PART_TYPES.contains(&kind.as_str()) || kind == "input_image" {
        if inline_images {
            if let Some(url) = image_url(content).filter(|url| valid_image_url(url)) {
                return url.to_owned();
            }
        }
        return "[image]".to_owned();
    }
    if AUDIO_PART_TYPES.contains(&kind.as_str()) {
        return "[audio]".to_owned();
    }
    if !kind.is_empty() {
        return format!("[{kind}]");
    }
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    "[structured content]".to_owned()
}

/// `_coerce_message_text`: render content (string, part list, or structured dict) as plain text.
pub fn coerce_content_text(content: &Value, inline_images: bool) -> String {
    match content {
        Value::Array(items) => {
            let mut out = String::new();
            for part in items {
                if let Some(text) = part.as_str() {
                    out.push_str(text);
                } else if part.is_object() {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        out.push_str(text);
                    } else if part.get("type").and_then(Value::as_str).is_some() {
                        let rendered = dict_text(part, inline_images);
                        if TEXT_PART_TYPES.contains(&part_type(part).as_str()) {
                            out.push_str(&rendered);
                        } else {
                            out.push('\n');
                            out.push_str(&rendered);
                        }
                    }
                }
            }
            out
        }
        Value::Object(_) => dict_text(content, inline_images),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn content_looks_like_summary(content: &Value) -> bool {
    let text = content_text(content);
    let trimmed = text.trim_start();
    trimmed.starts_with(SUMMARY_PREFIX)
        || trimmed.starts_with(LEGACY_SUMMARY_PREFIX)
        || trimmed.starts_with(HANDOFF_MARKER_PREFIX)
        || text.contains(MERGED_SUMMARY_DELIMITER)
}

pub fn is_compaction_summary_message(message: &Value) -> bool {
    truthy(message.get("_compressed_summary"))
        || truthy(message.get("compressed_summary"))
        || message
            .get("content")
            .is_some_and(content_looks_like_summary)
}

fn strip_handoff_string(content: &str) -> Option<String> {
    let prior = if let Some((before, _)) = content.split_once(MERGED_SUMMARY_DELIMITER) {
        let prior = before.trim();
        prior
            .strip_prefix(MERGED_PRIOR_CONTEXT_HEADER)
            .map_or(prior, str::trim_start)
            .to_owned()
    } else if let Some((_, after)) = content.split_once(SUMMARY_END_MARKER) {
        after.trim_start().to_owned()
    } else {
        String::new()
    };
    (!prior.is_empty()).then_some(prior)
}

/// `_strip_context_summary_handoff_message`: preserve merged prior-tail/live content, drop pure handoffs.
pub fn strip_handoff_content(content: &Value) -> Option<Value> {
    match content {
        Value::String(text) => strip_handoff_string(text).map(Value::String),
        Value::Array(items) => {
            let mut prior_blocks: Vec<Value> = Vec::new();
            let mut found_delimiter = false;
            for item in items {
                if let Some(text) = text_part_text(item)
                    && text.contains(MERGED_SUMMARY_DELIMITER)
                {
                    let before = text
                        .split_once(MERGED_SUMMARY_DELIMITER)
                        .map(|(left, _)| left)
                        .unwrap_or("");
                    if !before.trim().is_empty() {
                        let mut replaced = item.clone();
                        if let Some(object) = replaced.as_object_mut() {
                            object.insert("text".to_owned(), json!(before));
                        } else {
                            replaced = Value::String(before.to_owned());
                        }
                        prior_blocks.push(replaced);
                    }
                    found_delimiter = true;
                    break;
                }
                prior_blocks.push(item.clone());
            }
            if !found_delimiter {
                for (index, item) in items.iter().enumerate() {
                    if let Some(text) = text_part_text(item)
                        && let Some((_, after)) = text.split_once(SUMMARY_END_MARKER)
                    {
                        let remainder = after.trim_start();
                        let mut blocks = Vec::new();
                        if !remainder.is_empty() {
                            let mut replaced = item.clone();
                            if let Some(object) = replaced.as_object_mut() {
                                object.insert("text".to_owned(), json!(remainder));
                            } else {
                                replaced = Value::String(remainder.to_owned());
                            }
                            blocks.push(replaced);
                        }
                        blocks.extend(items[index + 1..].iter().cloned());
                        return (!blocks.is_empty()).then_some(Value::Array(blocks));
                    }
                }
                return None;
            }
            for index in 0..prior_blocks.len() {
                let Some(text) = text_part_text(&prior_blocks[index]) else {
                    continue;
                };
                if let Some(stripped) = text.trim_start().strip_prefix(MERGED_PRIOR_CONTEXT_HEADER)
                {
                    let leading = stripped.trim_start();
                    if leading.is_empty() {
                        prior_blocks.remove(index);
                    } else {
                        let mut replaced = prior_blocks[index].clone();
                        if let Some(object) = replaced.as_object_mut() {
                            object.insert("text".to_owned(), json!(leading));
                        } else {
                            replaced = Value::String(leading.to_owned());
                        }
                        prior_blocks[index] = replaced;
                    }
                    break;
                }
            }
            (!prior_blocks.is_empty()).then_some(Value::Array(prior_blocks))
        }
        _ => None,
    }
}

fn opens_with_replay_frame(content: &Value) -> bool {
    content_text(content)
        .trim_start()
        .starts_with(INFLIGHT_TASK_REPLAY_HEADER)
}

fn restates_inflight_request(message: &Value) -> bool {
    if is_compaction_summary_message(message) {
        return message
            .get("content")
            .and_then(strip_handoff_content)
            .is_some_and(|shown| opens_with_replay_frame(&shown));
    }
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    if message
        .get("display_metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get(INFLIGHT_TASK_RESTATEMENT))
        == Some(&Value::Bool(true))
    {
        return true;
    }
    message.get("content").is_some_and(opens_with_replay_frame)
}

fn without_replay_frame(content: &Value) -> Value {
    match content {
        Value::String(text) => {
            let trimmed = text.trim_start();
            if let Some(rest) = trimmed.strip_prefix(INFLIGHT_TASK_REPLAY_HEADER) {
                Value::String(rest.strip_prefix('\n').unwrap_or(rest).to_owned())
            } else {
                content.clone()
            }
        }
        Value::Array(items) => {
            for (index, part) in items.iter().enumerate() {
                let Some(text) = text_part_text(part) else {
                    continue;
                };
                if text.trim().is_empty() {
                    continue;
                }
                let trimmed = text.trim_start();
                if !trimmed.starts_with(INFLIGHT_TASK_REPLAY_HEADER) {
                    return content.clone();
                }
                let rest = trimmed
                    .strip_prefix(INFLIGHT_TASK_REPLAY_HEADER)
                    .unwrap_or("")
                    .strip_prefix('\n')
                    .unwrap_or("");
                let mut out: Vec<Value> = items[..index].to_vec();
                if !rest.trim().is_empty() {
                    let mut replaced = part.clone();
                    if let Some(object) = replaced.as_object_mut() {
                        object.insert("text".to_owned(), json!(rest));
                    } else {
                        replaced = Value::String(rest.to_owned());
                    }
                    out.push(replaced);
                }
                out.extend(items[index + 1..].iter().cloned());
                return Value::Array(out);
            }
            content.clone()
        }
        other => other.clone(),
    }
}

pub fn extract_steer_text(content: &Value) -> Option<String> {
    let text = content_text(content);
    if text.trim().is_empty() {
        return None;
    }
    let start = if let Some(index) = text.find(STEER_MARKER_OPEN) {
        index + STEER_MARKER_OPEN.len()
    } else if let Some(index) = text.find(STEER_FALLBACK_OPEN) {
        text[index..]
            .find('\n')
            .map_or(index + STEER_FALLBACK_OPEN.len(), |offset| {
                index + offset + 1
            })
    } else {
        return None;
    };
    let end = text[start..]
        .find(STEER_MARKER_CLOSE)
        .map(|offset| start + offset)
        .or_else(|| {
            text[start..]
                .find(STEER_FALLBACK_CLOSE)
                .map(|offset| start + offset)
        })?;
    let inner = text[start..end].trim();
    (!inner.is_empty()).then(|| inner.to_owned())
}

pub fn withheld_prompt_text(message: &Value) -> Option<String> {
    message
        .get("display_metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get(WITHHELD_PROMPT_KEY))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn untyped_failed_turn_display_kind(role: &str, content: &Value) -> Option<&'static str> {
    if role != "assistant" {
        return None;
    }
    let text = content.as_str()?.trim();
    [
        FAILED_TURN_NOTICE,
        PARTIAL_FAILED_TURN_NOTICE,
        AUTOMATION_INTERRUPTED_NOTICE,
    ]
    .contains(&text)
    .then_some(FAILED_TURN_DISPLAY_KIND)
}

fn is_untyped_scaffold_notice(message: &Value) -> bool {
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    if message
        .get("display_kind")
        .and_then(Value::as_str)
        .is_some_and(|kind| !kind.is_empty())
    {
        return false;
    }
    message
        .get("content")
        .and_then(Value::as_str)
        .is_some_and(|text| text.trim_start().starts_with("[System:"))
}

// ---------------------------------------------------------------- tool labels

fn app_title(slug: &str) -> String {
    let key = slug.trim();
    let known = match key.to_ascii_lowercase().as_str() {
        "discord" => Some("Discord"),
        "figma" => Some("Figma"),
        "github" => Some("GitHub"),
        "gmail" => Some("Gmail"),
        "googlecalendar" => Some("Google Calendar"),
        "googledocs" => Some("Google Docs"),
        "googledrive" => Some("Google Drive"),
        "jira" => Some("Jira"),
        "linear" => Some("Linear"),
        "notion" => Some("Notion"),
        "outlook" => Some("Outlook"),
        "slack" => Some("Slack"),
        "stripe_mcp" => Some("Stripe"),
        "todoist" => Some("Todoist"),
        _ => None,
    };
    if let Some(title) = known {
        return title.to_owned();
    }
    let words: Vec<String> = key
        .split(|ch: char| ch == '-' || ch == '_' || ch.is_whitespace())
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        key.to_owned()
    } else {
        words.join(" ")
    }
}

fn action_phrase(tool: &str, app_slug: &str) -> String {
    let mut text = tool.trim().to_owned();
    let prefix = format!("{}_", app_slug.replace('-', "_").to_ascii_uppercase());
    if !app_slug.is_empty()
        && text.to_ascii_uppercase().starts_with(&prefix)
        && text.len() >= prefix.len()
    {
        text = text[prefix.len()..].to_owned();
    }
    text.split(|ch: char| ch == '-' || ch == '_' || ch.is_whitespace())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn tool_emoji(name: &str) -> &'static str {
    match name {
        "read_file" => "📖",
        "write_file" => "✍️",
        "patch" => "🔧",
        "search_files" => "🔎",
        "todo_list" => "📋",
        _ => "⚡",
    }
}

fn tool_verb(name: &str) -> Option<&'static str> {
    Some(match name {
        "web_search" => "Searching the web",
        "web_extract" => "Reading the web",
        "browser_navigate" => "Opening the browser",
        "browser_click" => "Clicking in the browser",
        "browser_type" => "Typing in the browser",
        "read_file" => "Reading",
        "write_file" => "Writing",
        "patch" => "Patching",
        "search_files" => "Searching files",
        "terminal" => "Running",
        "execute_code" => "Running code",
        "image_generate" => "Generating an image",
        "video_generate" => "Generating a video",
        "text_to_speech" => "Speaking",
        "vision_analyze" => "Analyzing an image",
        "session_search" => "Searching sessions",
        "skill_view" => "Viewing a skill",
        "skills_list" => "Listing skills",
        "skill_manage" => "Managing skills",
        "delegate_task" => "Delegating",
        "cronjob_manage" => "Managing cron jobs",
        "clarify" => "Asking",
        "memory" => "Updating memory",
        "todo_list" => "Updating tasks",
        _ => return None,
    })
}

fn oneline(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn preview(name: &str, arguments: &Value) -> String {
    let Some(map) = arguments.as_object().filter(|map| !map.is_empty()) else {
        return String::new();
    };
    let value_text = |value: &Value| -> String {
        match value {
            Value::String(text) => text.clone(),
            Value::Array(items) => items
                .first()
                .map(coerce_content_text_any)
                .unwrap_or_default(),
            other => other.to_string(),
        }
    };
    let key = match name {
        "read_file" | "write_file" | "patch" => "path",
        "search_files" => "pattern",
        _ => "query",
    };
    if name == "read_file"
        && let Some(path) = ["path", "file", "filepath"]
            .iter()
            .find_map(|key| map.get(*key))
    {
        let path = value_text(path);
        let normalized = path.replace('\\', "/");
        let base = normalized
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|part| !part.is_empty() && *part != ".")
            .unwrap_or(&path);
        let line = match map.get("offset").and_then(Value::as_i64) {
            Some(offset) if offset > 0 => match map.get("limit").and_then(Value::as_i64) {
                Some(limit) if limit > 1 => format!("L{offset}-{}", offset + limit - 1),
                _ => format!("L{offset}"),
            },
            _ => String::new(),
        };
        return format!("{base} {line}").trim().to_owned();
    }
    let Some(value) = map.get(key).or_else(|| {
        [
            "query", "text", "command", "path", "name", "prompt", "code", "goal",
        ]
        .iter()
        .find_map(|key| map.get(*key))
    }) else {
        return String::new();
    };
    oneline(&value_text(value))
}

fn coerce_content_text_any(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn tool_label_payload(
    kind: &str,
    app: &str,
    action: &str,
    emoji: &str,
    name: &str,
    preview: &str,
) -> Value {
    let text = if action.is_empty() {
        app.to_owned()
    } else {
        format!("{app} · {action}")
    };
    json!({
        "kind": kind,
        "app": app,
        "action": action,
        "emoji": emoji,
        "text": text,
        "name": name,
        "preview": preview,
    })
}

fn unnamed_label(arguments: &Value) -> Value {
    tool_label_payload(
        "tool",
        "Unnamed call",
        "",
        "⚡",
        "",
        &preview("", arguments),
    )
}

fn label_for_tool_name(name: &str, arguments: &Value) -> Option<Value> {
    if name.trim().is_empty() {
        return None;
    }
    if let Some(rest) = name.strip_prefix("connectors__") {
        let (connector, tool) = rest.split_once("__")?;
        if connector.is_empty() || tool.is_empty() {
            return None;
        }
        let mut action = action_phrase(tool, connector);
        if let Some(alias) = arguments
            .as_object()
            .and_then(|map| map.get("connector_alias"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|alias| !alias.is_empty())
        {
            action = format!("{action} ({alias})");
        }
        return Some(tool_label_payload(
            "connector",
            &app_title(connector),
            &action,
            "🔗",
            name,
            &preview(name, arguments),
        ));
    }
    if let Some(rest) = name.strip_prefix("mcp__")
        && let Some((server, tool)) = rest.split_once("__")
        && !server.is_empty()
        && !tool.is_empty()
    {
        return Some(tool_label_payload(
            "mcp",
            &app_title(server),
            &action_phrase(tool, ""),
            "🔌",
            name,
            &preview(name, arguments),
        ));
    }
    let verb = tool_verb(name).map(str::to_owned);
    Some(tool_label_payload(
        "tool",
        verb.as_deref().unwrap_or(&app_title(name)),
        "",
        tool_emoji(name),
        name,
        &preview(name, arguments),
    ))
}

fn bridge_labels(function_name: &str, args: &Value) -> Vec<Value> {
    let object = args.as_object();
    match function_name {
        "tool_search" => {
            let queries = object.and_then(|map| map.get("queries"));
            let first = match queries {
                Some(Value::String(query)) => query.clone(),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|query| query.as_str().unwrap_or("").to_owned())
                    .find(|query| !query.trim().is_empty())
                    .unwrap_or_default(),
                _ => String::new(),
            };
            vec![tool_label_payload(
                "tool",
                "Searching tools",
                &first,
                "🔎",
                function_name,
                "",
            )]
        }
        "tool_describe" => {
            let count = match object.and_then(|map| map.get("names")) {
                Some(Value::String(_)) => 1,
                Some(Value::Array(items)) => items.len(),
                _ => 0,
            };
            let action = if count == 1 {
                "1 tool".to_owned()
            } else {
                format!("{count} tools")
            };
            vec![tool_label_payload(
                "tool",
                "Reading tool details",
                &action,
                "📖",
                function_name,
                "",
            )]
        }
        _ => Vec::new(),
    }
}

fn labels_for_call(function_name: &str, args: &Value) -> Vec<Value> {
    if matches!(function_name, "tool_search" | "tool_describe") {
        return bridge_labels(function_name, args);
    }
    if function_name != "tool_call" {
        return match label_for_tool_name(function_name, args) {
            Some(label) if label.get("kind").and_then(Value::as_str) != Some("tool") => {
                vec![label]
            }
            _ => Vec::new(),
        };
    }
    let entries: Vec<Value> = match args.get("calls") {
        Some(Value::Array(entries)) => entries.clone(),
        _ => vec![args.clone()],
    };
    entries
        .iter()
        .map(|entry| {
            let arguments = entry.get("arguments").cloned().unwrap_or(Value::Null);
            entry
                .get("name")
                .and_then(Value::as_str)
                .and_then(|name| label_for_tool_name(name, &arguments))
                .unwrap_or_else(|| unnamed_label(&arguments))
        })
        .collect()
}

fn with_tool_call_labels(message: &mut Map<String, Value>) {
    let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
        return;
    };
    let mut labels = Map::new();
    for call in calls {
        let Some(call_id) = call
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(name) = call
            .pointer("/function/name")
            .and_then(Value::as_str)
            .filter(|name| BRIDGE_TOOL_NAMES.contains(name))
        else {
            continue;
        };
        let args = call
            .pointer("/function/arguments")
            .and_then(Value::as_str)
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or_else(|| json!({}));
        let call_labels = labels_for_call(name, &args);
        if !call_labels.is_empty() {
            labels.insert(call_id.to_owned(), Value::Array(call_labels));
        }
    }
    if !labels.is_empty() {
        message.insert("tool_call_labels".to_owned(), Value::Object(labels));
    }
}

/// Project one normalized client message for transcript display. `message` is never mutated in place.
pub fn project_message_for_display(input: &Value, inline_images: bool) -> Value {
    let Some(object) = input.as_object() else {
        return input.clone();
    };
    let mut message = object.clone();
    with_tool_call_labels(&mut message);
    if !inline_images && let Some(content) = message.get("content").cloned() {
        message.insert(
            "content".to_owned(),
            Value::String(coerce_content_text(&content, false)),
        );
    }
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if !message
        .get("display_kind")
        .and_then(Value::as_str)
        .is_some_and(|kind| !kind.is_empty())
        && let Some(content) = message.get("content")
        && let Some(kind) = untyped_failed_turn_display_kind(&role, content)
    {
        message.insert("display_kind".to_owned(), json!(kind));
    }
    if is_untyped_scaffold_notice(&Value::Object(message.clone())) {
        message.insert("display_kind".to_owned(), json!("hidden"));
        return Value::Object(message);
    }
    let summary = is_compaction_summary_message(&Value::Object(message.clone()));
    if !summary && restates_inflight_request(&Value::Object(message.clone())) {
        let content = message.get("content").cloned().unwrap_or(Value::Null);
        message.insert("display_content".to_owned(), without_replay_frame(&content));
    }
    if role == "user"
        && message.get("display_kind").and_then(Value::as_str) == Some(STEER_DISPLAY_KIND)
        && let Some(content) = message.get("content")
        && let Some(steer) = extract_steer_text(content)
    {
        message.insert("display_content".to_owned(), json!(steer));
    }
    if role == "user"
        && let Some(typed) = withheld_prompt_text(&Value::Object(message.clone()))
    {
        message.insert("display_content".to_owned(), json!(typed));
    }
    if summary {
        let content = message.get("content").cloned().unwrap_or(Value::Null);
        let display_view = strip_handoff_content(&content);
        match display_view {
            None => {
                if !message
                    .get("display_kind")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| !kind.is_empty())
                {
                    message.insert("display_kind".to_owned(), json!("hidden"));
                }
            }
            Some(mut shown) => {
                if restates_inflight_request(&Value::Object(message.clone())) {
                    shown = without_replay_frame(&shown);
                }
                message.insert("display_content".to_owned(), shown);
                if message.get("display_kind").and_then(Value::as_str)
                    != Some(CONTENT_REFUSED_DISPLAY_KIND)
                {
                    message.remove("display_kind");
                }
            }
        }
    }
    Value::Object(message)
}

pub fn project_messages_for_display(messages: &[Value], inline_images: bool) -> Vec<Value> {
    messages
        .iter()
        .map(|message| project_message_for_display(message, inline_images))
        .collect()
}

// ---------------------------------------------------------------- stored row normalization

fn collect_reasoning(value: &Value) -> Option<String> {
    if let Some(text) = value.get("reasoning_content").and_then(Value::as_str) {
        return Some(text.to_owned());
    }
    match value.get("reasoning") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Array(items)) if !items.is_empty() => Some(
            items
                .iter()
                .filter_map(|item| {
                    item.as_str().map(str::to_owned).or_else(|| {
                        item.get("text")
                            .or_else(|| item.get("summary"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

fn normalize_tool_calls(value: &Value) -> Option<Value> {
    let calls = value.as_array()?;
    let mut out = Vec::with_capacity(calls.len());
    for call in calls {
        if call.get("function").is_some() {
            out.push(call.clone());
            continue;
        }
        let id = call.get("id").and_then(Value::as_str).unwrap_or("");
        let name = call.get("name").and_then(Value::as_str).unwrap_or("");
        let arguments = match call.get("arguments") {
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
            None => "null".to_owned(),
        };
        out.push(json!({
            "id": id,
            "type": "function",
            "function": {"name": name, "arguments": arguments}
        }));
    }
    Some(Value::Array(out))
}

/// Normalize one stored payload JSON string into the client message shape, recording tool names.
pub fn normalize_stored_message(
    rowid: i64,
    session_id: &str,
    payload: &str,
    tool_names: &mut HashMap<String, String>,
) -> Value {
    let Ok(value) = serde_json::from_str::<Value>(payload) else {
        return json!({"id": rowid, "session_id": session_id, "role": "", "content": ""});
    };
    let raw_role = value.get("role").and_then(Value::as_str).unwrap_or("");
    let (role, content, tool_calls, tool_call_id, reasoning) = match raw_role {
        "assistant_tool_calls" => {
            let calls = value
                .get("calls")
                .and_then(normalize_tool_calls)
                .unwrap_or(Value::Null);
            let content = value.get("content").cloned().unwrap_or(Value::Null);
            let reasoning = collect_reasoning(&value);
            (
                "assistant".to_owned(),
                content,
                Some(calls),
                None,
                reasoning,
            )
        }
        _ => {
            let tool_calls = value
                .get("tool_calls")
                .filter(|calls| calls.as_array().is_some_and(|calls| !calls.is_empty()))
                .and_then(normalize_tool_calls);
            let tool_call_id = value
                .get("tool_call_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let reasoning = collect_reasoning(&value);
            (
                raw_role.to_owned(),
                value.get("content").cloned().unwrap_or(Value::Null),
                tool_calls,
                tool_call_id,
                reasoning,
            )
        }
    };
    let mut message = Map::new();
    message.insert("id".to_owned(), json!(rowid));
    message.insert("session_id".to_owned(), json!(session_id));
    message.insert("role".to_owned(), json!(role));
    message.insert("content".to_owned(), content);
    if let Some(calls) = tool_calls {
        if let Some(items) = calls.as_array() {
            for call in items {
                if let (Some(id), Some(name)) = (
                    call.get("id").and_then(Value::as_str),
                    call.pointer("/function/name").and_then(Value::as_str),
                ) {
                    tool_names.insert(id.to_owned(), name.to_owned());
                }
            }
        }
        message.insert("tool_calls".to_owned(), calls);
    }
    if let Some(tool_call_id) = &tool_call_id {
        message.insert("tool_call_id".to_owned(), json!(tool_call_id));
        if let Some(name) = tool_names.get(tool_call_id) {
            message.insert("tool_name".to_owned(), json!(name));
        } else if let Some(name) = value.get("tool_name").and_then(Value::as_str) {
            message.insert("tool_name".to_owned(), json!(name));
        }
    }
    if let Some(reasoning) = reasoning {
        message.insert("reasoning".to_owned(), json!(reasoning));
    }
    for key in [
        "timestamp",
        "finish_reason",
        "display_kind",
        "display_metadata",
        "token_count",
        "reasoning_content",
    ] {
        if let Some(value) = value.get(key).filter(|value| !value.is_null()) {
            message.insert(key.to_owned(), value.clone());
        }
    }
    if truthy(value.get("_compressed_summary")) || truthy(value.get("compressed_summary")) {
        message.insert("_compressed_summary".to_owned(), json!(true));
    }
    Value::Object(message)
}

// ---------------------------------------------------------------- timeline prompts

fn is_synthetic_user_prompt(text: &str) -> bool {
    let trimmed = text.trim_start();
    let lowered = trimmed.to_ascii_lowercase();
    lowered.starts_with("[important: background process ")
        || lowered.starts_with("[async delegation")
        || lowered.starts_with("[async batch")
        || lowered.starts_with("a background fan-out of ")
        || lowered.starts_with("a background subagent you dispatched earlier has finished.")
        || trimmed.starts_with("[Your active task list")
        || trimmed.starts_with("[System:")
        || trimmed.starts_with("[CONTEXT")
        || trimmed.starts_with("[PRIOR CONTEXT")
        || trimmed.starts_with("Cronjob Response:")
        || trimmed.starts_with(INFLIGHT_TASK_REPLAY_HEADER)
        || trimmed.starts_with("[System note: Your previous turn was interrupted")
}

/// Preview text for one timeline prompt row, or `None` when the row is not a human prompt.
pub fn timeline_prompt_preview(raw: &Value) -> Option<String> {
    if raw.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let summary = is_compaction_summary_message(raw);
    let original_kind = raw
        .get("display_kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    let projected = project_message_for_display(raw, true);
    if projected.get("display_kind").and_then(Value::as_str) == Some("hidden") {
        return None;
    }
    if !summary && !original_kind.is_empty() {
        return None;
    }
    let content = projected
        .get("display_content")
        .or_else(|| projected.get("content"))
        .cloned()
        .unwrap_or(Value::Null);
    let text = match &content {
        Value::Array(items) => items
            .iter()
            .filter_map(|part| {
                if part.as_str().is_some() {
                    part.as_str().map(str::to_owned)
                } else {
                    let kind = part_type(part);
                    if kind.is_empty() || TEXT_PART_TYPES.contains(&kind.as_str()) {
                        part.get("text").and_then(Value::as_str).map(str::to_owned)
                    } else {
                        None
                    }
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
        Value::String(text) => text.clone(),
        _ => String::new(),
    };
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() || is_synthetic_user_prompt(&normalized) {
        return None;
    }
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() <= 120 {
        Some(normalized)
    } else {
        let mut truncated: String = chars[..119].iter().collect();
        truncated = truncated.trim_end().to_owned();
        truncated.push('…');
        Some(truncated)
    }
}
