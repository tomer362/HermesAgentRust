//! Pre-compression tool-result pruning helpers from `agent/context_compressor_prune.py`:
//! unread head/tail excerpts and the protected-tail pressure demotion pass (Pass 4).

use std::collections::{HashMap, HashSet};

use hermes_contracts::Message;
use serde_json::Value;

use super::{
    CompactionPolicy, PRUNE_MIN_CHARS, budget_tokens, is_demotable_text, is_protected_skill_row,
    media, summarize, tool_call_map,
};

pub const PRESSURE_KEEP_RECENT_MESSAGES: usize = 3;
pub const UNREAD_STUB_EXCERPT_CHARS: usize = 600;
const UNREAD_EXCERPT_MARKER: &str = "the full output was demoted unread; its first";

/// `is_unread_excerpt`: a row already carrying the unread head/tail excerpt.
pub fn is_unread_excerpt(content: &str) -> bool {
    content.contains(UNREAD_EXCERPT_MARKER)
}

/// `tool_output_text`: the text a tool result shows the model (JSON envelopes unwrapped).
pub fn tool_output_text(tool_name: &str, content: &str) -> String {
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

/// `unread_excerpt_stub`: a one-line summary plus bounded head/tail excerpt so the model can
/// page output it has not read yet instead of re-running a side-effecting call.
pub fn unread_excerpt_stub(
    tool_name: &str,
    arguments: Option<&Value>,
    content: &str,
    summary: &str,
) -> String {
    let output_text = tool_output_text(tool_name, content);
    let chars: Vec<char> = output_text.chars().collect();
    if chars.len() <= UNREAD_STUB_EXCERPT_CHARS * 2 {
        return summary.to_owned();
    }
    let head: String = chars[..UNREAD_STUB_EXCERPT_CHARS].iter().collect();
    let tail: String = chars[chars.len() - UNREAD_STUB_EXCERPT_CHARS..]
        .iter()
        .collect();
    let _ = arguments;
    format!(
        "{summary} \u{2014} the full output was demoted unread; its first {} and last {} chars follow. Re-read the rest from the source (or page it with a narrower command) rather than re-running this call.\n--- begin excerpt ---\n{head}\n--- end of head / start of tail ---\n{tail}\n--- end excerpt ---",
        thousands(UNREAD_STUB_EXCERPT_CHARS),
        thousands(UNREAD_STUB_EXCERPT_CHARS),
    )
}

fn thousands(value: usize) -> String {
    super::marker::thousands(value)
}

fn demotable_at_floor(content: &str, min_prune_chars: usize) -> bool {
    let floor = min_prune_chars.max(PRUNE_MIN_CHARS);
    char_len(content) > floor
        && content != super::PRUNED_TOOL_PLACEHOLDER
        && is_demotable_text(content)
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn summary_or_generic(tool_name: &str, args: Option<&Value>, content: &str) -> String {
    summarize::summarize_tool_result(tool_name, args, content).unwrap_or_else(|| {
        format!(
            "[{tool_name}] ({} chars result)",
            thousands(char_len(content))
        )
    })
}

/// `_demote_tool_result_at`: replace one tool result with its one-line summary (or strip
/// images). Returns true when the row changed.
pub fn demote_tool_result_at(
    result: &mut [Message],
    index: usize,
    calls: &HashMap<String, (String, Option<Value>)>,
    min_prune_chars: usize,
    protected_skills: Option<&HashSet<String>>,
) -> bool {
    let Message::Tool { content, .. } = &result[index] else {
        return false;
    };
    if media::tool_content_has_images(content) {
        let Some(stripped) = media::strip_images_from_tool_content(content) else {
            return false;
        };
        if let Message::Tool { content, .. } = &mut result[index] {
            *content = stripped;
        }
        return true;
    }
    if !demotable_at_floor(content, min_prune_chars) {
        return false;
    }
    let Message::Tool { tool_call_id, .. } = &result[index] else {
        return false;
    };
    let (tool_name, tool_args) = calls
        .get(tool_call_id)
        .cloned()
        .unwrap_or_else(|| ("unknown".to_owned(), None));
    if is_protected_skill_row(
        &tool_name,
        tool_args.as_ref(),
        protected_skills.unwrap_or(&HashSet::new()),
    ) {
        return false;
    }
    let summary = summary_or_generic(&tool_name, tool_args.as_ref(), content);
    if let Message::Tool { content, .. } = &mut result[index] {
        *content = summary;
    }
    true
}

/// `_demote_unread_at`: keep a head/tail excerpt for an unread pending-round row; rows whose
/// excerpt cannot shrink fall back to the ordinary one-line stub.
pub fn demote_unread_at(
    result: &mut [Message],
    index: usize,
    calls: &HashMap<String, (String, Option<Value>)>,
    min_prune_chars: usize,
    protected_skills: Option<&HashSet<String>>,
) -> bool {
    let Message::Tool {
        tool_call_id,
        content,
        ..
    } = &result[index]
    else {
        return false;
    };
    if is_unread_excerpt(content) {
        return false;
    }
    let (tool_name, tool_args) = calls
        .get(tool_call_id)
        .cloned()
        .unwrap_or_else(|| ("unknown".to_owned(), None));
    if demotable_at_floor(content, min_prune_chars)
        && !is_protected_skill_row(
            &tool_name,
            tool_args.as_ref(),
            protected_skills.unwrap_or(&HashSet::new()),
        )
    {
        let summary = summary_or_generic(&tool_name, tool_args.as_ref(), content);
        let excerpt = unread_excerpt_stub(&tool_name, tool_args.as_ref(), content, &summary);
        if excerpt.chars().count() < content.chars().count() {
            if let Message::Tool { content, .. } = &mut result[index] {
                *content = excerpt;
            }
            return true;
        }
    }
    demote_tool_result_at(result, index, calls, min_prune_chars, protected_skills)
}

fn in_range(index: usize, range: Option<(usize, usize)>) -> bool {
    range.is_some_and(|(start, end)| index >= start && index < end)
}

fn protected_region_tokens(result: &[Message], start: usize) -> u64 {
    (start..result.len())
        .map(|i| budget_tokens(&result[i]))
        .sum()
}

/// `_pressure_demote_tail`: Pass 4 demotes tool-result bodies inside the protected tail when the
/// tail alone exceeds the soft budget, keeping a short recent floor and the spared pending
/// round verbatim.
pub fn pressure_demote_tail(
    result: &mut [Message],
    prune_boundary: usize,
    protect_tail_tokens: u64,
    policy: &CompactionPolicy,
    calls: &HashMap<String, (String, Option<Value>)>,
    min_prune_chars: usize,
    spared: Option<(usize, usize)>,
) -> usize {
    if result.is_empty() {
        return 0;
    }
    let soft_ceiling = policy.tail_soft_ceiling(protect_tail_tokens);
    let start = prune_boundary.min(result.len());
    let demote_end = result
        .len()
        .saturating_sub(PRESSURE_KEEP_RECENT_MESSAGES.min(result.len()));
    let pending_round = super::pending_tool_round(result);
    if demote_end <= prune_boundary || protected_region_tokens(result, start) <= soft_ceiling {
        return 0;
    }
    let mut demoted = 0usize;
    let shrink_at = |result: &mut [Message], index: usize| -> bool {
        if in_range(index, spared) {
            return false;
        }
        if in_range(index, pending_round) {
            demote_unread_at(result, index, calls, min_prune_chars, None)
        } else {
            demote_tool_result_at(result, index, calls, min_prune_chars, None)
        }
    };
    for index in start..demote_end {
        if shrink_at(result, index) {
            demoted += 1;
        }
        if protected_region_tokens(result, start) <= soft_ceiling {
            break;
        }
    }
    if protected_region_tokens(result, start) > soft_ceiling {
        let last_tool = result
            .iter()
            .rposition(|message| matches!(message, Message::Tool { .. }));
        for index in start..result.len() {
            if Some(index) == last_tool {
                continue;
            }
            if shrink_at(result, index) {
                demoted += 1;
            }
        }
        if let Some(last_tool) = last_tool
            && !in_range(last_tool, spared)
            && last_tool >= prune_boundary
            && protected_region_tokens(result, start) > soft_ceiling
            && shrink_at(result, last_tool)
        {
            demoted += 1;
        }
    }
    demoted
}

/// Recompute the tool-call map (exposed for callers that build a fresh map before pruning).
pub fn calls_for(messages: &[Message]) -> HashMap<String, (String, Option<Value>)> {
    tool_call_map(messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compaction::{CompactionPolicy, prune_old_tool_results};
    use hermes_contracts::ToolCall;
    use serde_json::json;

    #[test]
    fn unread_excerpt_keeps_head_and_tail_and_unwraps_terminal_envelopes() {
        let body = (1..=500)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let content = json!({"output": body, "exit_code": 0}).to_string();
        let summary = "[terminal] ran `x` -> exit 0, 500 lines output";
        let excerpt = unread_excerpt_stub(
            "terminal",
            Some(&json!({"command": "x"})),
            &content,
            summary,
        );
        assert!(excerpt.starts_with(summary));
        assert!(excerpt.contains("first 600 and last 600 chars follow"));
        assert!(excerpt.contains("line 1\nline 2"));
        assert!(excerpt.contains("line 500"));
        assert!(excerpt.contains("--- begin excerpt ---"));
        assert!(excerpt.contains("--- end excerpt ---"));
        assert!(is_unread_excerpt(&excerpt));
        // Short output takes just the ordinary summary.
        assert_eq!(
            unread_excerpt_stub("terminal", None, "short", summary),
            summary
        );
    }

    #[test]
    fn pressure_pass_demotes_tail_bodies_to_excerpts_and_stubs() {
        let policy = CompactionPolicy {
            context_length: 4_000,
            protect_last_n: 20,
            ..CompactionPolicy::default()
        };
        let mut messages = vec![Message::User {
            content: "go".into(),
        }];
        let mut calls = HashMap::new();
        for index in 0..4 {
            let id = format!("c{index}");
            messages.push(Message::AssistantToolCalls {
                calls: vec![ToolCall {
                    id: id.clone(),
                    name: "terminal".into(),
                    arguments: json!({"command": format!("cmd {index}")}),
                }],
                content: None,
                reasoning: Vec::new(),
            });
            calls.insert(
                id.clone(),
                (
                    "terminal".into(),
                    Some(json!({"command": format!("cmd {index}")})),
                ),
            );
            let output = (0..300)
                .map(|line| format!("line {line} of output {index}"))
                .collect::<Vec<_>>()
                .join("\n");
            messages.push(Message::Tool {
                tool_call_id: id,
                content: json!({"output": output, "exit_code": 0}).to_string(),
                effect_disposition: None,
            });
        }
        messages.push(Message::User {
            content: "latest".into(),
        });
        let spared = super::super::spared_pending_tool_round(&messages, &policy);
        let before = protected_region_tokens(&messages, 1);
        let demoted = pressure_demote_tail(
            &mut messages,
            1,
            policy.tail_token_budget(),
            &policy,
            &calls,
            PRUNE_MIN_CHARS,
            spared,
        );
        assert!(demoted > 0);
        assert!(protected_region_tokens(&messages, 1) < before);
        // The newest tool body is still present (recent floor / no spare needed at this size).
        assert!(messages.iter().any(|message| matches!(message, Message::Tool { content, .. } if content.contains("line 0 of output 3"))));
        assert!(messages.iter().any(|message| matches!(message, Message::Tool { content, .. } if is_unread_excerpt(content) || content.starts_with("[terminal]"))));
    }

    #[test]
    fn pressure_pass_is_a_no_op_when_under_soft_ceiling() {
        let policy = CompactionPolicy::default();
        let mut messages = vec![Message::Tool {
            tool_call_id: "c".into(),
            content: "x".repeat(2_000),
            effect_disposition: None,
        }];
        let before = messages.clone();
        let calls = calls_for(&messages);
        let demoted = pressure_demote_tail(
            &mut messages,
            0,
            policy.tail_token_budget(),
            &policy,
            &calls,
            PRUNE_MIN_CHARS,
            None,
        );
        assert_eq!(demoted, 0);
        assert_eq!(messages, before);
    }

    #[test]
    fn prune_old_tool_results_invokes_pressure_demotion() {
        let policy = CompactionPolicy {
            context_length: 1_000,
            protect_first_n: 0,
            protect_last_n: 20,
            ..CompactionPolicy::default()
        };
        let mut messages = vec![Message::User {
            content: "go".into(),
        }];
        for index in 0..5 {
            let id = format!("c{index}");
            messages.push(Message::AssistantToolCalls {
                calls: vec![ToolCall {
                    id: id.clone(),
                    name: "terminal".into(),
                    arguments: json!({"command": format!("cmd {index}")}),
                }],
                content: None,
                reasoning: Vec::new(),
            });
            messages.push(Message::Tool {
                tool_call_id: id,
                content: "x".repeat(2_000),
                effect_disposition: None,
            });
        }
        messages.push(Message::User {
            content: "latest".into(),
        });
        prune_old_tool_results(&mut messages, &policy);
        assert!(messages.iter().any(|message| matches!(message, Message::Tool { content, .. } if content.starts_with("[terminal]") || is_unread_excerpt(content))));
    }
}
