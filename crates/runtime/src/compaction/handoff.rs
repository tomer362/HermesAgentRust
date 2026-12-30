//! Compaction handoff classification and the sole-reference-handoff drive check.
//!
//! Port of `session_rules/turns.py` (`classify_summary_content`, `is_real_user_turn`) and
//! `agent/context_compressor_handoff_drive.py`
//! (`reference_handoff_would_drive_next_model_call`). A reference-only handoff placed after a
//! completed assistant reply must never become the active turn by itself.

use hermes_contracts::Message;

use super::{
    HANDOFF_MARKER_PREFIX, HISTORICAL_SUMMARY_PREFIXES, HISTORICAL_TASK_HEADING,
    LEGACY_ACTIVE_TASK_HEADING, LEGACY_SUMMARY_PREFIX, MERGED_SUMMARY_DELIMITER, SUMMARY_PREFIX,
    SYNTHETIC_USER_PREFIXES, is_blank_user, is_summary, strip_handoff,
};

/// Synthetic continuation marker upstream appends when no human turn survived compaction.
pub const COMPRESSION_CONTINUATION_USER_CONTENT: &str = "Continue from the compressed conversation context above. This marker exists because no human user turn was available.";
const LEGACY_COMPRESSION_CONTINUATION_USER_CONTENT: &str = "Continue from the compressed conversation context above. This marker exists because the compacted transcript contained no preserved user turn.";
const PARAPHRASED_HANDOFF_WINDOW_CHARS: usize = 400;
const PARAPHRASED_HANDOFF_TOKENS: [&str; 2] = ["compacted", "handoff"];
const EXTRA_SYNTHETIC_PREFIXES: [&str; 3] = [
    "[IMPORTANT: Background process ",
    "[max iterations summary request]",
    "[length continuation",
];

/// How a message's content relates to a compaction summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SummaryShape {
    /// The whole message is a handoff.
    Standalone,
    /// Preserved prior-tail content + delimiter + summary body.
    Merged,
}

fn task_section_heading(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_end();
        line == HISTORICAL_TASK_HEADING || line == LEGACY_ACTIVE_TASK_HEADING
    })
}

fn is_paraphrased_handoff_head(text: &str) -> bool {
    if !text.starts_with(HANDOFF_MARKER_PREFIX) {
        return false;
    }
    let rest = &text[HANDOFF_MARKER_PREFIX.len()..];
    let window: String = rest
        .chars()
        .take(PARAPHRASED_HANDOFF_WINDOW_CHARS)
        .collect();
    let lower = window.to_lowercase();
    PARAPHRASED_HANDOFF_TOKENS
        .iter()
        .any(|token| lower.contains(token))
        && task_section_heading(text)
}

/// `_starts_with_summary_prefix`.
pub fn starts_with_summary_prefix(text: &str, paraphrased: bool) -> bool {
    text.starts_with(SUMMARY_PREFIX)
        || text.starts_with(LEGACY_SUMMARY_PREFIX)
        || HISTORICAL_SUMMARY_PREFIXES
            .iter()
            .any(|prefix| text.starts_with(prefix))
        || (paraphrased && is_paraphrased_handoff_head(text))
}

/// `classify_summary_content`.
pub fn classify_summary_content(content: &str, paraphrased: bool) -> Option<SummaryShape> {
    let text = content.trim_start();
    if let Some((_, after)) = text.split_once(MERGED_SUMMARY_DELIMITER) {
        return starts_with_summary_prefix(after.trim_start(), paraphrased)
            .then_some(SummaryShape::Merged);
    }
    starts_with_summary_prefix(text, paraphrased).then_some(SummaryShape::Standalone)
}

/// `is_compaction_summary_message`: a handoff row by content (metadata is absent in this
/// transcript contract).
pub fn is_compaction_summary_message(message: &Message) -> bool {
    is_summary(message)
}

/// A synthetic user-role row: summary carrier, continuation marker, scaffolding prefix, or
/// blank echo. Never counts as a human turn.
pub fn is_synthetic_user_turn(message: &Message) -> bool {
    let Message::User { content } = message else {
        return false;
    };
    if is_summary(message) || is_blank_user(message) {
        return true;
    }
    let text = content.trim();
    if text.is_empty() {
        return true;
    }
    let lower = text.to_lowercase();
    if text == COMPRESSION_CONTINUATION_USER_CONTENT
        || text == LEGACY_COMPRESSION_CONTINUATION_USER_CONTENT
        || lower.starts_with("continue from the compressed conversation context above.")
    {
        return true;
    }
    SYNTHETIC_USER_PREFIXES
        .iter()
        .chain(EXTRA_SYNTHETIC_PREFIXES.iter())
        .any(|prefix| text.starts_with(prefix))
}

/// `_is_real_user_turn`: an actionable, non-synthetic user turn.
pub fn is_real_user_turn(message: &Message) -> bool {
    matches!(message, Message::User { .. }) && !is_synthetic_user_turn(message)
}

fn handoff_carries_live_user_content(message: &Message) -> bool {
    strip_handoff(message).is_some()
}

fn merged_completed_assistant(message: &Message) -> bool {
    match message {
        Message::Assistant { content, .. } => {
            classify_summary_content(content, true) == Some(SummaryShape::Merged)
        }
        // A pending tool-call carrier is live work, never a completed standalone handoff.
        Message::AssistantToolCalls { .. } | Message::User { .. } | Message::Tool { .. } => false,
    }
}

/// `reference_handoff_would_drive_next_model_call`: True when the next model call would be
/// driven only by a reference-only handoff. Trailing tool rows or an assistant tool-call row
/// mean an in-flight exchange; a real user turn or an embedded live ask after the handoff also
/// means the handoff is not the sole driver.
pub fn reference_handoff_would_drive_next_model_call(messages: &[Message]) -> bool {
    if messages.is_empty() {
        return false;
    }
    let mut last_driving_handoff: Option<usize> = None;
    for (index, message) in messages.iter().enumerate() {
        if !is_compaction_summary_message(message) {
            continue;
        }
        let merged_completed = merged_completed_assistant(message);
        if !(handoff_carries_live_user_content(message) && !merged_completed) {
            last_driving_handoff = Some(index);
        }
    }
    let Some(last) = last_driving_handoff else {
        return false;
    };
    for message in &messages[last + 1..] {
        match message {
            Message::Tool { .. } | Message::AssistantToolCalls { .. } => return false,
            Message::User { .. } if is_real_user_turn(message) => return false,
            _ if is_compaction_summary_message(message)
                && handoff_carries_live_user_content(message) =>
            {
                return false;
            }
            _ => {}
        }
    }
    true
}

/// Text of a message that is either a real user turn or a merged in-flight handoff carrier.
pub fn is_user_originated_turn(message: &Message) -> bool {
    match message {
        Message::User { .. } => is_real_user_turn(message),
        Message::Assistant { content, .. } => {
            classify_summary_content(content, true) == Some(SummaryShape::Merged)
                && content.contains(super::INFLIGHT_TASK_REPLAY_HEADER)
        }
        _ => false,
    }
}

impl SummaryShape {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standalone => "standalone",
            Self::Merged => "merged",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compaction::{
        HISTORICAL_TASK_HEADING, MERGED_PRIOR_CONTEXT_HEADER, SUMMARY_END_MARKER, text_of,
    };
    use serde_json::json;

    fn standalone_handoff(task: &str) -> Message {
        Message::User {
            content: format!(
                "{SUMMARY_PREFIX}\n{HISTORICAL_TASK_HEADING}\nUser asked: '{task}'\n\n{SUMMARY_END_MARKER}"
            ),
        }
    }

    fn merged_carrier() -> Message {
        Message::Assistant {
            content: format!(
                "{MERGED_PRIOR_CONTEXT_HEADER}\nRefactor complete.\n\n{MERGED_SUMMARY_DELIMITER}\n{SUMMARY_PREFIX}\n{HISTORICAL_TASK_HEADING}\nUser asked: 'x'\n\n{SUMMARY_END_MARKER}"
            ),
            reasoning: Vec::new(),
        }
    }

    #[test]
    fn classifies_standalone_and_merged_content() {
        let standalone = standalone_handoff("do it");
        let Message::User { content } = &standalone else {
            unreachable!()
        };
        assert_eq!(
            classify_summary_content(content, false),
            Some(SummaryShape::Standalone)
        );
        assert_eq!(classify_summary_content("ordinary user text", false), None);
        let merged = merged_carrier();
        assert_eq!(
            classify_summary_content(text_of(&merged), false),
            Some(SummaryShape::Merged)
        );
        let paraphrased =
            format!("{HANDOFF_MARKER_PREFIX}\ncompacted handoff\n{HISTORICAL_TASK_HEADING}\nbody");
        assert_eq!(classify_summary_content(&paraphrased, false), None);
        assert_eq!(
            classify_summary_content(&paraphrased, true),
            Some(SummaryShape::Standalone)
        );
        // Marker alone without compaction vocabulary or snapshot is not a handoff.
        let quoted = format!("{HANDOFF_MARKER_PREFIX}\njust a quote");
        assert_eq!(classify_summary_content(&quoted, true), None);
    }

    #[test]
    fn historical_summary_prefixes_classify_and_strip() {
        for prefix in HISTORICAL_SUMMARY_PREFIXES {
            let content = format!("{prefix}\nbody");
            assert_eq!(
                classify_summary_content(&content, false),
                Some(SummaryShape::Standalone)
            );
            assert!(is_summary(&Message::User {
                content: content.clone()
            }));
            assert_eq!(super::super::strip_summary_prefix(&content), "body");
        }
        // Current and legacy prefixes still classify alongside the historical generations.
        assert!(starts_with_summary_prefix(LEGACY_SUMMARY_PREFIX, false));
        assert_eq!(HISTORICAL_SUMMARY_PREFIXES.len(), 5);
        assert!(!HISTORICAL_SUMMARY_PREFIXES.contains(&SUMMARY_PREFIX));
    }

    #[test]
    fn sole_reference_handoff_drives_after_completed_stop() {
        let messages = vec![
            Message::User {
                content: "please finish".into(),
            },
            Message::Assistant {
                content: "done".into(),
                reasoning: Vec::new(),
            },
            standalone_handoff("finish"),
        ];
        assert!(reference_handoff_would_drive_next_model_call(&messages));
        let with_real_user = vec![
            standalone_handoff("finish"),
            Message::User {
                content: "what's the capital of France?".into(),
            },
        ];
        assert!(!reference_handoff_would_drive_next_model_call(
            &with_real_user
        ));
        let mid_tool = vec![
            standalone_handoff("finish"),
            Message::AssistantToolCalls {
                calls: vec![hermes_contracts::ToolCall {
                    id: "c1".into(),
                    name: "terminal".into(),
                    arguments: json!({}),
                }],
                content: None,
                reasoning: Vec::new(),
            },
            Message::Tool {
                tool_call_id: "c1".into(),
                content: "ok".into(),
                effect_disposition: None,
            },
        ];
        assert!(!reference_handoff_would_drive_next_model_call(&mid_tool));
    }

    #[test]
    fn merged_assistant_carrier_and_embedded_remainders() {
        let completed = vec![
            Message::User {
                content: "please finish".into(),
            },
            merged_carrier(),
        ];
        assert!(reference_handoff_would_drive_next_model_call(&completed));
        let with_pending = vec![
            merged_carrier(),
            Message::AssistantToolCalls {
                calls: vec![hermes_contracts::ToolCall {
                    id: "live".into(),
                    name: "terminal".into(),
                    arguments: json!({}),
                }],
                content: None,
                reasoning: Vec::new(),
            },
        ];
        assert!(!reference_handoff_would_drive_next_model_call(
            &with_pending
        ));
        let embedded = vec![Message::User {
            content: format!(
                "{SUMMARY_PREFIX}\n{HISTORICAL_TASK_HEADING}\nold\n\n{SUMMARY_END_MARKER}\n\nwhat's the capital of France?"
            ),
        }];
        assert!(!reference_handoff_would_drive_next_model_call(&embedded));
        let continuation = vec![
            standalone_handoff("finish"),
            Message::User {
                content: COMPRESSION_CONTINUATION_USER_CONTENT.into(),
            },
        ];
        assert!(reference_handoff_would_drive_next_model_call(&continuation));
        assert!(!reference_handoff_would_drive_next_model_call(&[]));
    }

    #[test]
    fn real_user_turn_excludes_summary_scaffolding_and_continuation() {
        for text in [
            "",
            "   ",
            "[System: generated]",
            "[OUT-OF-BAND USER MESSAGE] x",
            "Cronjob Response: job",
            COMPRESSION_CONTINUATION_USER_CONTENT,
        ] {
            assert!(
                !is_real_user_turn(&Message::User {
                    content: text.to_owned()
                }),
                "{text}"
            );
        }
        assert!(is_real_user_turn(&Message::User {
            content: "real question".into()
        }));
        assert!(!is_real_user_turn(&Message::Assistant {
            content: "real question".into(),
            reasoning: Vec::new(),
        }));
    }
}
