//! Argument parsing and history splitting for manual `/compress`
//! (`hermes_cli/partial_compress.py`, `agent/conversation_compression_manual.py`).

use hermes_contracts::Message;

pub const AGGRESSIVE_UNSUPPORTED: &str = "--aggressive is not supported; use '/compress here [N]' to keep only recent exchanges, or /undo to drop turns.";
pub const DEFAULT_KEEP_LAST: usize = 2;
pub const MAX_KEEP_LAST: usize = 100;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompressRequest {
    pub preview: bool,
    pub aggressive: bool,
    pub partial: bool,
    pub keep_last: usize,
    pub focus_topic: Option<String>,
}

impl CompressRequest {
    pub fn keep_last_or_default(&self) -> usize {
        if self.keep_last == 0 {
            DEFAULT_KEEP_LAST
        } else {
            self.keep_last
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PreviewReport {
    pub head_count: usize,
    pub tail_count: usize,
    pub total: usize,
    pub partial: bool,
    pub lines: Vec<String>,
}

fn coerce_keep(value: &str) -> usize {
    value.parse::<i64>().map_or(DEFAULT_KEEP_LAST, |number| {
        number.clamp(1, MAX_KEEP_LAST as i64) as usize
    })
}

fn parse_partial(raw: &str) -> (bool, usize, Option<String>) {
    let text = raw.trim();
    if text.is_empty() {
        return (false, DEFAULT_KEEP_LAST, None);
    }
    let lowered = text.to_lowercase();
    let (lowered, text) = if lowered.starts_with("up to ") {
        let text = text["up to ".len()..].to_owned();
        (text.to_lowercase(), text)
    } else {
        (lowered, text.to_owned())
    };
    let tokens: Vec<&str> = lowered.split_whitespace().collect();
    let head = tokens.first().copied().unwrap_or("");
    if head == "here" {
        let keep = tokens
            .get(1)
            .map_or(DEFAULT_KEEP_LAST, |value| coerce_keep(value));
        return (true, keep, None);
    }
    if matches!(head, "--keep" | "-k") && tokens.len() >= 2 {
        return (true, coerce_keep(tokens[1]), None);
    }
    if let Some(value) = head.strip_prefix("--keep=") {
        return (true, coerce_keep(value), None);
    }
    (false, DEFAULT_KEEP_LAST, (!text.is_empty()).then_some(text))
}

pub fn parse_compress_args(raw: &str) -> CompressRequest {
    let mut preview = false;
    let mut aggressive = false;
    let mut kept = Vec::new();
    for token in raw.split_whitespace() {
        match token.to_lowercase().as_str() {
            "--preview" | "--dry-run" | "--dryrun" => preview = true,
            "--aggressive" => aggressive = true,
            _ => kept.push(token),
        }
    }
    let (partial, keep_last, focus_topic) = parse_partial(&kept.join(" "));
    CompressRequest {
        preview,
        aggressive,
        partial,
        keep_last,
        focus_topic,
    }
}

pub fn split_history_for_partial(
    history: &[Message],
    keep_last: usize,
) -> (Vec<Message>, Vec<Message>) {
    let keep_last = keep_last.max(1);
    if history.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut boundary = None;
    let mut seen = 0usize;
    for (index, message) in history.iter().enumerate().rev() {
        if matches!(message, Message::User { .. }) {
            boundary = Some(index);
            seen += 1;
            if seen >= keep_last {
                break;
            }
        }
    }
    match boundary {
        Some(index) if index > 0 => (history[..index].to_vec(), history[index..].to_vec()),
        _ => (history.to_vec(), Vec::new()),
    }
}

fn message_role(message: &Message) -> &'static str {
    match message {
        Message::User { .. } => "user",
        Message::Assistant { .. } | Message::AssistantToolCalls { .. } => "assistant",
        Message::Tool { .. } => "tool",
    }
}

fn merge_text(previous: &Message, next: &Message) -> Message {
    let next_text = match next {
        Message::User { content }
        | Message::Assistant { content, .. }
        | Message::Tool { content, .. } => content.as_str(),
        Message::AssistantToolCalls { content, .. } => content.as_deref().unwrap_or(""),
    };
    let combined = |first: &str| {
        if first.is_empty() {
            next_text.to_owned()
        } else if next_text.is_empty() {
            first.to_owned()
        } else {
            format!("{first}\n\n{next_text}")
        }
    };
    match previous {
        Message::User { content } => Message::User {
            content: combined(content),
        },
        Message::Assistant { content, reasoning } => Message::Assistant {
            content: combined(content),
            reasoning: reasoning.clone(),
        },
        Message::AssistantToolCalls {
            calls,
            content,
            reasoning,
        } => Message::AssistantToolCalls {
            calls: calls.clone(),
            content: Some(combined(content.as_deref().unwrap_or(""))),
            reasoning: reasoning.clone(),
        },
        Message::Tool {
            tool_call_id,
            content,
            effect_disposition,
        } => Message::Tool {
            tool_call_id: tool_call_id.clone(),
            content: combined(content),
            effect_disposition: *effect_disposition,
        },
    }
}

/// `rejoin_compressed_head_and_tail`: defend the seam's user/assistant alternation.
pub fn rejoin_compressed_head_and_tail(
    compressed_head: Vec<Message>,
    tail: Vec<Message>,
) -> Vec<Message> {
    if tail.is_empty() {
        return compressed_head;
    }
    if compressed_head.is_empty() {
        return tail;
    }
    let mut head = compressed_head;
    let mut rest = tail;
    let last = head.last().expect("nonempty");
    let first = rest.first().expect("nonempty");
    let last_role = message_role(last);
    let first_role = message_role(first);
    if last_role == first_role && matches!(last_role, "user" | "assistant") {
        let merged = merge_text(last, first);
        *head.last_mut().expect("nonempty") = merged;
        rest.remove(0);
    }
    head.extend(rest);
    head
}

pub fn preview_report(
    history: &[Message],
    partial: bool,
    keep_last: usize,
    focus_topic: Option<&str>,
    approx_tokens: u64,
) -> PreviewReport {
    let total = history.len();
    let (head, tail) = if partial {
        split_history_for_partial(history, keep_last)
    } else {
        (history.to_vec(), Vec::new())
    };
    let effective_partial = partial && !tail.is_empty();
    let mut lines = vec![
        "Preview — no changes made.".to_owned(),
        format!(
            "Would compress {} of {total} message(s) (~{} tokens currently in context).",
            head.len(),
            crate::slash::thousands(i64::try_from(approx_tokens).unwrap_or(i64::MAX))
        ),
    ];
    if effective_partial {
        lines.push(format!(
            "Boundary: keeping the last {keep_last} exchange(s) ({} message(s)) verbatim.",
            tail.len()
        ));
    } else if partial {
        lines.push(
            "Boundary: 'here' split would keep everything — falling back to full compression."
                .to_owned(),
        );
    }
    if let Some(focus) = focus_topic {
        lines.push(format!("Focus topic: \"{focus}\""));
    }
    lines.push("Run the command again without --preview to apply.".to_owned());
    PreviewReport {
        head_count: head.len(),
        tail_count: tail.len(),
        total,
        partial: effective_partial,
        lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> Vec<Message> {
        let mut out = Vec::new();
        for index in 0..4 {
            out.push(Message::User {
                content: format!("u{index}"),
            });
            out.push(Message::Assistant {
                content: format!("a{index}"),
                reasoning: Vec::new(),
            });
        }
        out
    }

    #[test]
    fn parses_flags_anywhere_and_partial_forms() {
        let request = parse_compress_args("here 3 --preview");
        assert!(request.preview && request.partial);
        assert_eq!(request.keep_last, 3);
        let request = parse_compress_args("focus topic --dry-run");
        assert!(request.preview && !request.partial);
        assert_eq!(request.focus_topic.as_deref(), Some("focus topic"));
        let request = parse_compress_args("up to here 999");
        assert!(request.partial && request.keep_last == 100);
        assert!(parse_compress_args("here --aggressive").aggressive);
        assert_eq!(parse_compress_args("here nope").keep_last, 2);
        assert_eq!(parse_compress_args("--keep=4").keep_last, 4);
    }

    #[test]
    fn partial_split_keeps_last_exchanges_and_rejoins_alternation() {
        let history = history();
        let (head, tail) = split_history_for_partial(&history, 2);
        assert_eq!(head.len(), 4);
        assert_eq!(tail.len(), 4);
        let summary = vec![Message::Assistant {
            content: "summary".to_owned(),
            reasoning: Vec::new(),
        }];
        let joined = rejoin_compressed_head_and_tail(summary, tail);
        assert_eq!(joined.len(), 5);
        assert_eq!(message_role(&joined[0]), "assistant");
        assert_eq!(message_role(&joined[1]), "user");
        let flat = vec![Message::User {
            content: "summary".to_owned(),
        }];
        let joined = rejoin_compressed_head_and_tail(flat, history[4..].to_vec());
        assert_eq!(joined.len(), 4);
        assert_eq!(
            match &joined[0] {
                Message::User { content } => content.as_str(),
                _ => "",
            },
            "summary\n\nu2"
        );
    }

    #[test]
    fn preview_lines_match_the_shared_report() {
        let report = preview_report(&history(), true, 1, Some("auth"), 9000);
        assert_eq!(report.head_count, 6);
        assert_eq!(report.tail_count, 2);
        assert!(report.partial);
        assert_eq!(report.lines[0], "Preview — no changes made.");
        assert_eq!(
            report.lines[1],
            "Would compress 6 of 8 message(s) (~9,000 tokens currently in context)."
        );
        assert!(report.lines[2].contains("keeping the last 1 exchange(s) (2 message(s))"));
        assert!(report.lines[3].contains("Focus topic: \"auth\""));
        let fallback = preview_report(&history(), true, 99, None, 10);
        assert!(!fallback.partial);
        assert!(fallback.lines[2].contains("falling back to full compression"));
    }
}
