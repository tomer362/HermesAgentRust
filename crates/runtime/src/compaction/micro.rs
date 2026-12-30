//! Rolling per-exchange micro-compaction, ported from `agent/micro_compaction.py`.
//!
//! Micro-compaction is OFF by default: every pass rewrites the prompt prefix and breaks the
//! provider prompt cache. Each pass folds the oldest unabsorbed assistant/tool exchange into a
//! single assistant-role rolling-summary marker; user turns stay verbatim. The pass is exposed
//! with an injectable summarizer closure so tests drive a deterministic fake model.

use hermes_contracts::Message;
use serde_json::{Value, json};

use super::handoff;
use super::{
    CompactionPolicy, HISTORICAL_TASK_HEADING, LANGUAGE_WITH_USER, SUMMARY_END_MARKER,
    SUMMARY_PREFIX, align_forward, estimate_tokens_rough, find_tail_cut, is_summary,
    protect_head_size, serialize_records, text_of,
};

/// Metadata type stored in the marker row's reasoning vector (invisible on the wire; the
/// transcript contract has no metadata map, mirroring upstream's `_micro_compact_marker` key).
pub const MICRO_COMPACT_MARKER_KEY: &str = "hermes.micro_compaction_marker";
pub const MICRO_COMPACT_MAX_CONSECUTIVE_FAILURES: u32 = 3;
const LANGUAGE_REFERENCE_CHARS: usize = 400;
const MICRO_MAX_TOKENS_CEILING: u64 = 1_500;
const DEFAULT_DEFRAG_THRESHOLD_TOKENS: u64 = 2_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicroConfig {
    pub enabled: bool,
    pub every_n_turns: usize,
    pub defrag_threshold_tokens: u64,
}

impl Default for MicroConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            every_n_turns: 1,
            defrag_threshold_tokens: DEFAULT_DEFRAG_THRESHOLD_TOKENS,
        }
    }
}

/// One micro-summarizer request: messages to send and the output-token cap.
#[derive(Clone, Debug, PartialEq)]
pub struct MicroRequest {
    pub messages: Vec<Value>,
    pub max_tokens: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MicroOutcome {
    Disabled,
    Cadence,
    NoExchange,
    SummarizeFailed {
        exchange: (usize, usize),
    },
    ExchangeSkipped {
        exchange: (usize, usize),
    },
    DefragFailed,
    Defrag {
        messages: Vec<Message>,
    },
    Absorbed {
        messages: Vec<Message>,
        exchange: (usize, usize),
    },
}

/// Rolling micro-compaction session state (mirrors the upstream compressor fields).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicroCompaction {
    pub enabled: bool,
    pub every_n_turns: usize,
    pub defrag_threshold_tokens: u64,
    pub cursor: usize,
    pub rolling_summary: String,
    pub consecutive_failures: u32,
    pub last_failure_cursor: isize,
    pub turns_since_pass: usize,
}

impl MicroCompaction {
    pub fn new(config: MicroConfig) -> Self {
        Self {
            enabled: config.enabled,
            every_n_turns: config.every_n_turns.max(1),
            defrag_threshold_tokens: config.defrag_threshold_tokens.max(1),
            cursor: 0,
            rolling_summary: String::new(),
            consecutive_failures: 0,
            last_failure_cursor: -1,
            turns_since_pass: 0,
        }
    }

    pub fn reset(&mut self) {
        self.cursor = 0;
        self.rolling_summary.clear();
        self.consecutive_failures = 0;
        self.last_failure_cursor = -1;
        self.turns_since_pass = 0;
    }

    /// Restore persisted cadence/failure state from the durable compaction guard. The cursor and
    /// rolling summary are rehydrated independently from the surviving marker row.
    pub fn hydrate_from_guard(&mut self, guard: &super::CompactionGuard) {
        self.turns_since_pass = guard.micro_turns_since_pass as usize;
        self.consecutive_failures = guard.micro_consecutive_failures;
        self.last_failure_cursor = guard.micro_last_failure_cursor as isize;
    }

    /// Mirror cadence/failure state back onto the durable compaction guard.
    pub fn store_into_guard(&self, guard: &mut super::CompactionGuard) {
        guard.set_micro_state(
            self.turns_since_pass,
            self.consecutive_failures,
            self.last_failure_cursor as i64,
        );
    }

    fn reset_failure_tracking(&mut self) {
        self.consecutive_failures = 0;
        self.last_failure_cursor = -1;
    }

    pub fn needs_defrag(&self) -> bool {
        !self.rolling_summary.trim().is_empty()
            && estimate_tokens_rough(&self.rolling_summary) >= self.defrag_threshold_tokens
    }

    /// Run one cadence-gated micro-compaction pass over `messages`, invoking `summarize` once at
    /// most. Returns the rewritten transcript on success or the skip/failure outcome.
    pub fn pass<F>(
        &mut self,
        messages: &[Message],
        policy: &CompactionPolicy,
        summarize: &mut F,
    ) -> MicroOutcome
    where
        F: FnMut(&MicroRequest) -> Option<String>,
    {
        if !self.enabled {
            return MicroOutcome::Disabled;
        }
        let every_n = self.every_n_turns.max(1);
        if every_n > 1 {
            self.turns_since_pass += 1;
            if self.turns_since_pass < every_n {
                return MicroOutcome::Cadence;
            }
            self.turns_since_pass = 0;
        }
        if messages.len() < 4 {
            return MicroOutcome::NoExchange;
        }
        let Some((exchange_start, exchange_end)) = self.next_exchange(messages, policy) else {
            return MicroOutcome::NoExchange;
        };
        let max_tokens = policy
            .max_summary_tokens()
            .clamp(1, MICRO_MAX_TOKENS_CEILING);
        if self.needs_defrag() {
            let old_summary = self.rolling_summary.clone();
            let language_reference = micro_language_reference(messages, policy.redact);
            let prompt = build_micro_summary_prompt("", &old_summary, &language_reference);
            let fresh = summarize(&MicroRequest {
                messages: prompt,
                max_tokens,
            })
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
            let Some(fresh) = fresh else {
                return MicroOutcome::DefragFailed;
            };
            self.rolling_summary = fresh.clone();
            let mut updated = messages.to_vec();
            if let Some(marker) = updated
                .iter_mut()
                .rev()
                .find(|message| is_micro_marker(message))
            {
                *marker = render_micro_marker(&fresh);
            }
            return MicroOutcome::Defrag { messages: updated };
        }
        let cumulative = !self.rolling_summary.trim().is_empty();
        let records = serialize_records(&messages[exchange_start..exchange_end], &policy.redact);
        let exchange_text = records.join("\n\n");
        let language_reference = micro_language_reference(messages, policy.redact);
        let prompt =
            build_micro_summary_prompt(&self.rolling_summary, &exchange_text, &language_reference);
        let updated = summarize(&MicroRequest {
            messages: prompt,
            max_tokens,
        })
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
        let Some(updated) = updated else {
            let outcome = self.record_failure(exchange_start, exchange_end);
            return outcome;
        };
        self.rolling_summary = updated.clone();
        self.cursor = exchange_end;
        self.reset_failure_tracking();
        let result =
            splice_micro_result(messages, exchange_start, exchange_end, &updated, cumulative);
        self.cursor = cursor_after_splice(&result, exchange_start + 1);
        MicroOutcome::Absorbed {
            messages: result,
            exchange: (exchange_start, exchange_end),
        }
    }

    /// Async form of [`Self::pass`] for hosts whose summarizer is async (the runtime turn loop).
    /// Mirrors the same cadence, defrag, failure-skip and splice contracts.
    pub async fn pass_async<F, Fut>(
        &mut self,
        messages: &[Message],
        policy: &CompactionPolicy,
        summarize: F,
    ) -> MicroOutcome
    where
        F: FnOnce(MicroRequest) -> Fut,
        Fut: std::future::Future<Output = Option<String>>,
    {
        if !self.enabled {
            return MicroOutcome::Disabled;
        }
        let every_n = self.every_n_turns.max(1);
        if every_n > 1 {
            self.turns_since_pass += 1;
            if self.turns_since_pass < every_n {
                return MicroOutcome::Cadence;
            }
            self.turns_since_pass = 0;
        }
        if messages.len() < 4 {
            return MicroOutcome::NoExchange;
        }
        let Some((exchange_start, exchange_end)) = self.next_exchange(messages, policy) else {
            return MicroOutcome::NoExchange;
        };
        let max_tokens = policy
            .max_summary_tokens()
            .clamp(1, MICRO_MAX_TOKENS_CEILING);
        if self.needs_defrag() {
            let old_summary = self.rolling_summary.clone();
            let language_reference = micro_language_reference(messages, policy.redact);
            let prompt = build_micro_summary_prompt("", &old_summary, &language_reference);
            let fresh = summarize(MicroRequest {
                messages: prompt,
                max_tokens,
            })
            .await
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
            let Some(fresh) = fresh else {
                return MicroOutcome::DefragFailed;
            };
            self.rolling_summary = fresh.clone();
            let mut updated = messages.to_vec();
            if let Some(marker) = updated
                .iter_mut()
                .rev()
                .find(|message| is_micro_marker(message))
            {
                *marker = render_micro_marker(&fresh);
            }
            return MicroOutcome::Defrag { messages: updated };
        }
        let cumulative = !self.rolling_summary.trim().is_empty();
        let records = serialize_records(&messages[exchange_start..exchange_end], &policy.redact);
        let exchange_text = records.join("\n\n");
        let language_reference = micro_language_reference(messages, policy.redact);
        let prompt =
            build_micro_summary_prompt(&self.rolling_summary, &exchange_text, &language_reference);
        let updated = summarize(MicroRequest {
            messages: prompt,
            max_tokens,
        })
        .await
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
        let Some(updated) = updated else {
            return self.record_failure(exchange_start, exchange_end);
        };
        self.rolling_summary = updated.clone();
        self.cursor = exchange_end;
        self.reset_failure_tracking();
        let result =
            splice_micro_result(messages, exchange_start, exchange_end, &updated, cumulative);
        self.cursor = cursor_after_splice(&result, exchange_start + 1);
        MicroOutcome::Absorbed {
            messages: result,
            exchange: (exchange_start, exchange_end),
        }
    }

    /// Message list rewritten by a successful absorb/defrag outcome.
    pub fn outcome_messages(outcome: &MicroOutcome) -> Option<&[Message]> {
        match outcome {
            MicroOutcome::Absorbed { messages, .. } | MicroOutcome::Defrag { messages } => {
                Some(messages)
            }
            _ => None,
        }
    }

    fn record_failure(&mut self, exchange_start: usize, exchange_end: usize) -> MicroOutcome {
        let same_cursor = exchange_start as isize == self.last_failure_cursor;
        self.consecutive_failures = if same_cursor {
            self.consecutive_failures + 1
        } else {
            1
        };
        self.last_failure_cursor = exchange_start as isize;
        if self.consecutive_failures < MICRO_COMPACT_MAX_CONSECUTIVE_FAILURES {
            return MicroOutcome::SummarizeFailed {
                exchange: (exchange_start, exchange_end),
            };
        }
        // Skip the stuck exchange; it stays in the transcript for batch compression/defrag.
        self.cursor = exchange_end;
        self.reset_failure_tracking();
        MicroOutcome::ExchangeSkipped {
            exchange: (exchange_start, exchange_end),
        }
    }

    fn resolve_cursor(
        &mut self,
        messages: &[Message],
        head_end: usize,
        tail_start: usize,
    ) -> usize {
        if head_end < self.cursor && self.cursor < tail_start {
            return self.cursor;
        }
        let last = (head_end..tail_start)
            .rev()
            .find(|&index| is_summary(&messages[index]));
        let cursor = match last {
            Some(index) => {
                if self.rolling_summary.trim().is_empty()
                    && let Some(recovered) = rolling_summary_from_marker(&messages[index])
                {
                    self.rolling_summary = recovered;
                }
                index + 1
            }
            None => head_end,
        };
        self.cursor = cursor;
        cursor
    }

    fn next_exchange(
        &mut self,
        messages: &[Message],
        policy: &CompactionPolicy,
    ) -> Option<(usize, usize)> {
        let compress_start = align_forward(messages, protect_head_size(messages, policy));
        let compress_end = find_tail_cut(messages, compress_start, policy);
        if compress_start >= compress_end {
            return None;
        }
        let cursor = self.resolve_cursor(messages, compress_start, compress_end);
        if cursor >= compress_end {
            return None;
        }
        find_one_exchange(messages, cursor, compress_end)
    }
}

/// `find_one_exchange`: next complete assistant/tool exchange starting at `start`; spans
/// assistant+tool rows up to a user boundary. User turns are never absorbed.
pub fn find_one_exchange(
    messages: &[Message],
    start: usize,
    tail_start: usize,
) -> Option<(usize, usize)> {
    let limit = tail_start.min(messages.len());
    let turn_row = |index: usize, assistant_or_tool: bool| -> bool {
        if is_summary(&messages[index]) {
            return false;
        }
        match messages[index] {
            Message::Assistant { .. } | Message::AssistantToolCalls { .. } => {
                assistant_or_tool || false
            }
            Message::Tool { .. } => assistant_or_tool,
            Message::User { .. } => false,
        }
    };
    let mut index = start;
    while index < limit && !turn_row(index, true) {
        index += 1;
    }
    if index >= limit {
        return None;
    }
    let exchange_start = index;
    index += 1;
    while index < limit && turn_row(index, true) {
        index += 1;
    }
    let boundary = messages.get(index)?;
    match boundary {
        Message::Assistant { .. } | Message::AssistantToolCalls { .. } | Message::Tool { .. } => {
            None
        }
        Message::User { .. } => Some((exchange_start, index)),
    }
}

/// `_micro_language_reference`: newest real typed user message, redacted and capped.
pub fn micro_language_reference(messages: &[Message], redact: fn(&str) -> String) -> String {
    for message in messages.iter().rev() {
        if !handoff::is_real_user_turn(message) {
            continue;
        }
        let Message::User { content } = message else {
            continue;
        };
        let typed = super::scaffold::typed_user_text(content);
        let typed = redact(typed.trim());
        let typed = typed.trim();
        if !typed.is_empty() {
            return typed.chars().take(LANGUAGE_REFERENCE_CHARS).collect();
        }
    }
    String::new()
}

/// `_build_micro_summary_prompt`.
pub fn build_micro_summary_prompt(
    existing_summary: &str,
    exchange_text: &str,
    language_reference: &str,
) -> Vec<Value> {
    let summary_block = if existing_summary.trim().is_empty() {
        "(No previous summary yet.)"
    } else {
        existing_summary
    };
    let language_rule = format!(
        "{LANGUAGE_WITH_USER}{}",
        if language_reference.is_empty() {
            "\n\n".to_owned()
        } else {
            format!("The user's latest message, for its language only:\n{language_reference}\n\n")
        }
    );
    let user_prompt = format!(
        "You are a summarization agent creating a compact record of an ongoing conversation.  You are given a running summary and the next exchange from the conversation.  Merge the exchange's key decisions, requirements, file paths, and open questions into the summary.  Preserve the summary's structure.  Drop resolved details that are no longer relevant.  Add new decisions, file paths, and open questions.\n\n{language_rule}NEVER include API keys, tokens, passwords, secrets, credentials, or connection strings in the summary \u{2014} replace any that appear with [REDACTED].\n\n## Current Running Summary\n{summary_block}\n\n## Next Exchange to Merge\n{exchange_text}\n\nReturn ONLY the updated summary text, no preamble or explanation. Do not include this instruction block in your output."
    );
    vec![
        json!({"role": "system", "content": "You are a conversation summarization assistant."}),
        json!({"role": "user", "content": user_prompt}),
    ]
}

/// `is_micro_marker`: assistant summary marker carrying the micro-compaction metadata tag.
pub fn is_micro_marker(message: &Message) -> bool {
    match message {
        Message::Assistant { reasoning, .. } => reasoning
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) == Some(MICRO_COMPACT_MARKER_KEY)),
        _ => false,
    }
}

/// `_render_micro_marker_content` + assistant marker row with the micro metadata tag.
pub fn render_micro_marker(summary: &str) -> Message {
    let content = format!(
        "{SUMMARY_PREFIX}\n\n{HISTORICAL_TASK_HEADING}\n{}\n\n{SUMMARY_END_MARKER}",
        summary.trim()
    );
    Message::Assistant {
        content,
        reasoning: vec![json!({"type": MICRO_COMPACT_MARKER_KEY})],
    }
}

/// `_rolling_summary_from_marker`: recover the rolling-summary text from a marker row.
pub fn rolling_summary_from_marker(message: &Message) -> Option<String> {
    if !is_micro_marker(message) {
        return None;
    }
    let content = text_of(message).trim();
    if content.is_empty() {
        return None;
    }
    let body = content
        .rfind(HISTORICAL_TASK_HEADING)
        .map_or(content, |index| {
            &content[index + HISTORICAL_TASK_HEADING.len()..]
        });
    let end = body.find(SUMMARY_END_MARKER).unwrap_or(body.len());
    let recovered = body[..end].trim();
    (!recovered.is_empty()).then(|| recovered.to_owned())
}

/// `_splice_micro_compact_result`: replace `[splice_start, splice_end)` with the assistant
/// marker and drop superseded micro markers, merging adjacent plain user turns.
pub fn splice_micro_result(
    messages: &[Message],
    splice_start: usize,
    splice_end: usize,
    summary: &str,
    supersede: bool,
) -> Vec<Message> {
    let marker = render_micro_marker(summary);
    let mut result: Vec<Message> = messages[..splice_start]
        .iter()
        .cloned()
        .chain(std::iter::once(marker))
        .chain(messages[splice_end..].iter().cloned())
        .collect();
    if supersede {
        let marker_indices: Vec<usize> = result
            .iter()
            .enumerate()
            .filter_map(|(index, message)| is_micro_marker(message).then_some(index))
            .collect();
        if marker_indices.len() > 1 {
            let keep = *marker_indices.last().expect("nonempty");
            result = result
                .into_iter()
                .enumerate()
                .filter(|(index, _)| !marker_indices.contains(index) || *index == keep)
                .map(|(_, message)| message)
                .collect();
            result = merge_adjacent_user_turns(result);
        }
    }
    result
}

/// `_merge_adjacent_user_turns`: `\n\n`-join consecutive plain user rows.
pub fn merge_adjacent_user_turns(messages: Vec<Message>) -> Vec<Message> {
    let mut merged: Vec<Message> = Vec::with_capacity(messages.len());
    for message in messages {
        match (merged.last_mut(), &message) {
            (Some(Message::User { content: prev }), Message::User { content: next }) => {
                if !prev.is_empty() && !next.is_empty() {
                    prev.push_str("\n\n");
                }
                prev.push_str(next);
            }
            _ => merged.push(message),
        }
    }
    merged
}

/// `_cursor_after_splice`: position just past the newest summary marker in the spliced list.
pub fn cursor_after_splice(result: &[Message], fallback: usize) -> usize {
    result
        .iter()
        .rposition(|message| is_summary(message) || is_micro_marker(message))
        .map_or(fallback, |index| index + 1)
}

/// Diagnostic helper matching `_summary_language_anchor` (the language rule + latest typed user
/// message for the END of a batch summary request).
pub fn summary_language_anchor(turns: &[Message], redact: fn(&str) -> String) -> String {
    let reference = micro_language_reference(turns, redact);
    if reference.is_empty() {
        String::new()
    } else {
        format!(
            "\n\n{LANGUAGE_WITH_USER}The user's latest message, for its language only:\n{reference}"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compaction::handoff::COMPRESSION_CONTINUATION_USER_CONTENT;

    fn policy() -> CompactionPolicy {
        CompactionPolicy {
            context_length: 40_960,
            threshold_percent: 0.75,
            protect_first_n: 1,
            protect_last_n: 2,
            ..CompactionPolicy::default()
        }
    }

    fn conversation(exchanges: usize) -> Vec<Message> {
        let mut messages = Vec::new();
        for index in 0..exchanges {
            messages.push(Message::User {
                content: format!("question {index}"),
            });
            messages.push(Message::Assistant {
                content: format!("answer {index} {}", "z".repeat(400)),
                reasoning: Vec::new(),
            });
        }
        messages
    }

    #[test]
    fn absorbs_one_exchange_and_leaves_an_assistant_marker() {
        let mut micro = MicroCompaction::new(MicroConfig {
            enabled: true,
            ..MicroConfig::default()
        });
        let messages = conversation(6);
        let mut calls = 0;
        let outcome = micro.pass(&messages, &policy(), &mut |request| {
            calls += 1;
            assert_eq!(request.max_tokens, 1_500);
            assert_eq!(
                request.messages[0]["content"],
                "You are a conversation summarization assistant."
            );
            assert!(
                request.messages[1]["content"]
                    .as_str()
                    .unwrap()
                    .contains("summarization agent")
            );
            Some("ROLLING SUMMARY".into())
        });
        let MicroOutcome::Absorbed {
            messages: result,
            exchange,
        } = outcome
        else {
            panic!("expected absorbed, got {outcome:?}");
        };
        assert_eq!(calls, 1);
        assert_eq!(exchange, (1, 2));
        assert_eq!(result.len(), messages.len());
        let marker = &result[exchange.0];
        assert!(is_micro_marker(marker));
        assert!(matches!(marker, Message::Assistant { .. }));
        assert!(text_of(marker).contains("ROLLING SUMMARY"));
        assert!(
            !result
                .iter()
                .any(|message| text_of(message).contains("answer 0"))
        );
        // User turns stay verbatim.
        for index in 0..6 {
            assert!(result.iter().any(|message| matches!(message, Message::User { content } if content == &format!("question {index}"))));
        }
        assert_eq!(
            rolling_summary_from_marker(marker).as_deref(),
            Some("ROLLING SUMMARY")
        );
    }

    #[test]
    fn disabled_and_cadence_gate_model_calls() {
        let mut disabled = MicroCompaction::new(MicroConfig::default());
        let mut called = false;
        let outcome = disabled.pass(&conversation(4), &policy(), &mut |_| {
            called = false;
            None
        });
        assert_eq!(outcome, MicroOutcome::Disabled);
        assert!(!called);

        let mut micro = MicroCompaction::new(MicroConfig {
            enabled: true,
            every_n_turns: 3,
            ..MicroConfig::default()
        });
        let messages = conversation(6);
        let calls = std::cell::Cell::new(0usize);
        let mut model = |_: &MicroRequest| {
            calls.set(calls.get() + 1);
            Some("S".into())
        };
        assert_eq!(
            micro.pass(&messages, &policy(), &mut model),
            MicroOutcome::Cadence
        );
        assert_eq!(
            micro.pass(&messages, &policy(), &mut model),
            MicroOutcome::Cadence
        );
        assert_eq!(calls.get(), 0);
        assert!(matches!(
            micro.pass(&messages, &policy(), &mut model),
            MicroOutcome::Absorbed { .. }
        ));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn failure_skips_poison_exchange_after_three_strikes() {
        let mut micro = MicroCompaction::new(MicroConfig {
            enabled: true,
            ..MicroConfig::default()
        });
        let messages = conversation(6);
        let mut model = |_: &MicroRequest| None;
        for _ in 0..2 {
            assert!(matches!(
                micro.pass(&messages, &policy(), &mut model),
                MicroOutcome::SummarizeFailed { exchange: (1, 2) }
            ));
        }
        assert_eq!(micro.consecutive_failures, 2);
        assert_eq!(
            micro.pass(&messages, &policy(), &mut model),
            MicroOutcome::ExchangeSkipped { exchange: (1, 2) }
        );
        assert_eq!(micro.cursor, 2);
        assert_eq!(micro.consecutive_failures, 0);
        assert!(!micro.pass(&messages, &policy(), &mut model).is_noop());
    }

    #[test]
    fn repeated_passes_keep_one_marker_and_shrink_context() {
        let mut micro = MicroCompaction::new(MicroConfig {
            enabled: true,
            ..MicroConfig::default()
        });
        let mut messages = vec![Message::User {
            content: "q0".into(),
        }];
        for index in 1..12 {
            messages.push(Message::User {
                content: format!("question {index}"),
            });
            messages.push(Message::Assistant {
                content: format!("answer {index} {}", "z".repeat(2_000)),
                reasoning: Vec::new(),
            });
        }
        let before =
            estimate_tokens_rough(&messages.iter().map(text_of).collect::<Vec<_>>().join(""));
        let mut round = 0;
        for _ in 0..5 {
            let outcome = micro.pass(&messages, &policy(), &mut |_| {
                round += 1;
                Some(format!("SUMMARY {round}"))
            });
            if let MicroOutcome::Absorbed { messages: next, .. } = outcome {
                messages = next;
            }
        }
        let markers = messages
            .iter()
            .filter(|message| is_micro_marker(message))
            .count();
        assert_eq!(markers, 1);
        assert!(
            estimate_tokens_rough(&messages.iter().map(text_of).collect::<Vec<_>>().join(""))
                < before
        );
        // Cursor is derived from the spliced list and points past the marker.
        let marker_idx = messages.iter().position(is_micro_marker).unwrap();
        assert_eq!(micro.cursor, marker_idx + 1);
    }

    #[test]
    fn resume_rehydrates_rolling_summary_from_marker() {
        let mut first = MicroCompaction::new(MicroConfig {
            enabled: true,
            ..MicroConfig::default()
        });
        let mut messages = conversation(8);
        for _ in 0..2 {
            if let MicroOutcome::Absorbed { messages: next, .. } =
                first.pass(&messages, &policy(), &mut |_| {
                    Some("IMPORTANT HISTORY: decisions and paths".into())
                })
            {
                messages = next;
            }
        }
        assert!(
            messages
                .iter()
                .any(|message| text_of(message).contains("IMPORTANT HISTORY"))
        );
        let mut resumed = MicroCompaction::new(MicroConfig {
            enabled: true,
            ..MicroConfig::default()
        });
        let outcome = resumed.pass(&messages, &policy(), &mut |request| {
            let prompt = request.messages[1]["content"].as_str().unwrap();
            assert!(prompt.contains("IMPORTANT HISTORY"), "{prompt}");
            Some("MERGED: history plus newest exchange".into())
        });
        let MicroOutcome::Absorbed {
            messages: result, ..
        } = outcome
        else {
            panic!("expected absorbed, got {outcome:?}");
        };
        assert_eq!(
            result
                .iter()
                .filter(|message| is_micro_marker(message))
                .count(),
            1
        );
        assert!(
            result
                .iter()
                .any(|message| text_of(message).contains("MERGED"))
        );
    }

    #[test]
    fn defrag_rewrites_rolling_summary_in_place_when_over_threshold() {
        let mut micro = MicroCompaction::new(MicroConfig {
            enabled: true,
            defrag_threshold_tokens: 1,
            ..MicroConfig::default()
        });
        micro.rolling_summary = "old summary".into();
        micro.cursor = 1;
        let mut messages = vec![render_micro_marker("old summary")];
        messages.extend(conversation(4));
        let outcome = micro.pass(&messages, &policy(), &mut |request| {
            let prompt = request.messages[1]["content"].as_str().unwrap();
            assert!(prompt.contains("(No previous summary yet.)"));
            assert!(prompt.contains("old summary"));
            Some("fresh compact summary".into())
        });
        let MicroOutcome::Defrag { messages: result } = outcome else {
            panic!("expected defrag, got {outcome:?}");
        };
        assert_eq!(result.len(), messages.len());
        let marker = &result[0];
        assert!(is_micro_marker(marker));
        assert!(text_of(marker).contains("fresh compact summary"));
        assert_eq!(micro.rolling_summary, "fresh compact summary");
    }

    #[test]
    fn marker_content_and_prompt_match_contracts() {
        let marker = render_micro_marker("  body  ");
        let content = text_of(&marker);
        assert!(content.starts_with(SUMMARY_PREFIX));
        assert!(content.contains(&format!("{HISTORICAL_TASK_HEADING}\nbody")));
        assert!(content.ends_with(SUMMARY_END_MARKER));
        let prompt = build_micro_summary_prompt("prev", "exchange", "french");
        assert_eq!(prompt[0]["role"], "system");
        let user = prompt[1]["content"].as_str().unwrap();
        assert!(user.contains("## Current Running Summary\nprev"));
        assert!(user.contains("## Next Exchange to Merge\nexchange"));
        assert!(user.contains("The user's latest message, for its language only:\nfrench"));
        let empty = build_micro_summary_prompt("", "e", "");
        assert!(
            empty[1]["content"]
                .as_str()
                .unwrap()
                .contains("(No previous summary yet.)")
        );
    }

    #[test]
    fn language_reference_uses_newest_real_typed_user() {
        let messages = vec![
            Message::User {
                content: COMPRESSION_CONTINUATION_USER_CONTENT.to_owned(),
            },
            Message::User {
                content: "Bonjour SECRET".into(),
            },
            Message::User {
                content: "[System: notice]".into(),
            },
        ];
        assert_eq!(
            micro_language_reference(&messages, |text| text.replace("SECRET", "[REDACTED]")),
            "Bonjour [REDACTED]"
        );
        let scaffold = "[IMPORTANT: The user has invoked the \"work\" skill, indicating they want you to follow its instructions. The full skill content is loaded below.]\n\nbody\n\nThe user has provided the following instruction alongside the skill invocation: do X\n\n[Runtime note: cwd=/tmp]";
        let messages = vec![Message::User {
            content: scaffold.into(),
        }];
        assert_eq!(
            micro_language_reference(&messages, str::to_owned),
            "/work do X"
        );
    }

    impl MicroOutcome {
        fn is_noop(&self) -> bool {
            matches!(self, Self::NoExchange | Self::Cadence | Self::Disabled)
        }
    }

    #[test]
    fn adjacent_plain_user_turns_merge_without_losing_text() {
        let merged = merge_adjacent_user_turns(vec![
            Message::User {
                content: "one".into(),
            },
            Message::User {
                content: "two".into(),
            },
            Message::Assistant {
                content: "answer".into(),
                reasoning: Vec::new(),
            },
        ]);
        assert_eq!(merged.len(), 2);
        assert!(matches!(&merged[0], Message::User { content } if content == "one\n\ntwo"));
    }

    #[test]
    fn find_one_exchange_skips_users_and_spans_tool_rows() {
        let messages = vec![
            Message::User {
                content: "q".into(),
            },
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
                content: "out".into(),
                effect_disposition: None,
            },
            Message::User {
                content: "next".into(),
            },
        ];
        assert_eq!(find_one_exchange(&messages, 0, 3), Some((1, 3)));
        assert_eq!(find_one_exchange(&messages, 0, 4), Some((1, 3)));
        assert_eq!(find_one_exchange(&messages, 3, 3), None);
    }

    #[test]
    fn language_anchor_returns_empty_without_user() {
        assert!(
            summary_language_anchor(
                &[Message::User {
                    content: COMPRESSION_CONTINUATION_USER_CONTENT.into()
                }],
                str::to_owned
            )
            .is_empty()
        );
        let anchor = summary_language_anchor(
            &[Message::User {
                content: "hola".into(),
            }],
            str::to_owned,
        );
        assert!(anchor.contains("The user's latest message, for its language only:\nhola"));
    }
}
