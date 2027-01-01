//! Argument parsing, preview/apply core and history splitting for manual `/compress`
//! (`hermes_cli/partial_compress.py`, `agent/conversation_compression_manual.py`,
//! `agent/manual_compression_feedback.py`).
//!
//! Shared by the interactive CLI `/compress` and the RPC `session.compress` method. The
//! caller supplies the final force-redaction hook so this crate stays free of `hermes-tools`.

use crate::compaction::{self as c, CompactionGuard, CompactionPolicy, SummaryFailure, Window};
use hermes_contracts::Message;

pub const AGGRESSIVE_UNSUPPORTED: &str = "--aggressive is not supported; use '/compress here [N]' to keep only recent exchanges, or /undo to drop turns.";
pub const DEFAULT_KEEP_LAST: usize = 2;
pub const MAX_KEEP_LAST: usize = 100;
pub const MIN_MESSAGES: usize = 4;

fn thousands(value: i64) -> String {
    let digits = value.unsigned_abs().to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    if value < 0 {
        out.insert(0, '-');
    }
    out
}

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
            thousands(i64::try_from(approx_tokens).unwrap_or(i64::MAX))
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

/// User-facing status flags for manual compression (`manual_compression_feedback`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompressionStateFlags {
    pub aborted: bool,
    pub refused_would_grow: bool,
    pub fallback_used: bool,
    pub failure_reason: Option<String>,
    pub dropped_count: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManualFeedback {
    pub noop: bool,
    pub aborted: bool,
    pub refused_would_grow: bool,
    pub fallback_used: bool,
    pub headline: String,
    pub token_line: String,
    pub note: Option<String>,
}

fn thousands_u64(value: u64) -> String {
    thousands(i64::try_from(value).unwrap_or(i64::MAX))
}

/// `summarize_manual_compression`: consistent headline, token line and optional note for manual
/// compression results. Failure reasons are redacted force-style at this UI boundary.
pub fn summarize_manual_compression(
    before: &[Message],
    after: &[Message],
    before_tokens: u64,
    after_tokens: u64,
    flags: &CompressionStateFlags,
    redact: &dyn Fn(&str) -> String,
    force_redact: &dyn Fn(&str) -> String,
) -> ManualFeedback {
    let before_count = before.len();
    let after_count = after.len();
    let noop = before == after;
    let failure_reason = flags
        .failure_reason
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let mut note = None;
    let headline = if flags.refused_would_grow {
        note = Some(
            "The generated summary was larger than what it would replace; no messages were removed."
                .to_owned(),
        );
        format!(
            "Compression refused (summary would grow the conversation): {before_count} messages preserved"
        )
    } else if flags.aborted {
        note = Some("Summary generation failed; no messages were removed.".to_owned());
        format!("Compression aborted: {before_count} messages preserved")
    } else if flags.fallback_used {
        let dropped = flags
            .dropped_count
            .unwrap_or_else(|| before_count.saturating_sub(after_count));
        note = Some(format!(
            "Summary generation failed; Hermes used limited fallback context and removed {dropped} message(s)."
        ));
        format!("Compressed with fallback: {before_count} \u{2192} {after_count} messages")
    } else if noop {
        format!("No changes from compression: {before_count} messages")
    } else {
        if after_count < before_count && after_tokens > before_tokens {
            note = Some(
                "Note: fewer messages can still raise this estimate when compression rewrites the transcript into denser summaries."
                    .to_owned(),
            );
        }
        format!("Compressed: {before_count} \u{2192} {after_count} messages")
    };
    if let Some(reason) = failure_reason
        && (flags.aborted || flags.fallback_used)
    {
        let base = note.take().unwrap_or_default();
        let reason = force_redact(&redact(reason));
        note = Some(format!("{base} Reason: {reason}"));
    }
    let token_line = if (noop && after_tokens == before_tokens) || flags.refused_would_grow {
        format!(
            "Approx request size: ~{} tokens (unchanged)",
            thousands_u64(before_tokens)
        )
    } else {
        format!(
            "Approx request size: ~{} \u{2192} ~{} tokens",
            thousands_u64(before_tokens),
            thousands_u64(after_tokens)
        )
    };
    ManualFeedback {
        noop,
        aborted: flags.aborted,
        refused_would_grow: flags.refused_would_grow,
        fallback_used: flags.fallback_used,
        headline,
        token_line,
        note,
    }
}

/// A prepared manual compression window + summary request.
#[derive(Clone, Debug)]
pub struct ManualPrepared {
    pub original: Vec<Message>,
    pub head: Vec<Message>,
    pub tail: Vec<Message>,
    pub partial: bool,
    pub window: Window,
    pub request: Vec<serde_json::Value>,
    pub before_tokens: u64,
}

#[derive(Debug)]
pub enum ManualPlan {
    Preview(PreviewReport),
    NoChanges { before: usize },
    Ready(Box<ManualPrepared>),
}

/// Apply provider pre-compress context to an already-prepared manual request (no-op for empty
/// context). Used after preview/no-change checks so previews never trigger provider hooks.
pub fn apply_manual_memory_context(
    prepared: &mut ManualPrepared,
    policy: &CompactionPolicy,
    memory_context: &str,
) -> Result<(), String> {
    if memory_context.trim().is_empty() {
        return Ok(());
    }
    prepared.request =
        c::build_summary_request_with_memory_context(&prepared.window, policy, memory_context)
            .map_err(|error| format!("{error:?}"))?;
    Ok(())
}

/// Shared preview/apply preparation: `--preview` performs no compression and leaves history
/// untouched; apply splits `here [N]`, plans the window and builds the summary request.
pub fn prepare_manual(
    transcript: &[Message],
    request: &CompressRequest,
    policy: &CompactionPolicy,
    before_tokens: u64,
    session_id: &str,
) -> Result<ManualPlan, String> {
    prepare_manual_with_memory_context(transcript, request, policy, before_tokens, session_id, "")
}

/// [`prepare_manual`] with pre-compress memory-provider context embedded in the ready summary
/// request. Preview and no-change plans do not build a request.
pub fn prepare_manual_with_memory_context(
    transcript: &[Message],
    request: &CompressRequest,
    policy: &CompactionPolicy,
    before_tokens: u64,
    session_id: &str,
    memory_context: &str,
) -> Result<ManualPlan, String> {
    if request.preview {
        return Ok(ManualPlan::Preview(preview_report(
            transcript,
            request.partial,
            request.keep_last_or_default(),
            request.focus_topic.as_deref(),
            before_tokens,
        )));
    }
    let (head, tail) = if request.partial {
        split_history_for_partial(transcript, request.keep_last_or_default())
    } else {
        (transcript.to_vec(), Vec::new())
    };
    let partial = !tail.is_empty();
    let mut window = c::plan_window_with_session(&head, policy, session_id);
    if window.is_none() && (partial || request.focus_topic.is_some()) {
        window = c::whole_window(&head, request.focus_topic.clone(), policy);
    }
    let Some(mut window) = window else {
        return Ok(ManualPlan::NoChanges {
            before: transcript.len(),
        });
    };
    if let Some(focus) = &request.focus_topic {
        window.focus = Some(focus.clone());
    }
    let summary_request =
        c::build_summary_request_with_memory_context(&window, policy, memory_context)
            .map_err(|error| format!("{error:?}"))?;
    Ok(ManualPlan::Ready(Box::new(ManualPrepared {
        original: transcript.to_vec(),
        head,
        tail,
        partial,
        window,
        request: summary_request,
        before_tokens,
    })))
}

#[derive(Debug)]
pub enum ManualApply {
    Aborted {
        feedback: ManualFeedback,
    },
    Refused {
        feedback: ManualFeedback,
    },
    Committed {
        replacement: Vec<Message>,
        feedback: ManualFeedback,
    },
}

/// Apply a manual compression once the summary request has completed (or failed). Clears the
/// summary-failure cooldown/structural backoff (`force=True`), records success/failure/refusal
/// in the durable guard at the supplied clock time, assembles the archive-before-stub
/// replacement and refuses a summary that would grow the request estimate.
#[allow(clippy::too_many_arguments)]
pub fn finalize_manual(
    prepared: &ManualPrepared,
    policy: &CompactionPolicy,
    session_id: &str,
    summary_result: Result<String, SummaryFailure>,
    access_carried: bool,
    guard: &mut CompactionGuard,
    now: f64,
    after_tokens: impl Fn(&[Message]) -> u64,
    redact_force: &dyn Fn(&str) -> String,
) -> ManualApply {
    guard.clear_for_manual();
    let mut flags = CompressionStateFlags::default();
    let summary = match summary_result {
        Ok(text) if !text.trim().is_empty() => {
            match c::validate_summary_user_provenance(&text, prepared.window.has_user_turn) {
                Ok(()) => {
                    guard.record_summary_success();
                    let text = c::ground_summary_task_snapshot(
                        &text,
                        &prepared.window.turns,
                        policy.redact,
                    );
                    Ok(c::augment_summary(
                        &text,
                        &prepared.window.turns,
                        session_id,
                        policy,
                    ))
                }
                Err(error) => Err(SummaryFailure::from(error)),
            }
        }
        Ok(_) => Err(SummaryFailure::from("LLM returned empty content")),
        Err(failure) => Err(failure),
    };
    let summary = match summary {
        Ok(summary) => summary,
        Err(failure) => {
            match guard.record_summary_failure_after(
                &failure,
                access_carried,
                now,
                policy.abort_on_summary_failure,
            ) {
                c::guard::FailureAction::Abort => {
                    flags.aborted = true;
                    flags.failure_reason = Some(failure.text.clone());
                    let feedback = summarize_manual_compression(
                        &prepared.original,
                        &prepared.original,
                        prepared.before_tokens,
                        prepared.before_tokens,
                        &flags,
                        &policy.redact,
                        redact_force,
                    );
                    return ManualApply::Aborted { feedback };
                }
                c::guard::FailureAction::Fallback => {
                    flags.fallback_used = true;
                    flags.failure_reason = Some(failure.text.clone());
                    let fallback = c::build_static_fallback_summary(
                        &prepared.window.turns,
                        prepared.window.previous_summary.as_deref(),
                        Some(&failure.text),
                        policy.redact,
                    );
                    c::augment_summary(&fallback, &prepared.window.turns, session_id, policy)
                }
            }
        }
    };
    let mut summary = summary;
    let assemble = |summary: &str| {
        if prepared.partial {
            let (compressed_head, archives) = c::assemble_with_archive(
                &prepared.head,
                &prepared.window,
                summary,
                policy,
                session_id,
            );
            (
                rejoin_compressed_head_and_tail(compressed_head, prepared.tail.clone()),
                archives,
            )
        } else {
            c::assemble_with_archive(
                &prepared.original,
                &prepared.window,
                summary,
                policy,
                session_id,
            )
        }
    };
    let (mut replacement, mut archives) = assemble(&summary);
    let mut after = after_tokens(&replacement);
    if after >= prepared.before_tokens && policy.tail_mode.is_lean() {
        // Anti-growth salvage (mirrors the runtime commit-site path): drop the optional lean
        // appendix when it would push the request estimate past the pre-compression size.
        let stripped = c::lean::strip_optional_lean_sections(&summary);
        if stripped != summary {
            c::discard_archives(&archives.paths);
            summary = stripped;
            (replacement, archives) = assemble(&summary);
            after = after_tokens(&replacement);
        }
    }
    if after >= prepared.before_tokens {
        c::discard_archives(&archives.paths);
        guard.record_rejected();
        flags.refused_would_grow = true;
        flags.fallback_used = false;
        let feedback = summarize_manual_compression(
            &prepared.original,
            &prepared.original,
            prepared.before_tokens,
            prepared.before_tokens,
            &flags,
            &policy.redact,
            redact_force,
        );
        return ManualApply::Refused { feedback };
    }
    guard.record_completed_with(flags.fallback_used, false);
    // A batch handoff holds more history than the rolling micro summary; reset micro
    // cadence/failure state so the next micro pass rehydrates from the batch marker.
    guard.reset_micro_state();
    flags.dropped_count = Some(prepared.original.len().saturating_sub(replacement.len()));
    let feedback = summarize_manual_compression(
        &prepared.original,
        &replacement,
        prepared.before_tokens,
        after,
        &flags,
        &policy.redact,
        redact_force,
    );
    ManualApply::Committed {
        replacement,
        feedback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_redact(text: &str) -> String {
        text.to_owned()
    }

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

    fn policy() -> CompactionPolicy {
        CompactionPolicy {
            context_length: 4_000,
            protect_first_n: 1,
            protect_last_n: 1,
            ..CompactionPolicy::default()
        }
    }

    struct FakeModel {
        calls: usize,
        response: Result<String, SummaryFailure>,
    }

    impl FakeModel {
        fn summarize(&mut self, request: &[serde_json::Value]) -> Result<String, SummaryFailure> {
            self.calls += 1;
            assert_eq!(request.first().unwrap()["role"], "system");
            assert_eq!(request.last().unwrap()["role"], "user");
            self.response.clone()
        }
    }

    fn summary_body() -> String {
        "## Historical Task Snapshot\nNone. This session contains no user-authored turns.\n\n## Goal\nKeep the compacted history stable and precise.".to_owned()
    }

    #[test]
    fn preview_and_apply_use_injectable_fake_model_and_clock() {
        use crate::reliability::RetryClock;
        let history = history();
        let frozen = history.clone();
        let policy = policy();
        let mut model = FakeModel {
            calls: 0,
            response: Ok(summary_body()),
        };
        let clock = crate::reliability::ManualClock::new(1_000.0);
        let preview = prepare_manual(
            &history,
            &parse_compress_args("--preview"),
            &policy,
            5_000,
            "sess-1",
        )
        .unwrap();
        assert!(matches!(preview, ManualPlan::Preview(_)));
        assert_eq!(history, frozen);
        assert_eq!(model.calls, 0);

        let prepared =
            match prepare_manual(&history, &parse_compress_args(""), &policy, 5_000, "sess-1")
                .unwrap()
            {
                ManualPlan::Ready(prepared) => prepared,
                other => panic!("expected ready, got {other:?}"),
            };
        assert_eq!(history, frozen);
        let summary = model.summarize(&prepared.request).unwrap();
        assert_eq!(model.calls, 1);
        let mut guard = CompactionGuard {
            cooldown_until: 1_500.0,
            cooldown_error: Some("old cooldown".into()),
            timeout_failures: 2,
            structural_backoff_until: 1_800.0,
            ..CompactionGuard::default()
        };
        let applied = finalize_manual(
            &prepared,
            &policy,
            "sess-1",
            Ok(summary),
            false,
            &mut guard,
            clock.now(),
            |_| 120,
            &no_redact,
        );
        let ManualApply::Committed {
            replacement,
            feedback,
        } = applied
        else {
            panic!("expected committed");
        };
        assert!(!feedback.fallback_used);
        assert!(feedback.headline.starts_with("Compressed: 8 \u{2192} "));
        assert!(feedback.token_line.contains("~5,000 \u{2192} ~120 tokens"));
        assert!(replacement.iter().any(|message| match message {
            Message::Assistant { content, .. } | Message::User { content } =>
                content.contains("Keep the compacted history stable"),
            _ => false,
        }));
        assert!(replacement.iter().any(|message| match message {
            Message::Assistant { content, .. } | Message::User { content } =>
                content.contains("## Context Recovery") && content.contains("sess-1"),
            _ => false,
        }));
        assert_eq!(guard.cooldown_until, 0.0);
        assert_eq!(guard.structural_backoff_until, 0.0);
        assert!(guard.verify_pending);
        assert_eq!(history, frozen);
    }

    #[test]
    fn failure_falls_back_with_reason_redacted_and_arms_cooldown_at_injected_time() {
        let history = history();
        let policy = policy();
        let mut model = FakeModel {
            calls: 0,
            response: Err(SummaryFailure::from(
                "provider rejected OPENAI_API_KEY=sk-secret-SECRET",
            )),
        };
        let prepared =
            match prepare_manual(&history, &parse_compress_args(""), &policy, 5_000, "sess-1")
                .unwrap()
            {
                ManualPlan::Ready(prepared) => prepared,
                other => panic!("expected ready, got {other:?}"),
            };
        let result = model.summarize(&prepared.request);
        assert_eq!(model.calls, 1);
        let mut guard = CompactionGuard::default();
        let applied = finalize_manual(
            &prepared,
            &policy,
            "sess-1",
            result,
            false,
            &mut guard,
            2_000.0,
            |_| 120,
            &|text: &str| text.replace("sk-secret-SECRET", "[REDACTED]"),
        );
        let ManualApply::Committed {
            feedback,
            replacement,
        } = applied
        else {
            panic!("expected fallback commit");
        };
        assert!(feedback.fallback_used);
        assert!(
            feedback
                .headline
                .starts_with("Compressed with fallback: 8 \u{2192} ")
        );
        let note = feedback.note.unwrap();
        assert!(
            note.contains("Reason: provider rejected OPENAI_API_KEY="),
            "{note}"
        );
        assert!(note.contains("[REDACTED]"), "{note}");
        assert!(!note.contains("SECRET"));
        assert!(!note.contains("sk-secret"));
        assert_eq!(guard.cooldown_until, 2_060.0);
        assert!(guard.verify_pending);
        assert_eq!(guard.fallback_streak, 1);
        assert!(replacement.len() < history.len());
    }

    #[test]
    fn terminal_failure_aborts_without_changing_history_and_keeps_guard_armed() {
        let history = history();
        let policy = policy();
        let prepared =
            match prepare_manual(&history, &parse_compress_args(""), &policy, 5_000, "sess-1")
                .unwrap()
            {
                ManualPlan::Ready(prepared) => prepared,
                other => panic!("expected ready, got {other:?}"),
            };
        let mut guard = CompactionGuard::default();
        let failure = SummaryFailure {
            text: "HTTP 401 unauthorized".into(),
            kind: Some(c::FailureKind::Http),
            status: Some(401),
        };
        let applied = finalize_manual(
            &prepared,
            &policy,
            "sess-1",
            Err(failure),
            false,
            &mut guard,
            3_000.0,
            |_| 100,
            &no_redact,
        );
        let ManualApply::Aborted { feedback } = applied else {
            panic!("expected abort");
        };
        assert!(feedback.aborted);
        assert_eq!(
            feedback.headline,
            "Compression aborted: 8 messages preserved"
        );
        assert!(feedback.token_line.contains("(unchanged)"));
        assert!(guard.cooldown_until > 3_000.0);
        assert_eq!(guard.ineffective_count, 0);
    }

    #[test]
    fn growth_refusal_discards_archives_and_records_a_strike() {
        let history = history();
        let policy = CompactionPolicy {
            archive_root: Some(std::env::temp_dir().join(format!(
                "hermes-manual-refuse-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))),
            ..policy()
        };
        let prepared =
            match prepare_manual(&history, &parse_compress_args(""), &policy, 5_000, "sess-1")
                .unwrap()
            {
                ManualPlan::Ready(prepared) => prepared,
                other => panic!("expected ready, got {other:?}"),
            };
        let mut guard = CompactionGuard::default();
        let applied = finalize_manual(
            &prepared,
            &policy,
            "sess-1",
            Ok(summary_body()),
            false,
            &mut guard,
            4_000.0,
            |_| 9_000,
            &no_redact,
        );
        let ManualApply::Refused { feedback } = applied else {
            panic!("expected refusal");
        };
        assert!(feedback.refused_would_grow);
        assert_eq!(
            feedback.headline,
            "Compression refused (summary would grow the conversation): 8 messages preserved"
        );
        assert!(feedback.token_line.contains("(unchanged)"));
        assert_eq!(guard.ineffective_count, 1);
        // No archive files survive a rejected commit.
        if let Some(root) = &policy.archive_root {
            let pruned = root.join("cache/pruned");
            assert!(
                !pruned.exists() || std::fs::read_dir(pruned).unwrap().next().is_none(),
                "rejected commit must discard archives"
            );
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn partial_here_keeps_the_verbatim_tail_and_reports_partial_feedback() {
        let history = history();
        let policy = policy();
        let request = parse_compress_args("here 1");
        let prepared = match prepare_manual(&history, &request, &policy, 5_000, "sess-1").unwrap() {
            ManualPlan::Ready(prepared) => prepared,
            other => panic!("expected ready, got {other:?}"),
        };
        assert!(prepared.partial);
        assert_eq!(prepared.tail.len(), 2);
        let mut guard = CompactionGuard::default();
        let applied = finalize_manual(
            &prepared,
            &policy,
            "sess-1",
            Ok(summary_body()),
            false,
            &mut guard,
            5_000.0,
            |_| 100,
            &no_redact,
        );
        let ManualApply::Committed { replacement, .. } = applied else {
            panic!("expected committed");
        };
        assert_eq!(&replacement[replacement.len() - 2..], &history[6..]);
        assert!(
            matches!(&replacement[replacement.len() - 2], Message::User { content } if content == "u3")
        );
    }

    #[test]
    fn feedback_notes_denser_summary_and_fallback_dropped_count() {
        let before = history();
        let after = before[..4].to_vec();
        let flags = CompressionStateFlags {
            fallback_used: true,
            failure_reason: Some("provider failed SECRET".into()),
            dropped_count: Some(4),
            ..CompressionStateFlags::default()
        };
        let feedback = summarize_manual_compression(
            &before,
            &after,
            120_000,
            40_000,
            &flags,
            &|text: &str| text.replace("SECRET", "[REDACTED]"),
            &no_redact,
        );
        assert_eq!(
            feedback.headline,
            "Compressed with fallback: 8 \u{2192} 4 messages"
        );
        let note = feedback.note.unwrap();
        assert!(note.contains("removed 4 message(s)"));
        assert!(note.contains("Reason: provider failed "), "{note}");
        assert!(!note.contains("SECRET"));
        // Fewer messages may still raise the estimate; the note explains it.
        let flags = CompressionStateFlags::default();
        let after = before[..5].to_vec();
        let feedback =
            summarize_manual_compression(&before, &after, 100, 200, &flags, &no_redact, &no_redact);
        assert!(
            feedback
                .note
                .unwrap()
                .contains("fewer messages can still raise this estimate")
        );
        let noop = summarize_manual_compression(
            &before, &before, 100, 100, &flags, &no_redact, &no_redact,
        );
        assert!(noop.noop);
        assert!(noop.token_line.contains("(unchanged)"));
    }

    #[test]
    fn provider_memory_context_embeds_in_ready_request_and_preview_skips_it() {
        let history = history();
        let policy = policy();
        let context = "checkpoint fact from provider";
        let preview = prepare_manual_with_memory_context(
            &history,
            &parse_compress_args("--preview"),
            &policy,
            5_000,
            "sess-1",
            context,
        )
        .unwrap();
        assert!(matches!(preview, ManualPlan::Preview(_)));

        let mut prepared = match prepare_manual_with_memory_context(
            &history,
            &parse_compress_args(""),
            &policy,
            5_000,
            "sess-1",
            context,
        )
        .unwrap()
        {
            ManualPlan::Ready(prepared) => prepared,
            other => panic!("expected ready, got {other:?}"),
        };
        let request_text = serde_json::to_string(&prepared.request).unwrap();
        assert!(
            request_text.contains("MEMORY PROVIDER CONTEXT"),
            "{request_text}"
        );
        assert!(
            request_text.contains("checkpoint fact from provider"),
            "{request_text}"
        );
        assert_eq!(
            prepared.request.last().unwrap()["role"],
            serde_json::json!("user")
        );

        // Empty context leaves the request unchanged; applying new context rebuilds it.
        let before = prepared.request.clone();
        apply_manual_memory_context(&mut prepared, &policy, "").unwrap();
        assert_eq!(prepared.request, before);
        apply_manual_memory_context(&mut prepared, &policy, "second provider fact").unwrap();
        let updated = serde_json::to_string(&prepared.request).unwrap();
        assert!(updated.contains("second provider fact"), "{updated}");
        assert!(
            !updated.contains("checkpoint fact from provider"),
            "{updated}"
        );
    }
}
