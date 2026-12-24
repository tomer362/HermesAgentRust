//! Lean-tail compaction helpers: deterministic summary sections, skill safety rule, stale tail
//! tool-result demotion and in-flight task restatement.
//!
//! Ported from `agent/context_compressor.py` (`_build_verbatim_user_section`,
//! `_build_recovery_footer`, `_augment_summary_lean`, `_reappend_inflight_user_task`),
//! `agent/context_compressor_tail.py` (`demote_stale_tail_tools`, `SKILL_SAFETY_RULE`,
//! `with_skill_safety_rule`) and `agent/context_compressor_tail.py::is_demoted_stub`.

use hermes_contracts::Message;

use super::handoff;
use super::marker::{elide, elision_marker_max_len, thousands};
use super::summarize::{SKILL_PRUNED_MARKER_PREFIX, result_failure_suffix, skill_pruned_marker};
use super::{
    INFLIGHT_TASK_REPLAY_HEADER, SUMMARY_END_MARKER, SYNTHETIC_USER_PREFIXES, append_anchor_index,
    authored_request_text, is_summary, template_visible_role, text_of, with_text,
};

pub const LEAN_USER_MESSAGES_HEADING: &str = "## User Messages (verbatim, newest first)";
pub const LEAN_RECOVERY_HEADING: &str = "## Context Recovery";
pub const SKILL_SAFETY_HEADING: &str = "## Skill Safety Rule";
pub const SKILL_SAFETY_RULE: &str = "## Skill Safety Rule\nA skill placeholder containing `[SKILL_PRUNED]` lost its content in context compression and is inaccessible \u{2014} reload it with skill_view(name='...') before acting on anything that depends on it. After reloading, ignore any remaining `[SKILL_PRUNED]` markers for that same skill; they are historical artifacts of earlier compactions.";
const LEAN_USER_MESSAGES_BUDGET_CHARS: usize = 24_000;
const LEAN_USER_MESSAGE_MAX_CHARS: usize = 4_000;
const MAX_PRUNED_SKILL_MARKERS: usize = 20;
const LEAN_TAIL_KEEP_TOOL_ROUNDS: usize = 6;
const LEAN_TAIL_DEMOTE_MIN_CHARS: usize = 1_500;
const SKILL_SAFETY_SUFFIX: &str = "\n\n## Skill Safety Rule\nA skill placeholder containing `[SKILL_PRUNED]` lost its content in context compression and is inaccessible \u{2014} reload it with skill_view(name='...') before acting on anything that depends on it. After reloading, ignore any remaining `[SKILL_PRUNED]` markers for that same skill; they are historical artifacts of earlier compactions.";

fn is_synthetic_user_row(content: &str) -> bool {
    let text = content.trim();
    if text.is_empty() {
        return true;
    }
    SYNTHETIC_USER_PREFIXES
        .iter()
        .any(|prefix| text.starts_with(prefix))
}

/// `_build_verbatim_user_section`: compacted region's real user messages verbatim, newest-first
/// under a character budget (straddler truncated); "" when none. Redaction is applied by the
/// caller (`augment_summary_lean`) exactly like upstream.
pub fn build_verbatim_user_section(turns: &[Message]) -> String {
    let mut collected: Vec<String> = Vec::new();
    let mut used = 0usize;
    let marker_len = elision_marker_max_len();

    for message in turns.iter().rev() {
        let Message::User { content } = message else {
            continue;
        };
        let content = super::scaffold::typed_user_text(content);
        if is_synthetic_user_row(&content) || is_summary(message) {
            continue;
        }
        let remaining = LEAN_USER_MESSAGES_BUDGET_CHARS.saturating_sub(used);
        if remaining == 0 {
            break;
        }
        let text = content.trim();
        let text_len = text.chars().count();
        if text_len > remaining && remaining <= marker_len {
            break;
        }
        let text = elide(text, LEAN_USER_MESSAGE_MAX_CHARS.min(remaining));
        used += text.chars().count();
        let quoted = format!("> {}", text.replace('\n', "\n> "));
        collected.push(quoted);
    }
    if collected.is_empty() {
        return String::new();
    }
    format!(
        "\n\n{LEAN_USER_MESSAGES_HEADING}\n{}\n(Every real user message from the compacted region, quoted verbatim. These are the user's actual words and override any paraphrase of them above.)",
        collected.join("\n\n")
    )
}

/// Remove the optional lean appendix sections (verbatim user quotes + recovery footer) from a
/// generated summary when the full lean augment would grow the transcript. Keeps the mechanical
/// anchor index and all model-authored text; used by the pre-commit anti-growth salvage path.
pub fn strip_optional_lean_sections(summary: &str) -> String {
    let mut out = summary.to_owned();
    for heading in [LEAN_USER_MESSAGES_HEADING, LEAN_RECOVERY_HEADING] {
        let marker = format!("\n\n{heading}");
        if let Some(index) = out.find(&marker) {
            // The verbatim section ends before the recovery heading when both are present.
            if heading == LEAN_USER_MESSAGES_HEADING
                && let Some(recovery) = out[index..].find(&format!("\n\n{LEAN_RECOVERY_HEADING}"))
            {
                let recovery_start = index + recovery;
                let recovery = out[recovery_start..].to_owned();
                out.truncate(index);
                out.push_str(&recovery);
            } else {
                out.truncate(index);
            }
        }
    }
    out.trim_end().to_owned()
}

/// `_build_recovery_footer`: deterministic session_search pointer to the preserved compacted
/// region; "" when no session id is available.
pub fn build_recovery_footer(session_id: &str, region_len: usize) -> String {
    if session_id.is_empty() {
        return String::new();
    }
    format!(
        "\n\n{LEAN_RECOVERY_HEADING}\nThe {region_len} compacted message(s) remain fully preserved in session history. If you need any detail this summary does not carry (exact command output, file contents, error text, earlier reasoning), recover it with: session_search(query='<keywords>', session_id='{session_id}', role_filter='user,assistant,tool', detail='full') \u{2014} do not guess at lost specifics when you can look them up."
    )
}

/// `_augment_summary_lean`: append the deterministic anchor index, verbatim user messages and
/// recovery footer exactly once. No-op in legacy tail mode (the caller gates on `TailMode`).
pub fn augment_summary_lean(
    summary: &str,
    turns: &[Message],
    session_id: &str,
    redact: fn(&str) -> String,
) -> String {
    let mut out = append_anchor_index(summary, turns, redact);
    if !out.contains(LEAN_USER_MESSAGES_HEADING) {
        let section = build_verbatim_user_section(turns);
        if !section.is_empty() {
            out.push_str(&redact(&section));
        }
    }
    if !out.contains(LEAN_RECOVERY_HEADING) {
        out.push_str(&build_recovery_footer(session_id, turns.len()));
    }
    out
}

/// `_collect_ghosted_skill_names` + `_reinject_pruned_skill_markers`: reserve skill names whose
/// `[SKILL_PRUNED]` markers must survive the summarizer.
pub fn collect_ghosted_skill_names(turns: &[Message]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut push = |name: &str| {
        if !name.is_empty() && !names.iter().any(|seen| seen == name) {
            names.push(name.to_owned());
        }
    };
    let calls = super::tool_call_map(turns);
    for message in turns {
        let text = text_of(message);
        for name in extract_pruned_skill_names(text) {
            push(&name);
        }
        if let Message::User { .. } = message
            && let Some(loaded) = skills_loaded_from_scaffold(text)
        {
            for name in loaded {
                push(&name);
            }
        }
        if let Message::Tool {
            tool_call_id,
            content,
            ..
        } = message
            && result_failure_suffix(content).is_empty()
            && !super::summarize::is_summary_stub(content)
            && !is_demoted_stub(content)
            && let Some((name, arguments)) = calls.get(tool_call_id)
            && name == "skill_view"
            && let Some(skill) = arguments
                .as_ref()
                .and_then(|arguments| arguments.get("name"))
                .and_then(serde_json::Value::as_str)
                .filter(|skill| !skill.is_empty())
        {
            push(skill);
        }
    }
    names.truncate(MAX_PRUNED_SKILL_MARKERS);
    names
}

fn extract_pruned_skill_names(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = text;
    while let Some(index) = rest.find(SKILL_PRUNED_MARKER_PREFIX) {
        let after = &rest[index + SKILL_PRUNED_MARKER_PREFIX.len()..];
        if let Some(close) = after.find(']') {
            let marker = &after[..close];
            if let Some(rest_name) = marker.split("reload with skill_view(name='").nth(1)
                && let Some(end) = rest_name.find('\'')
            {
                names.push(rest_name[..end].to_owned());
            }
            rest = &after[close + 1..];
        } else {
            break;
        }
    }
    names
}

fn skills_loaded_from_scaffold(content: &str) -> Option<Vec<String>> {
    if content.starts_with(super::scaffold::AUTO_LOAD_PREFIX) {
        let rest = content.strip_prefix(super::scaffold::AUTO_LOAD_PREFIX)?;
        let (name, _) = rest.split_once('"')?;
        return (!name.is_empty()).then(|| vec![name.to_owned()]);
    }
    let first = content.lines().next().unwrap_or("");
    if !first.starts_with("[IMPORTANT: The user has invoked the \"") {
        return None;
    }
    if first.contains(" skill bundle,") {
        return content.lines().find_map(|line| {
            line.strip_prefix("Skills loaded: ").map(|loaded| {
                loaded
                    .split(',')
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
        });
    }
    let before = first
        .split("The full skill content is loaded below.]")
        .next()?;
    let marker = "The user has invoked the \"";
    let start = before.find(marker)? + marker.len();
    let name = before[start..].split('"').next()?;
    (!name.is_empty()).then(|| vec![name.to_owned()])
}

/// `_reinject_pruned_skill_markers`: deterministically restore markers the summarizer dropped.
pub fn reinject_pruned_skill_markers(
    summary: &str,
    skill_names: &[String],
    redact: fn(&str) -> String,
) -> String {
    let missing: Vec<String> = skill_names
        .iter()
        .map(|name| skill_pruned_marker(name))
        .filter(|marker| !summary.contains(marker))
        .collect();
    if missing.is_empty() {
        return summary.to_owned();
    }
    let block = format!("\n\n## Pruned Skills\n{}", missing.join("\n"));
    format!("{summary}{}", redact(&block))
}

/// `without_skill_safety_rule`.
pub fn without_skill_safety_rule(content: &str) -> String {
    content
        .replace(SKILL_SAFETY_SUFFIX, "")
        .replace(SKILL_SAFETY_RULE, "")
}

/// `with_skill_safety_rule`: ensure exactly one copy of the Skill Safety Rule rides the
/// compacted transcript when any summary or kept row holds a `[SKILL_PRUNED:` marker. Removes
/// duplicates from kept rows and attaches the rule to the summary (callers then place the
/// summary row).
pub fn with_skill_safety_rule(summary: &str, head: &mut [Message], tail: &mut [Message]) -> String {
    for message in head.iter_mut().chain(tail.iter_mut()) {
        let text = text_of(message);
        if text.contains(SKILL_SAFETY_RULE) || text.contains(SKILL_SAFETY_SUFFIX) {
            let cleaned = without_skill_safety_rule(text);
            *message = with_text(message, cleaned);
        }
    }
    if summary.contains(SKILL_SAFETY_RULE) {
        return summary.to_owned();
    }
    let has_rule = summary.contains(SKILL_SAFETY_RULE)
        || head
            .iter()
            .chain(tail.iter())
            .any(|message| text_of(message).contains(SKILL_SAFETY_RULE));
    if has_rule {
        return summary.to_owned();
    }
    let has_marker = summary.contains(SKILL_PRUNED_MARKER_PREFIX)
        || head
            .iter()
            .chain(tail.iter())
            .any(|message| text_of(message).contains(SKILL_PRUNED_MARKER_PREFIX));
    if !has_marker {
        return summary.to_owned();
    }
    format!("{summary}{SKILL_SAFETY_SUFFIX}")
}

/// `with_pruned_row_skill_safety_rule`: attach the rule to the first row turned into a prune
/// marker when no row carries it yet.
pub fn with_pruned_row_skill_safety_rule(
    original: &[Message],
    mut pruned: Vec<Message>,
) -> Vec<Message> {
    if pruned.iter().any(|message| {
        let text = text_of(message);
        text.contains(SKILL_SAFETY_RULE) || text.contains(SKILL_SAFETY_SUFFIX)
    }) {
        return pruned;
    }
    for (before, after) in original.iter().zip(pruned.iter_mut()) {
        let content = text_of(after);
        if content.contains(SKILL_PRUNED_MARKER_PREFIX) && content != text_of(before) {
            *after = with_text(after, format!("{content}{SKILL_SAFETY_SUFFIX}"));
            break;
        }
    }
    pruned
}

/// `is_demoted_stub`: a lean-tail demotion stub or a prune stub naming its archive pointer.
pub fn is_demoted_stub(content: &str) -> bool {
    if super::archive::has_archive_pointer(content) {
        return true;
    }
    content.chars().count() < 1_000
        && content.starts_with('[')
        && content.contains(" output demoted at compaction \u{2014} ")
        && content.contains(" chars preserved in session history.")
}

fn lean_recovery_stub(tool_name: &str, content_len: usize, session_id: &str) -> String {
    let hint = if session_id.is_empty() {
        String::new()
    } else {
        format!(
            " Recover with session_search(query=..., session_id='{session_id}', role_filter='tool', detail='full')"
        )
    };
    let name = if tool_name.is_empty() {
        "tool"
    } else {
        tool_name
    };
    format!(
        "[{name} output demoted at compaction \u{2014} {} chars preserved in session history.{hint}]",
        thousands(content_len)
    )
}

/// `demote_stale_tail_tools`: replace tail tool results older than the newest six tool rounds
/// with one-line recovery stubs; skill-marker rows stay untouched. A demoted `skill_view` body
/// carries the canonical reload marker.
pub fn demote_stale_tail_tools(
    messages: &[Message],
    tail_start: usize,
    session_id: &str,
) -> (Vec<Message>, usize) {
    if tail_start >= messages.len() {
        return (messages.to_vec(), 0);
    }
    let mut rounds_seen = 0usize;
    let mut prev_idx: Option<usize> = None;
    let mut protected = std::collections::HashSet::new();
    for index in (tail_start..messages.len()).rev() {
        if !matches!(messages[index], Message::Tool { .. }) {
            continue;
        }
        if prev_idx.is_none_or(|prev| prev - index > 1) {
            rounds_seen += 1;
        }
        prev_idx = Some(index);
        if rounds_seen > LEAN_TAIL_KEEP_TOOL_ROUNDS {
            break;
        }
        protected.insert(index);
    }
    let calls = super::tool_call_map(messages);
    let mut result = messages.to_vec();
    let mut demoted = 0usize;
    for index in tail_start..messages.len() {
        let Message::Tool {
            tool_call_id,
            content,
            ..
        } = &messages[index]
        else {
            continue;
        };
        if protected.contains(&index) {
            continue;
        }
        if content.chars().count() < LEAN_TAIL_DEMOTE_MIN_CHARS
            || content.contains(SKILL_PRUNED_MARKER_PREFIX)
            || super::summarize::is_summary_stub(content)
            || is_demoted_stub(content)
        {
            continue;
        }
        let (name, arguments) = calls
            .get(tool_call_id)
            .cloned()
            .unwrap_or_else(|| (String::new(), None));
        let mut stub = lean_recovery_stub(&name, content.chars().count(), session_id);
        if name == "skill_view"
            && result_failure_suffix(content).is_empty()
            && let Some(skill) = arguments
                .as_ref()
                .and_then(|args| args.get("name"))
                .and_then(serde_json::Value::as_str)
                .filter(|skill| !skill.is_empty())
        {
            stub.push(' ');
            stub.push_str(&skill_pruned_marker(skill));
        }
        result[index] = with_text(&messages[index], stub);
        demoted += 1;
    }
    (result, demoted)
}

fn find_inflight_user_task(messages: &[Message]) -> Option<Message> {
    let last_user_idx = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, message)| {
            let wanted = match message {
                Message::User { .. } => handoff::is_real_user_turn(message),
                Message::Assistant { content, .. } => {
                    content.contains(INFLIGHT_TASK_REPLAY_HEADER)
                        && handoff::classify_summary_content(content, true)
                            == Some(handoff::SummaryShape::Merged)
                }
                _ => false,
            };
            wanted.then_some(index)
        })?;
    for message in messages[last_user_idx + 1..].iter().rev() {
        match message {
            Message::Assistant { content, .. } => {
                if !content.trim().is_empty() {
                    return None;
                }
            }
            Message::AssistantToolCalls { .. } | Message::Tool { .. } | Message::User { .. } => {
                break;
            }
        }
    }
    Some(messages[last_user_idx].clone())
}

/// `_reappend_inflight_user_task`: restate an unfinished user task after the compaction
/// handoff so `SUMMARY_PREFIX`'s latest-user rule stays actionable (e.g. a cron prompt kept in
/// the protected head).
pub fn reappend_inflight_user_task(
    mut compressed: Vec<Message>,
    original_messages: &[Message],
) -> Vec<Message> {
    let Some(inflight) = find_inflight_user_task(original_messages) else {
        return compressed;
    };
    if compressed.is_empty() {
        return compressed;
    }
    let Some(carrier_idx) = compressed
        .iter()
        .rposition(handoff::is_compaction_summary_message)
    else {
        return compressed;
    };
    if compressed[carrier_idx + 1..]
        .iter()
        .any(handoff::is_real_user_turn)
    {
        return compressed;
    }
    let carrier_text = text_of(&compressed[carrier_idx]);
    let Some((_, after_marker)) = carrier_text.split_once(SUMMARY_END_MARKER) else {
        return compressed;
    };
    if !after_marker.trim().is_empty() {
        return compressed;
    }
    let raw_content = match &inflight {
        Message::User { content } => content.as_str(),
        Message::Assistant { content, .. } => content.as_str(),
        _ => return compressed,
    };
    let task_text = super::scaffold::typed_user_text(&authored_request_text(raw_content));
    if task_text.trim().is_empty() {
        return compressed;
    }
    let last_visible_role = compressed.iter().rev().find_map(template_visible_role);
    if last_visible_role == Some("user") {
        let carrier = &compressed[carrier_idx];
        let restated = format!("\n\n{INFLIGHT_TASK_REPLAY_HEADER}\n{task_text}");
        compressed[carrier_idx] = with_text(carrier, format!("{carrier_text}{restated}"));
        return compressed;
    }
    compressed.push(Message::User {
        content: format!("{INFLIGHT_TASK_REPLAY_HEADER}\n{task_text}"),
    });
    compressed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compaction::{HISTORICAL_TASK_HEADING, SUMMARY_PREFIX};
    use serde_json::json;

    #[test]
    fn verbatim_user_section_quotes_typed_users_newest_first_and_skips_synthetic() {
        let turns = vec![
            Message::User {
                content: "first question".into(),
            },
            Message::User {
                content: "[System: generated notice]".into(),
            },
            Message::Assistant {
                content: "answer".into(),
                reasoning: Vec::new(),
            },
            Message::User {
                content: "second\nquestion".into(),
            },
        ];
        let section = build_verbatim_user_section(&turns);
        assert!(section.starts_with(&format!("\n\n{LEAN_USER_MESSAGES_HEADING}\n")));
        let second = section.find("> second\n> question").unwrap();
        let first = section.find("> first question").unwrap();
        assert!(second < first, "newest first: {section}");
        assert!(!section.contains("generated notice"));
        assert!(build_verbatim_user_section(&[]).is_empty());
    }

    #[test]
    fn verbatim_user_budget_uses_marker_and_redaction_happens_in_augment() {
        let turns = vec![Message::User {
            content: "q".repeat(30_000),
        }];
        let section = build_verbatim_user_section(&turns);
        assert!(section.contains("HERMES-CONTEXT-COMPRESSION:"));
        let mut turn = turns;
        turn[0] = Message::User {
            content: "SECRET task".into(),
        };
        let augmented = augment_summary_lean("summary", &turn, "sess-1", |text| {
            text.replace("SECRET", "[REDACTED]")
        });
        assert!(augmented.contains("[REDACTED] task"));
        assert!(!augmented.contains("SECRET"));
        assert!(augmented.contains(LEAN_RECOVERY_HEADING));
        assert!(augmented.contains("session_id='sess-1'"));
        // Calling again does not duplicate sections.
        let twice = augment_summary_lean(&augmented, &turn, "sess-1", |text| text.to_owned());
        assert_eq!(twice.matches(LEAN_USER_MESSAGES_HEADING).count(), 1);
        assert_eq!(twice.matches(LEAN_RECOVERY_HEADING).count(), 1);
    }

    #[test]
    fn strip_optional_lean_sections_keeps_anchor_and_model_text() {
        let full = format!(
            "MODEL BODY\n\n## Anchor Index (mechanically extracted, exact)\nfiles: a.rs\n\n{LEAN_USER_MESSAGES_HEADING}\n> q\n\n{LEAN_RECOVERY_HEADING}\nrecover"
        );
        let stripped = strip_optional_lean_sections(&full);
        assert!(stripped.contains("MODEL BODY"));
        assert!(stripped.contains("## Anchor Index"));
        assert!(!stripped.contains(LEAN_USER_MESSAGES_HEADING));
        assert!(!stripped.contains(LEAN_RECOVERY_HEADING));
        // Recovery-only summary drops just the footer; plain summaries are unchanged.
        let recovery_only = format!("BODY\n\n{LEAN_RECOVERY_HEADING}\nfooter");
        assert_eq!(strip_optional_lean_sections(&recovery_only), "BODY");
        assert_eq!(strip_optional_lean_sections("BODY"), "BODY");
    }

    #[test]
    fn ghosted_skill_names_are_collected_and_reinjected_once() {
        let turns = vec![
            Message::AssistantToolCalls {
                calls: vec![hermes_contracts::ToolCall {
                    id: "c1".into(),
                    name: "skill_view".into(),
                    arguments: json!({"name": "pdf"}),
                }],
                content: None,
                reasoning: Vec::new(),
            },
            Message::Tool {
                tool_call_id: "c1".into(),
                content: format!("# PDF instructions {}", "x".repeat(400)),
                effect_disposition: None,
            },
            Message::User {
                content: format!(
                    "{SKILL_PRUNED_MARKER_PREFIX} content lost in compression; reload with skill_view(name='work')]"
                ),
            },
        ];
        let names = collect_ghosted_skill_names(&turns);
        assert_eq!(names, ["pdf", "work"]);
        let summary = reinject_pruned_skill_markers("MODEL SUMMARY", &names, str::to_owned);
        assert!(summary.contains(&skill_pruned_marker("pdf")));
        assert!(summary.contains(&skill_pruned_marker("work")));
        assert!(summary.contains("## Pruned Skills"));
        let again = reinject_pruned_skill_markers(&summary, &names, str::to_owned);
        assert_eq!(again, summary);
    }

    #[test]
    fn recovery_footer_is_empty_without_session_id() {
        assert!(build_recovery_footer("", 3).is_empty());
        let footer = build_recovery_footer("s", 12);
        assert!(footer.contains("The 12 compacted message(s) remain fully preserved"));
        assert!(footer.contains("session_search(query='<keywords>', session_id='s'"));
    }

    #[test]
    fn skill_safety_rule_rides_once_when_pruned_markers_exist() {
        let marker = format!(
            "{SKILL_PRUNED_MARKER_PREFIX} content lost in compression; reload with skill_view(name='pdf')]"
        );
        let mut head = vec![Message::Assistant {
            content: format!("[read_file] x {SKILL_SAFETY_RULE}"),
            reasoning: Vec::new(),
        }];
        let mut tail = vec![Message::Tool {
            tool_call_id: "c".into(),
            content: marker.clone(),
            effect_disposition: None,
        }];
        let summary = with_skill_safety_rule("summary", &mut head, &mut tail);
        assert!(summary.contains(SKILL_SAFETY_RULE));
        assert!(!text_of(&head[0]).contains(SKILL_SAFETY_RULE));
        let again = with_skill_safety_rule(&summary, &mut head, &mut tail);
        assert_eq!(again.matches(SKILL_SAFETY_RULE).count(), 1);
        assert!(!with_skill_safety_rule("plain", &mut [], &mut []).contains(SKILL_SAFETY_RULE));
    }

    #[test]
    fn stale_tail_tools_demote_to_recovery_stubs_and_skill_view_keeps_marker() {
        let mut messages = vec![Message::User {
            content: "go".into(),
        }];
        let mut calls = Vec::new();
        for index in 0..8 {
            let id = format!("c{index}");
            let name = if index == 0 { "skill_view" } else { "terminal" };
            calls.push(hermes_contracts::ToolCall {
                id: id.clone(),
                name: name.into(),
                arguments: if name == "skill_view" {
                    json!({"name": "pdf"})
                } else {
                    json!({"command": "ls"})
                },
            });
            messages.push(Message::AssistantToolCalls {
                calls: vec![calls.last().unwrap().clone()],
                content: None,
                reasoning: Vec::new(),
            });
            messages.push(Message::Tool {
                tool_call_id: id,
                content: "x".repeat(2_000),
                effect_disposition: None,
            });
        }
        let (demoted, count) = demote_stale_tail_tools(&messages, 1, "sess");
        assert_eq!(count, 2);
        assert!(text_of(&demoted[2]).contains("[skill_view output demoted at compaction"));
        assert!(text_of(&demoted[2]).contains("session_id='sess'"));
        assert!(text_of(&demoted[2]).contains(SKILL_PRUNED_MARKER_PREFIX));
        assert!(is_demoted_stub(text_of(&demoted[2])));
        // Newest six rounds stay intact.
        assert_eq!(text_of(demoted.last().unwrap()).chars().count(), 2_000);
        // Re-running is a no-op for already-demoted rows.
        let (again, count) = demote_stale_tail_tools(&demoted, 1, "sess");
        assert_eq!(count, 0);
        assert_eq!(again, demoted);
    }

    #[test]
    fn reappend_inflight_task_restates_unfinished_head_request() {
        let head_prompt = Message::User {
            content: "run the nightly report".into(),
        };
        let compressed = vec![
            head_prompt.clone(),
            Message::Assistant {
                content: format!(
                    "{SUMMARY_PREFIX}\n{HISTORICAL_TASK_HEADING}\nUser asked: 'nightly report'\n\n{SUMMARY_END_MARKER}"
                ),
                reasoning: Vec::new(),
            },
        ];
        let original = vec![
            head_prompt,
            Message::Tool {
                tool_call_id: "c1".into(),
                content: "partial".into(),
                effect_disposition: None,
            },
        ];
        let out = reappend_inflight_user_task(compressed, &original);
        assert_eq!(out.len(), 3);
        let Message::User { content } = out.last().unwrap() else {
            panic!("replay row");
        };
        assert!(content.starts_with(INFLIGHT_TASK_REPLAY_HEADER));
        assert!(content.contains("run the nightly report"));

        // Completed assistant answer: nothing is replayed.
        let completed = vec![
            Message::User {
                content: "finish".into(),
            },
            Message::Assistant {
                content: "finished".into(),
                reasoning: Vec::new(),
            },
        ];
        let compressed = vec![Message::User {
            content: format!(
                "{SUMMARY_PREFIX}\n{HISTORICAL_TASK_HEADING}\nNone\n\n{SUMMARY_END_MARKER}"
            ),
        }];
        let out = reappend_inflight_user_task(compressed.clone(), &completed);
        assert_eq!(out, compressed);
        // Real user turn after handoff wins: no restatement.
        let with_user = vec![
            Message::User {
                content: format!(
                    "{SUMMARY_PREFIX}\n{HISTORICAL_TASK_HEADING}\nNone\n\n{SUMMARY_END_MARKER}"
                ),
            },
            Message::User {
                content: "new ask".into(),
            },
        ];
        assert_eq!(
            reappend_inflight_user_task(with_user.clone(), &completed),
            with_user
        );
    }
}
