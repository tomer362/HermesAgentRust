//! Render agent markdown into Slack Block Kit blocks, ported from upstream
//! `plugins/platforms/slack/block_kit.py`.
//!
//! The renderer is conservative: it never loses content, returns `None` when the message cannot
//! be represented within Slack's structural limits (50 blocks, 3000-char section text), and
//! [`sanitize_blocks`] clamps arbitrary outbound payloads before they reach the Web API.

use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

pub const MAX_BLOCKS: usize = 50;
pub const MAX_SECTION_TEXT: usize = 3000;
pub const MAX_HEADER_TEXT: usize = 150;
pub const MAX_TABLE_ROWS: usize = 100;
pub const MAX_TABLE_COLS: usize = 20;
pub const MAX_TABLE_CHARS: usize = 10_000;
pub const MAX_MARKDOWN_BLOCK: usize = 11_500;

static HR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s{0,3}([-*_])(?:\s*[-*_]){2,}\s*$").expect("hr regex"));
static HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s{0,3}(#{1,6})\s+(.+?)\s*#*\s*$").expect("header regex"));
static FENCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(`{3,}|~{3,})(.*)$").expect("fence regex"));
static ORDERED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\s*)(\d+)[.)]\s+(.*)$").expect("ordered regex"));
static BULLET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\s*)[-*+]\s+(.*)$").expect("bullet regex"));
static QUOTE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s{0,3}>\s?(.*)$").expect("quote regex"));
static TABLE_SEP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*\|?\s*:?-{1,}:?\s*(\|\s*:?-{1,}:?\s*)+\|?\s*$").expect("table sep regex")
});
static INLINE_CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`([^`]+)`").expect("code regex"));
static MD_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[([^\]]+)\]\(([^()\s]+(?:\([^()]*\)[^()\s]*)*)\)").expect("md link regex")
});
static SLACK_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<([a-zA-Z][a-zA-Z0-9+.\-]*:[^>|]+)(?:\|([^>]+))?>").expect("slack link regex")
});
static SLACK_MENTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"<(@[A-Z0-9]+|#[A-Z0-9]+|!subteam\^[A-Z0-9]+|!(?:here|channel|everyone))(?:\|[^>]*)?>",
    )
    .expect("mention regex")
});

fn indent_level(spaces: &str) -> usize {
    let width: usize = spaces
        .chars()
        .map(|ch| if ch == '\t' { 4 } else { 1 })
        .sum();
    (width / 2).min(5)
}

fn mention_element(body: &str) -> Option<Value> {
    if let Some(id) = body.strip_prefix('@') {
        return Some(json!({"type": "user", "user_id": id}));
    }
    if let Some(id) = body.strip_prefix('#') {
        return Some(json!({"type": "channel", "channel_id": id}));
    }
    if let Some(id) = body.strip_prefix("!subteam^") {
        return Some(json!({"type": "usergroup", "usergroup_id": id}));
    }
    if let Some(range) = body.strip_prefix('!') {
        return Some(json!({"type": "broadcast", "range": range}));
    }
    None
}

fn push_text(elements: &mut Vec<Value>, text: &str, style: &Value) {
    if text.is_empty() {
        return;
    }
    let mut element = json!({"type": "text", "text": text});
    if style.as_object().is_some_and(|map| !map.is_empty()) {
        element["style"] = style.clone();
    }
    elements.push(element);
}

fn find_emphasis(s: &str) -> Option<(usize, usize, usize, &'static str)> {
    // Returns (open_start, inner_start, inner_end, style_key). Delimiters: **, __, ~~, *, _.
    let bytes = s.as_bytes();
    for (i, ch) in s.char_indices() {
        let pair = match ch {
            '*' => Some(("**", "bold")),
            '_' => Some(("__", "bold")),
            '~' if s[i..].starts_with("~~") => Some(("~~", "strike")),
            _ => None,
        };
        if let Some((double, key)) = pair {
            if s[i..].starts_with(double) {
                let open_len = double.len();
                if let Some(rel) = s[i + open_len..].find(double) {
                    let inner_end = i + open_len + rel;
                    if inner_end > i + open_len {
                        return Some((i, i + open_len, inner_end, key));
                    }
                }
                continue;
            }
            if ch == '*' || ch == '_' {
                // Single italic marker; require non-space after the opener and a matching closer.
                let after = &s[i + 1..];
                let Some(first) = after.chars().next() else {
                    continue;
                };
                if first.is_whitespace() {
                    continue;
                }
                if ch == '_' {
                    // Avoid scripting snake_case identifiers.
                    if i > 0
                        && s[..i]
                            .chars()
                            .next_back()
                            .is_some_and(|prev| prev.is_alphanumeric())
                    {
                        continue;
                    }
                }
                if let Some(rel) = after.find(ch) {
                    let inner_end = i + 1 + rel;
                    if inner_end > i + 1 {
                        let before = &s[i + 1..inner_end];
                        let last = before.chars().next_back().unwrap_or(' ');
                        if !last.is_whitespace() {
                            if ch == '_'
                                && s[inner_end + 1..]
                                    .chars()
                                    .next()
                                    .is_some_and(|next| next.is_alphanumeric())
                            {
                                continue;
                            }
                            let _ = bytes;
                            return Some((i, i + 1, inner_end, "italic"));
                        }
                    }
                }
            }
        }
    }
    None
}

fn inline_elements(text: &str) -> Vec<Value> {
    let mut elements = Vec::new();
    let mut style = json!({});
    walk_inline(text, &style, &mut elements);
    let _ = &mut style;
    if elements.is_empty() {
        elements.push(json!({"type": "text", "text": text}));
    }
    elements
}

fn walk_inline(text: &str, style: &Value, elements: &mut Vec<Value>) {
    let mut pos = 0;
    for capture in INLINE_CODE_RE.find_iter(text) {
        if capture.start() < pos {
            continue;
        }
        walk_links(&text[pos..capture.start()], style, elements);
        let mut next_style = style.clone();
        if let Some(map) = next_style.as_object_mut() {
            map.insert("code".to_owned(), json!(true));
        }
        let inner = INLINE_CODE_RE
            .captures(capture.as_str())
            .and_then(|caps| caps.get(1))
            .map_or("", |m| m.as_str());
        push_text(elements, inner, &next_style);
        pos = capture.end();
    }
    walk_links(&text[pos..], style, elements);
}

fn walk_links(text: &str, style: &Value, elements: &mut Vec<Value>) {
    let mut pos = 0;
    for capture in MD_LINK_RE.find_iter(text) {
        if capture.start() < pos {
            continue;
        }
        // Skip markdown images `![alt](url)`.
        if capture.start() > 0 && text.as_bytes()[capture.start() - 1] == b'!' {
            continue;
        }
        walk_slack_links(&text[pos..capture.start()], style, elements);
        let caps = MD_LINK_RE.captures(capture.as_str()).unwrap();
        let label = caps.get(1).map_or("", |m| m.as_str());
        let url = caps.get(2).map_or("", |m| m.as_str());
        let mut link = json!({"type": "link", "url": url, "text": label});
        if style.as_object().is_some_and(|map| !map.is_empty()) {
            link["style"] = style.clone();
        }
        elements.push(link);
        pos = capture.end();
    }
    walk_slack_links(&text[pos..], style, elements);
}

fn walk_slack_links(text: &str, style: &Value, elements: &mut Vec<Value>) {
    // Strip labels from mention tokens before scanning so labels aren't split by emphasis.
    let normalized = SLACK_MENTION_RE.replace_all(text, "<$1>").into_owned();
    let mut pos = 0;
    for capture in SLACK_LINK_RE.find_iter(&normalized) {
        if capture.start() < pos {
            continue;
        }
        walk_emphasis(&normalized[pos..capture.start()], style, elements);
        let caps = SLACK_LINK_RE.captures(capture.as_str()).unwrap();
        let url = caps.get(1).map_or("", |m| m.as_str());
        let label = caps.get(2).map_or(url, |m| m.as_str());
        let mut link = json!({"type": "link", "url": url, "text": label});
        if style.as_object().is_some_and(|map| !map.is_empty()) {
            link["style"] = style.clone();
        }
        elements.push(link);
        pos = capture.end();
    }
    walk_emphasis(&normalized[pos..], style, elements);
}

fn walk_emphasis(text: &str, style: &Value, elements: &mut Vec<Value>) {
    if text.is_empty() {
        return;
    }
    if let Some((open, inner_start, inner_end, key)) = find_emphasis(text) {
        walk_emphasis(&text[..open], style, elements);
        let mut inner_style = style.clone();
        if let Some(map) = inner_style.as_object_mut() {
            map.insert(key.to_owned(), json!(true));
        }
        walk_emphasis(&text[inner_start..inner_end], &inner_style, elements);
        let close_end = inner_end
            + if key == "bold" || key == "strike" {
                2
            } else {
                1
            };
        if close_end <= text.len() {
            walk_emphasis(&text[close_end..], style, elements);
        }
        return;
    }
    let mut pos = 0;
    for capture in SLACK_MENTION_RE.find_iter(text) {
        if capture.start() < pos {
            continue;
        }
        push_text(elements, &text[pos..capture.start()], style);
        let caps = SLACK_MENTION_RE.captures(capture.as_str()).unwrap();
        let body = caps.get(1).map_or("", |m| m.as_str());
        if let Some(element) = mention_element(body) {
            elements.push(element);
        } else {
            push_text(elements, capture.as_str(), style);
        }
        pos = capture.end();
    }
    push_text(elements, &text[pos..], style);
}

fn nonempty_elements(elements: Vec<Value>) -> Vec<Value> {
    let filtered: Vec<Value> = elements
        .into_iter()
        .filter(|element| {
            element.get("type").and_then(Value::as_str) != Some("text")
                || element
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
        })
        .collect();
    if filtered.is_empty() {
        vec![json!({"type": "text", "text": " "})]
    } else {
        filtered
    }
}

fn header_block(text: &str) -> Option<Value> {
    let clean: String = text
        .chars()
        .filter(|ch| !matches!(ch, '*' | '_' | '~' | '`'))
        .collect();
    let mut clean = clean.trim().to_owned();
    if clean.is_empty() {
        return None;
    }
    if clean.chars().count() > MAX_HEADER_TEXT {
        let mut truncated: String = clean.chars().take(MAX_HEADER_TEXT - 1).collect();
        truncated.push('…');
        clean = truncated;
    }
    Some(json!({"type": "header", "text": {"type": "plain_text", "text": clean, "emoji": true}}))
}

fn rich_text_block(kind: &str, children: Vec<Value>) -> Value {
    json!({"type": "rich_text", "elements": [{"type": kind, "elements": nonempty_elements(children)}]})
}

fn preformatted_block(text: &str) -> Value {
    let text = text.trim_end_matches('\n').to_owned();
    json!({"type": "rich_text", "elements": [{"type": "rich_text_preformatted", "elements": [{"type": "text", "text": text}]}]})
}

fn quote_block(lines: &[String]) -> Value {
    let mut children = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            children.push(json!({"type": "text", "text": "\n"}));
        }
        children.extend(inline_elements(line));
    }
    rich_text_block("rich_text_quote", children)
}

fn list_block(items: &[(usize, bool, String)]) -> Value {
    let mut elements = Vec::new();
    let mut current_key: Option<(usize, bool)> = None;
    for (indent, ordered, text) in items {
        let key = (*indent, *ordered);
        if current_key != Some(key) {
            elements.push(json!({
                "type": "rich_text_list",
                "style": if *ordered { "ordered" } else { "bullet" },
                "indent": indent,
                "elements": [],
            }));
            current_key = Some(key);
        }
        let section = json!({
            "type": "rich_text_section",
            "elements": nonempty_elements(inline_elements(text)),
        });
        if let Some(last) = elements.last_mut()
            && let Some(list) = last.get_mut("elements").and_then(Value::as_array_mut)
        {
            list.push(section);
        }
    }
    json!({"type": "rich_text", "elements": elements})
}

fn split_row(row: &str) -> Vec<String> {
    let trimmed = row.trim().trim_matches('|');
    let protected = trimmed.replace("\\|", "\u{0}PIPE\u{0}");
    protected
        .split('|')
        .map(|cell| cell.trim().replace("\u{0}PIPE\u{0}", "|"))
        .collect()
}

fn parse_alignment(separator: &str) -> Vec<&'static str> {
    separator
        .trim()
        .trim_matches('|')
        .split('|')
        .map(|cell| {
            let cell = cell.trim();
            let left = cell.starts_with(':');
            let right = cell.ends_with(':');
            if left && right {
                "center"
            } else if right {
                "right"
            } else {
                "left"
            }
        })
        .collect()
}

fn rich_text_cell(text: &str) -> Value {
    rich_text_block("rich_text_section", inline_elements(text))
}

fn table_block(rows: &[String], separator: &str) -> Option<Value> {
    let mut parsed: Vec<Vec<String>> = rows
        .iter()
        .filter(|row| !row.trim().is_empty())
        .map(|row| split_row(row))
        .collect();
    if parsed.is_empty() {
        return None;
    }
    let cols = parsed.iter().map(Vec::len).max().unwrap_or(0);
    if parsed.len() > MAX_TABLE_ROWS || cols > MAX_TABLE_COLS {
        return None;
    }
    for row in &mut parsed {
        row.resize(cols, String::new());
    }
    let total_chars: usize = parsed
        .iter()
        .flat_map(|row| row.iter())
        .map(|cell| cell.chars().count())
        .sum();
    if total_chars > MAX_TABLE_CHARS {
        return None;
    }
    let aligns = parse_alignment(separator);
    let padded: Vec<&str> = (0..cols)
        .map(|col| aligns.get(col).copied().unwrap_or("left"))
        .collect();
    let last_non_default = padded.iter().rposition(|align| *align != "left");
    let mut block = json!({
        "type": "table",
        "rows": parsed
            .iter()
            .map(|row| row.iter().map(|cell| rich_text_cell(cell)).collect::<Vec<_>>())
            .collect::<Vec<_>>(),
    });
    if let Some(last) = last_non_default {
        block["column_settings"] = Value::Array(
            padded[..=last]
                .iter()
                .map(|align| json!({"align": align}))
                .collect(),
        );
    }
    Some(block)
}

fn render_table(rows: &[String]) -> String {
    let mut parsed: Vec<Vec<String>> = rows.iter().map(|row| split_row(row)).collect();
    if parsed.is_empty() {
        return rows.join("\n");
    }
    let cols = parsed.iter().map(Vec::len).max().unwrap_or(0);
    for row in &mut parsed {
        row.resize(cols, String::new());
    }
    let widths: Vec<usize> = (0..cols)
        .map(|col| {
            parsed
                .iter()
                .map(|row| row[col].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut lines = Vec::new();
    for (index, row) in parsed.iter().enumerate() {
        let line = (0..cols)
            .map(|col| {
                let cell = &row[col];
                let width = widths[col];
                format!(
                    "{cell}{}",
                    " ".repeat(width.saturating_sub(cell.chars().count()))
                )
            })
            .collect::<Vec<_>>()
            .join(" | ");
        lines.push(line.trim_end().to_owned());
        if index == 0 {
            lines.push(
                (0..cols)
                    .map(|col| "-".repeat(widths[col]))
                    .collect::<Vec<_>>()
                    .join("-+-"),
            );
        }
    }
    lines.join("\n")
}

fn split_section_text(text: &str, limit: usize) -> Vec<String> {
    // Split by chars, not bytes, to satisfy Slack's character cap with unicode content.
    if text.chars().count() <= limit {
        return vec![text.to_owned()];
    }
    let has_fence = text.contains("```");
    let split_limit = if has_fence {
        (limit - 8).max(limit / 2).max(1)
    } else {
        limit
    };
    let mut chunks = Vec::new();
    let mut remaining = text.to_owned();
    while remaining.chars().count() > split_limit {
        let chars: Vec<char> = remaining.chars().collect();
        let window: String = chars[..split_limit.min(chars.len())].iter().collect();
        let byte_cut = window
            .rfind('\n')
            .filter(|cut| *cut > 0)
            .unwrap_or_else(|| {
                window
                    .char_indices()
                    .nth(split_limit.min(chars.len()).saturating_sub(1))
                    .map_or(window.len(), |(index, ch)| index + ch.len_utf8())
            });
        let (head, tail) = remaining.split_at(byte_cut.min(remaining.len()));
        chunks.push(head.to_owned());
        remaining = tail.trim_start_matches('\n').to_owned();
    }
    if !remaining.is_empty() {
        chunks.push(remaining);
    }
    if chunks.len() > 1 && has_fence {
        let mut reopen = false;
        let mut balanced = Vec::new();
        for mut chunk in chunks {
            if reopen {
                chunk = format!("```\n{chunk}");
            }
            let odd = chunk.matches("```").count() % 2 == 1;
            if odd {
                chunk.push_str("\n```");
            }
            reopen = odd;
            balanced.push(chunk);
        }
        chunks = balanced;
    }
    chunks
}

fn is_list_line(line: &str) -> bool {
    BULLET_RE.is_match(line) || ORDERED_RE.is_match(line)
}

/// Convert markdown to Slack Block Kit blocks. `mrkdwn` optionally converts paragraphs through
/// the adapter's markdown → mrkdwn formatter. Returns `None` for empty or over-limit content.
pub fn render_blocks(
    markdown: &str,
    mrkdwn: Option<&dyn Fn(&str) -> String>,
) -> Option<Vec<Value>> {
    if markdown.trim().is_empty() {
        return None;
    }
    let format = |text: &str| -> String {
        match mrkdwn {
            Some(function) => function(text),
            None => text.to_owned(),
        }
    };
    let normalized = markdown.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut blocks: Vec<Value> = Vec::new();
    let mut paragraph: Vec<&str> = Vec::new();
    let mut index = 0;
    let count = lines.len();
    while index < count {
        let line = lines[index];
        if line.trim().is_empty() {
            flush_paragraph(&mut paragraph, &mut blocks, &format);
            index += 1;
            continue;
        }
        if let Some(caps) = FENCE_RE.captures(line) {
            flush_paragraph(&mut paragraph, &mut blocks, &format);
            let marker = caps.get(1).map_or("```", |m| m.as_str()).to_owned();
            let mut body = Vec::new();
            index += 1;
            while index < count && !lines[index].trim_start().starts_with(&marker) {
                body.push(lines[index]);
                index += 1;
            }
            index += 1;
            blocks.push(preformatted_block(&body.join("\n")));
            continue;
        }
        if HR_RE.is_match(line) {
            flush_paragraph(&mut paragraph, &mut blocks, &format);
            blocks.push(json!({"type": "divider"}));
            index += 1;
            continue;
        }
        if let Some(caps) = HEADER_RE.captures(line) {
            flush_paragraph(&mut paragraph, &mut blocks, &format);
            if let Some(header) = header_block(caps.get(2).map_or("", |m| m.as_str())) {
                blocks.push(header);
            }
            index += 1;
            continue;
        }
        if line.contains('|') && index + 1 < count && TABLE_SEP_RE.is_match(lines[index + 1]) {
            flush_paragraph(&mut paragraph, &mut blocks, &format);
            let header = line.to_owned();
            let separator = lines[index + 1].to_owned();
            let mut rows = vec![header];
            index += 2;
            while index < count && lines[index].contains('|') && !lines[index].trim().is_empty() {
                rows.push(lines[index].to_owned());
                index += 1;
            }
            if let Some(table) = table_block(&rows, &separator) {
                blocks.push(table);
            } else {
                blocks.push(preformatted_block(&render_table(&rows)));
            }
            continue;
        }
        if QUOTE_RE.is_match(line) {
            flush_paragraph(&mut paragraph, &mut blocks, &format);
            let mut quote_lines = Vec::new();
            while index < count {
                let Some(caps) = QUOTE_RE.captures(lines[index]) else {
                    break;
                };
                quote_lines.push(caps.get(1).map_or("", |m| m.as_str()).to_owned());
                index += 1;
            }
            blocks.push(quote_block(&quote_lines));
            continue;
        }
        if is_list_line(line) {
            flush_paragraph(&mut paragraph, &mut blocks, &format);
            let mut items: Vec<(usize, bool, String)> = Vec::new();
            while index < count {
                if let Some(caps) = BULLET_RE.captures(lines[index]) {
                    items.push((
                        indent_level(caps.get(1).map_or("", |m| m.as_str())),
                        false,
                        caps.get(2).map_or("", |m| m.as_str()).to_owned(),
                    ));
                    index += 1;
                } else if let Some(caps) = ORDERED_RE.captures(lines[index]) {
                    items.push((
                        indent_level(caps.get(1).map_or("", |m| m.as_str())),
                        true,
                        caps.get(3).map_or("", |m| m.as_str()).to_owned(),
                    ));
                    index += 1;
                } else if !lines[index].trim().is_empty()
                    && lines[index].starts_with([' ', '\t'])
                    && !items.is_empty()
                {
                    if let Some(last) = items.last_mut() {
                        last.2.push(' ');
                        last.2.push_str(lines[index].trim());
                    }
                    index += 1;
                } else if lines[index].trim().is_empty() && !items.is_empty() {
                    let mut lookahead = index + 1;
                    while lookahead < count && lines[lookahead].trim().is_empty() {
                        lookahead += 1;
                    }
                    if lookahead < count && is_list_line(lines[lookahead]) {
                        index = lookahead;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
            blocks.push(list_block(&items));
            continue;
        }
        paragraph.push(line);
        index += 1;
    }
    flush_paragraph(&mut paragraph, &mut blocks, &format);
    if blocks.is_empty() || blocks.len() > MAX_BLOCKS {
        return None;
    }
    Some(blocks)
}

fn flush_paragraph(
    paragraph: &mut Vec<&str>,
    blocks: &mut Vec<Value>,
    format: &dyn Fn(&str) -> String,
) {
    if paragraph.is_empty() {
        return;
    }
    let text = paragraph.join("\n");
    paragraph.clear();
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let rendered = format(text);
    for chunk in split_section_text(&rendered, MAX_SECTION_TEXT) {
        blocks.push(json!({"type": "section", "text": {"type": "mrkdwn", "text": chunk}}));
    }
}

fn clamp_text_obj(mut object: Value, limit: usize) -> Value {
    let text = object
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if text.chars().count() <= limit {
        return object;
    }
    let mut clamped: String = text.chars().take(limit.saturating_sub(1)).collect();
    clamped = clamped.trim_end().to_owned();
    clamped.push('…');
    object["text"] = json!(clamped);
    object
}

/// Clamp an outbound `blocks` payload to Slack's hard limits, dropping invalid/empty blocks.
pub fn sanitize_blocks(blocks: Option<Vec<Value>>) -> Option<Vec<Value>> {
    let blocks = blocks?;
    let mut out = Vec::new();
    for block in blocks {
        let Some(object) = block.as_object() else {
            continue;
        };
        let Some(block_type) = object.get("type").and_then(Value::as_str) else {
            continue;
        };
        let mut block = block.clone();
        match block_type {
            "section" => {
                let text_obj = block.get("text").cloned();
                let has_body = block
                    .get("fields")
                    .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                    || block.get("accessory").is_some();
                if let Some(text_obj) = text_obj {
                    let text = text_obj.get("text").and_then(Value::as_str).unwrap_or("");
                    if text.trim().is_empty() && !has_body {
                        continue;
                    }
                    block["text"] = clamp_text_obj(text_obj, MAX_SECTION_TEXT);
                } else if !has_body {
                    continue;
                }
            }
            "header" => {
                let Some(text_obj) = block.get("text").cloned() else {
                    continue;
                };
                let text = text_obj.get("text").and_then(Value::as_str).unwrap_or("");
                if text.trim().is_empty() {
                    continue;
                }
                block["text"] = clamp_text_obj(text_obj, MAX_HEADER_TEXT);
            }
            "context" => {
                let elements = block
                    .get("elements")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if elements.is_empty() {
                    continue;
                }
                let clamped: Vec<Value> = elements
                    .into_iter()
                    .map(|element| {
                        let is_text = element
                            .get("type")
                            .and_then(Value::as_str)
                            .is_some_and(|kind| matches!(kind, "mrkdwn" | "plain_text"));
                        if is_text {
                            clamp_text_obj(element, MAX_SECTION_TEXT)
                        } else {
                            element
                        }
                    })
                    .collect();
                block["elements"] = Value::Array(clamped);
            }
            "rich_text" | "actions" | "context_actions" => {
                let empty = block
                    .get("elements")
                    .and_then(Value::as_array)
                    .is_none_or(|items| items.is_empty());
                if empty {
                    continue;
                }
            }
            "table" => {
                let empty = block
                    .get("rows")
                    .and_then(Value::as_array)
                    .is_none_or(|rows| rows.is_empty());
                if empty {
                    continue;
                }
                if let Some(settings) = block.get("column_settings").and_then(Value::as_array) {
                    let needs_fix = settings.iter().any(|entry| !entry.is_object());
                    if needs_fix {
                        let mut fixed: Vec<Value> = settings
                            .iter()
                            .map(|entry| {
                                if entry.is_object() {
                                    entry.clone()
                                } else {
                                    json!({})
                                }
                            })
                            .collect();
                        while fixed
                            .last()
                            .and_then(Value::as_object)
                            .is_some_and(|map| map.is_empty())
                        {
                            fixed.pop();
                        }
                        if let Some(map) = block.as_object_mut() {
                            if fixed.is_empty() {
                                map.remove("column_settings");
                            } else {
                                map.insert("column_settings".to_owned(), Value::Array(fixed));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        out.push(block);
    }
    if out.is_empty() {
        return None;
    }
    out.truncate(MAX_BLOCKS);
    Some(out)
}

/// Upstream `SlackAdapter._markdown_block_payload` (native markdown block).
pub fn markdown_block_payload(content: &str) -> Option<Vec<Value>> {
    if content.trim().is_empty() || content.chars().count() > MAX_MARKDOWN_BLOCK {
        return None;
    }
    Some(vec![json!({"type": "markdown", "text": content})])
}

/// Upstream `SlackAdapter._feedback_block`.
pub fn feedback_block() -> Value {
    json!({
        "type": "context_actions",
        "elements": [{
            "type": "feedback_buttons",
            "action_id": "hermes_feedback",
            "positive_button": {
                "text": {"type": "plain_text", "text": "Good response"},
                "accessibility_label": "Good response",
                "value": "positive"
            },
            "negative_button": {
                "text": {"type": "plain_text", "text": "Bad response"},
                "accessibility_label": "Bad response",
                "value": "negative"
            }
        }]
    })
}

/// Block Kit button element; `style` and `emoji` keys only present when set.
pub fn button(text: &str, action_id: &str, value: &str, style: &str, emoji: bool) -> Value {
    let mut text_obj = json!({"type": "plain_text", "text": text});
    if emoji {
        text_obj["emoji"] = json!(true);
    }
    let mut element = json!({"type": "button", "text": text_obj});
    if !style.is_empty() {
        element["style"] = json!(style);
    }
    element["action_id"] = json!(action_id);
    element["value"] = json!(value);
    element
}
