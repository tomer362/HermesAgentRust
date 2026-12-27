//! Output-cap truncation recovery shared by the chat-completions and Anthropic adapters
//! (`agent/turn_truncation.py::recover_from_truncation` and `handle_content_policy_refusal`).
//!
//! Order matches upstream: a truncated tool call is retried with a boosted output cap, a
//! reasoning-only or repetition-free text truncation is continued with the output-limit
//! nudge (up to the ceiling, which keeps the stitched partial), and a content-policy
//! refusal becomes a reply instead of an error.

use std::borrow::Cow;

use hermes_contracts::{Message, ModelReply};
use hermes_runtime::reliability::empty::MAX_THINKING_NUDGES;
use hermes_runtime::reliability::prompts::{CEILING_NO_TEXT, THINKING_EXHAUSTED, TRUNCATED_FINAL};
use hermes_runtime::reliability::truncation::{
    DEFAULT_MAX_CONTINUATIONS, DEFAULT_MAX_TOOL_CALL_RETRIES,
};
use hermes_runtime::{AdapterError, TextOutput};

use super::repetition::{STOP_PATH_MIN_CHARS, is_repetition_dominated, is_runaway_repetition};

pub(super) use hermes_runtime::reliability::prompts::{
    EMPTY_TOOL_NUDGE, INCOMPLETE_NUDGE, OUTPUT_LIMIT_NUDGE, repetition_stream_cut,
    repetition_truncated,
};

/// Upstream's empty-response ladder (`turn_empty_response.py::recover_empty_response`):
/// one post-tool nudge, then up to two thinking-only completion reminders. Each nudge is a
/// request-only suffix on the tail message, never stored in the conversation.
#[derive(Default)]
pub(super) struct EmptyLadder {
    tool_nudged: bool,
    thinking_nudges: usize,
}

impl EmptyLadder {
    /// The nudge for the next retry, or `None` when the ladder is exhausted. `inline` is a
    /// `<think>` block in the content (kept out of the post-tool rung, as upstream does).
    pub(super) fn next(
        &mut self,
        after_tool: bool,
        thinking: bool,
        inline: bool,
    ) -> Option<&'static str> {
        if after_tool && !self.tool_nudged && !inline {
            self.tool_nudged = true;
            return Some(EMPTY_TOOL_NUDGE);
        }
        if (thinking || inline) && self.thinking_nudges < MAX_THINKING_NUDGES {
            self.thinking_nudges += 1;
            return Some(INCOMPLETE_NUDGE);
        }
        None
    }
}

/// Truncated responses allowed per turn: the fourth one hits the ceiling (`n < 4`).
const CONTINUE_CEILING: usize = DEFAULT_MAX_CONTINUATIONS;
/// `truncated_tool_call_retries < 4`.
const MAX_TOOL_RETRIES: usize = DEFAULT_MAX_TOOL_CALL_RETRIES;

/// `_REPETITION_STOPPED`: a completed (`stop`) answer at runaway scale.
fn repetition_stopped() -> String {
    hermes_runtime::reliability::prompts::repetition_stopped()
}

/// One adapter request's outcome.
pub(super) enum Attempt {
    Reply(ModelReply),
    /// The model hit its output cap: the visible text kept, and whether a tool call was cut.
    Truncated {
        text: String,
        has_call: bool,
    },
    /// `content_filter` / Anthropic `refusal`, with whatever explanation came back.
    Refused(String),
    /// A completed turn with no visible text and no tool call: `thinking` when it carried
    /// reasoning, `inline` when that reasoning was a `<think>` block in the content.
    Blank {
        thinking: bool,
        inline: bool,
    },
    /// The live stream became a runaway repetition loop and was cut (`_runaway_repetition`).
    Runaway,
}

pub(super) enum Step {
    Retry,
    Done(ModelReply),
}

/// Per-turn recovery state: continuation trail, retry counters and the boosted output cap.
pub(super) struct Recovery {
    stream: bool,
    trail: Vec<Message>,
    parts: Vec<String>,
    continues: usize,
    tool_retries: usize,
    requested_cap: Option<u32>,
    model_limit: Option<u32>,
    boosted: Option<u32>,
    ladder: EmptyLadder,
    hint: Option<&'static str>,
}

impl Recovery {
    /// `requested_cap` is the `max_tokens` the first request carries (None when unset) and
    /// `model_limit` the model's known output limit.
    pub(super) fn new(stream: bool, requested_cap: Option<u32>, model_limit: Option<u32>) -> Self {
        Self {
            stream,
            trail: Vec::new(),
            parts: Vec::new(),
            continues: 0,
            tool_retries: 0,
            requested_cap,
            model_limit,
            boosted: None,
            ladder: EmptyLadder::default(),
            hint: None,
        }
    }

    /// The history for the next request: the fragments and nudges appended so far.
    pub(super) fn history<'a>(&self, history: &'a [Message]) -> Cow<'a, [Message]> {
        if self.trail.is_empty() && self.hint.is_none() {
            return Cow::Borrowed(history);
        }
        let mut full = history.to_vec();
        full.extend(self.trail.iter().cloned());
        if let Some(hint) = self.hint
            && let Some(Message::User { content } | Message::Tool { content, .. }) = full.last_mut()
        {
            content.push_str(
                "

",
            );
            content.push_str(hint);
        }
        Cow::Owned(full)
    }

    /// The output cap for the next request: the first request carries the requested cap, and
    /// a truncated-tool-call retry overrides it with the boosted cap.
    pub(super) fn max_tokens(&self) -> Option<u32> {
        self.boosted.or(self.requested_cap)
    }

    /// Prefix a buffered reply with the fragments kept across continuations (streamed
    /// fragments already went to the output).
    pub(super) fn stitch(&self, reply: ModelReply) -> ModelReply {
        if self.stream || self.parts.is_empty() {
            return reply;
        }
        match reply {
            ModelReply::Text { chunks, reasoning } => {
                let mut parts = self.parts.clone();
                parts.push(chunks.concat());
                ModelReply::Text {
                    chunks: vec![join_parts(&parts)],
                    reasoning,
                }
            }
            ModelReply::ToolCalls {
                calls,
                content,
                reasoning,
            } => {
                let mut parts = self.parts.clone();
                parts.extend(content);
                ModelReply::ToolCalls {
                    calls,
                    content: Some(join_parts(&parts)),
                    reasoning,
                }
            }
            other @ ModelReply::Truncated { .. } => other,
        }
    }

    pub(super) async fn handle(
        &mut self,
        attempt: Attempt,
        history: &[Message],
        output: &mut TextOutput<'_>,
    ) -> Result<Step, AdapterError> {
        self.hint = None;
        match attempt {
            Attempt::Blank { thinking, inline } => {
                let after_tool = matches!(history.last(), Some(Message::Tool { .. }));
                if let Some(nudge) = self.ladder.next(after_tool, thinking, inline) {
                    self.hint = Some(nudge);
                    return Ok(Step::Retry);
                }
                let empty = ModelReply::Text {
                    reasoning: Vec::new(),
                    chunks: if self.stream {
                        Vec::new()
                    } else {
                        vec![String::new()]
                    },
                };
                Ok(Step::Done(self.stitch(empty)))
            }
            Attempt::Reply(reply) => {
                let reply = self.stitch(reply);
                if let Some(copy) = runaway_stop_copy(&reply) {
                    return Ok(Step::Done(self.notice(copy, output).await?));
                }
                Ok(Step::Done(reply))
            }
            Attempt::Runaway => Ok(Step::Done(
                self.notice(repetition_stream_cut(), output).await?,
            )),
            Attempt::Refused(summary) => {
                let copy = content_policy_reply(&summary);
                Ok(Step::Done(self.notice(copy, output).await?))
            }
            Attempt::Truncated { has_call: true, .. } => {
                if self.tool_retries < MAX_TOOL_RETRIES {
                    self.tool_retries += 1;
                    self.boosted = Some(boosted_output_cap(
                        self.requested_cap,
                        self.tool_retries,
                        self.model_limit,
                    ));
                    return Ok(Step::Retry);
                }
                Ok(Step::Done(
                    self.notice(TRUNCATED_FINAL.to_owned(), output).await?,
                ))
            }
            Attempt::Truncated {
                text,
                has_call: false,
            } => {
                if thinking_exhausted(&text) {
                    return Ok(Step::Done(
                        self.notice(THINKING_EXHAUSTED.to_owned(), output).await?,
                    ));
                }
                if is_repetition_dominated(strip_think_blocks(&text).trim()) {
                    return Ok(Step::Done(
                        self.notice(repetition_truncated(), output).await?,
                    ));
                }
                self.continues += 1;
                if !text.is_empty() {
                    self.trail.push(Message::Assistant {
                        content: text.clone(),
                        reasoning: Vec::new(),
                    });
                    self.parts.push(text);
                }
                if self.continues < CONTINUE_CEILING {
                    // Streamed fragments cannot be joined afterwards: add the seam newline now.
                    if self.stream
                        && self
                            .parts
                            .last()
                            .is_some_and(|p| p.ends_with(|c: char| !c.is_whitespace()))
                    {
                        output.push("\n".to_owned()).await?;
                    }
                    self.trail.push(Message::User {
                        content: OUTPUT_LIMIT_NUDGE.to_owned(),
                    });
                    return Ok(Step::Retry);
                }
                // The ceiling keeps the stitched partial; without one the turn says so.
                let partial = strip_think_blocks(&join_parts(&self.parts))
                    .trim()
                    .to_owned();
                if self.stream {
                    return Ok(Step::Done(if partial.is_empty() {
                        self.notice(CEILING_NO_TEXT.to_owned(), output).await?
                    } else {
                        ModelReply::Text {
                            reasoning: Vec::new(),
                            chunks: Vec::new(),
                        }
                    }));
                }
                let text = if partial.is_empty() {
                    CEILING_NO_TEXT.to_owned()
                } else {
                    partial
                };
                Ok(Step::Done(ModelReply::Text {
                    reasoning: Vec::new(),
                    chunks: vec![text],
                }))
            }
        }
    }

    /// A terminal user-facing notice as the turn's reply (pushed when streaming).
    async fn notice(
        &self,
        copy: String,
        output: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        terminal_notice(self.stream, copy, output).await
    }
}

/// A terminal notice as the whole reply: pushed when streaming, the only chunk otherwise.
pub(super) async fn terminal_notice(
    stream: bool,
    copy: String,
    output: &mut TextOutput<'_>,
) -> Result<ModelReply, AdapterError> {
    if stream {
        output.push(copy).await?;
        return Ok(ModelReply::Text {
            reasoning: Vec::new(),
            chunks: Vec::new(),
        });
    }
    Ok(ModelReply::Text {
        reasoning: Vec::new(),
        chunks: vec![copy],
    })
}

/// `turn_final_response` stop path: the copy replacing a completed buffered text reply that
/// is a runaway repetition at stop scale.
pub(super) fn runaway_stop_copy(reply: &ModelReply) -> Option<String> {
    let ModelReply::Text { chunks, .. } = reply else {
        return None;
    };
    let joined = strip_think_blocks(&chunks.concat()).trim().to_owned();
    (joined.chars().count() >= STOP_PATH_MIN_CHARS && is_runaway_repetition(&joined))
        .then(repetition_stopped)
}

/// `_join_truncated_parts` without stream stubs: a seam between two non-whitespace edges
/// gets a newline.
fn join_parts(parts: &[String]) -> String {
    hermes_runtime::reliability::truncation::join_parts(parts)
}

/// `boosted_output_cap`: `base * 2^n`, never below the failed cap, at most
/// `max(32768, 2 * cap)` and never above the model's output limit.
fn boosted_output_cap(requested: Option<u32>, n: usize, limit: Option<u32>) -> u32 {
    let boost = hermes_runtime::reliability::truncation::boosted_output_cap(
        requested.map(u64::from),
        limit.map(u64::from),
        n,
    );
    u32::try_from(boost).unwrap_or(u32::MAX)
}

pub(super) fn strip_think_blocks(text: &str) -> Cow<'_, str> {
    hermes_runtime::reliability::truncation::strip_think_blocks(text)
}

/// `_abort_reason`: reasoning blocks with no visible text after them mean the thinking
/// budget ate the output cap, and continuing would burn it again.
fn thinking_exhausted(text: &str) -> bool {
    hermes_runtime::reliability::truncation::thinking_exhausted(text)
}

/// `content_policy_copy` with the generic provider label.
pub(super) fn content_policy_reply(summary: &str) -> String {
    let summary = if summary.trim().is_empty() {
        "the model returned no explanation"
    } else {
        summary.trim()
    };
    format!(
        "\u{26a0}\u{fe0f} The provider's safety filter refused this request, so the model didn't answer. That message has been left out of this conversation, so you're not stuck \u{2014} just ask something else and you can keep going. Rewording it, removing any sensitive attachments, or switching models with /model can also help. If a later message is refused too, start a new chat with /new (in a Bot Chat, Archive it from its tab menu).\n\nProvider said: {summary}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boost_follows_upstream_arithmetic() {
        assert_eq!(boosted_output_cap(None, 1, None), 8192);
        assert_eq!(boosted_output_cap(None, 2, None), 16384);
        assert_eq!(boosted_output_cap(None, 3, None), 32768);
        assert_eq!(boosted_output_cap(None, 4, None), 32768);
        assert_eq!(boosted_output_cap(Some(64_000), 1, Some(64_000)), 64_000);
        assert_eq!(boosted_output_cap(Some(1000), 1, Some(1500)), 1500);
    }

    #[test]
    fn thinking_only_text_is_exhausted() {
        assert!(thinking_exhausted("<think>pondering"));
        assert!(thinking_exhausted("<think>a</think>\n"));
        assert!(!thinking_exhausted("<think>a</think>answer"));
        assert!(!thinking_exhausted("plain"));
        assert!(!thinking_exhausted(""));
    }

    #[test]
    fn ladder_nudges_once_after_tools_then_twice_for_thinking() {
        let mut ladder = EmptyLadder::default();
        assert_eq!(ladder.next(true, true, false), Some(EMPTY_TOOL_NUDGE));
        assert_eq!(ladder.next(true, true, false), Some(INCOMPLETE_NUDGE));
        assert_eq!(ladder.next(true, true, false), Some(INCOMPLETE_NUDGE));
        assert_eq!(ladder.next(true, true, false), None);
        let mut ladder = EmptyLadder::default();
        assert_eq!(ladder.next(false, false, false), None);
        assert_eq!(ladder.next(true, true, true), Some(INCOMPLETE_NUDGE));
    }

    #[test]
    fn seams_get_a_newline_only_between_non_whitespace_edges() {
        let parts = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(join_parts(&parts(&["a", "b"])), "a\nb");
        assert_eq!(join_parts(&parts(&["a ", "b"])), "a b");
        assert_eq!(join_parts(&parts(&["a", " b"])), "a b");
    }
}
