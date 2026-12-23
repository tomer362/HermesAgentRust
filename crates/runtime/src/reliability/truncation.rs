//! Output-cap truncation continuation/retry ladder (`agent/turn_truncation.py`).
//!
//! Provider adapters keep their wire-specific finish-reason parsing and call this shared ladder
//! (or their own `Recovery` folded around it); generic models can surface a
//! [`TruncatedReply`] through `ModelReply::Truncated` and let the runtime turn loop drive the
//! same decisions.

use std::borrow::Cow;
use std::sync::LazyLock;

use hermes_contracts::ToolCall;
use regex::Regex;
use serde_json::Value;

use super::prompts;
use super::repetition::is_repetition_dominated;

/// Truncated text responses allowed per turn: the fourth one hits the ceiling (`n < 4`).
pub const DEFAULT_MAX_CONTINUATIONS: usize = 4;
/// Truncated tool-call retries per turn.
pub const DEFAULT_MAX_TOOL_CALL_RETRIES: usize = 4;
/// Below this many free tokens the prompt itself filled the window.
pub const MIN_CONTINUATION_HEADROOM: u64 = 512;

/// Policy controlling the bounded truncation ladder.
#[derive(Clone, Debug)]
pub struct TruncationPolicy {
    /// Disable runtime handling of explicit truncation signals.
    pub enabled: bool,
    /// Total truncated text attempts (including the initial one) before the ceiling exit.
    pub max_continuations: usize,
    pub max_tool_call_retries: usize,
    pub min_continuation_headroom: u64,
    /// Starting output cap (`max_tokens`) when the model exposes one.
    pub initial_max_tokens: Option<u64>,
    /// Known model output ceiling; boosts never exceed it.
    pub model_output_limit: Option<u64>,
}

impl Default for TruncationPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_continuations: DEFAULT_MAX_CONTINUATIONS,
            max_tool_call_retries: DEFAULT_MAX_TOOL_CALL_RETRIES,
            min_continuation_headroom: MIN_CONTINUATION_HEADROOM,
            initial_max_tokens: None,
            model_output_limit: None,
        }
    }
}

/// One explicit truncated response from a model adapter.
#[derive(Clone, Debug, PartialEq)]
pub struct TruncatedReply {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub reasoning: Vec<Value>,
}

impl TruncatedReply {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            tool_calls: Vec::new(),
            reasoning: Vec::new(),
        }
    }
}

/// Decision of the truncation ladder for one [`TruncatedReply`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TruncationAction {
    /// Ask the model to continue; the runtime appends the assistant fragment and this user nudge.
    ContinueText { nudge: &'static str },
    /// Re-issue the same request after truncated tool arguments; never execute them.
    RetryToolCall { output_cap: u64 },
    /// End the turn with this final response text (partial, notice, or refusal).
    Finish { response: String },
}

/// Stateful bounded truncation ladder for one model call.
#[derive(Clone, Debug)]
pub struct TruncationLadder {
    policy: TruncationPolicy,
    continues: usize,
    tool_retries: usize,
    parts: Vec<String>,
    output_cap: Option<u64>,
}

impl TruncationLadder {
    pub fn new(policy: TruncationPolicy) -> Self {
        Self {
            output_cap: policy.initial_max_tokens,
            policy,
            continues: 0,
            tool_retries: 0,
            parts: Vec::new(),
        }
    }

    pub fn policy(&self) -> &TruncationPolicy {
        &self.policy
    }

    /// Output cap override to send with the next request, if any.
    pub fn output_cap(&self) -> Option<u64> {
        self.output_cap
    }

    pub fn continuations(&self) -> usize {
        self.continues
    }

    pub fn tool_retries(&self) -> usize {
        self.tool_retries
    }

    /// Resolve one truncated response. `prompt_tokens` is the provider-reported prompt size of
    /// this response (if any); `context_length` is the model's window from compaction policy.
    pub fn handle(
        &mut self,
        reply: TruncatedReply,
        prompt_tokens: Option<u64>,
        context_length: u64,
    ) -> TruncationAction {
        if !self.policy.enabled {
            return TruncationAction::Finish {
                response: if reply.text.trim().is_empty() {
                    prompts::TRUNCATED_FINAL.to_owned()
                } else {
                    reply.text
                },
            };
        }
        if !reply.tool_calls.is_empty() {
            if self.tool_retries < self.policy.max_tool_call_retries {
                self.tool_retries += 1;
                let cap = boosted_output_cap(
                    self.policy.initial_max_tokens,
                    self.policy.model_output_limit,
                    self.tool_retries,
                );
                self.output_cap = Some(cap);
                return TruncationAction::RetryToolCall { output_cap: cap };
            }
            return TruncationAction::Finish {
                response: prompts::TRUNCATED_FINAL.to_owned(),
            };
        }
        let visible = strip_think_blocks(&reply.text);
        if thinking_exhausted(&reply.text) {
            return TruncationAction::Finish {
                response: prompts::THINKING_EXHAUSTED.to_owned(),
            };
        }
        if is_repetition_dominated(visible.trim()) {
            return TruncationAction::Finish {
                response: prompts::repetition_truncated(),
            };
        }
        if let (Some(prompt), true) = (prompt_tokens, context_length > 0)
            && let Some(filled) = window_filled(
                prompt,
                context_length,
                self.policy.min_continuation_headroom,
            )
        {
            let partial = self.partial();
            return TruncationAction::Finish {
                response: if partial.is_empty() {
                    prompts::window_filled(filled.0, filled.1)
                } else {
                    format!(
                        "{partial}\n\n{}",
                        prompts::window_filled(filled.0, filled.1)
                    )
                },
            };
        }
        self.continues += 1;
        if !reply.text.is_empty() {
            self.parts.push(reply.text);
        }
        if self.continues < self.policy.max_continuations {
            return TruncationAction::ContinueText {
                nudge: prompts::OUTPUT_LIMIT_NUDGE,
            };
        }
        let partial = self.partial();
        TruncationAction::Finish {
            response: if partial.is_empty() {
                prompts::CEILING_NO_TEXT.to_owned()
            } else {
                partial
            },
        }
    }

    /// Stitch the kept partial fragments with the final successful reply text.
    pub fn stitch(&self, final_text: &str) -> String {
        let mut parts = self.parts.clone();
        parts.push(final_text.to_owned());
        join_parts(&parts)
    }

    /// Whether any continuation fragments were kept for stitching.
    pub fn has_partial(&self) -> bool {
        !self.parts.is_empty()
    }

    fn partial(&self) -> String {
        strip_think_blocks(&join_parts(&self.parts))
            .trim()
            .to_owned()
    }
}

/// `_prompt_filled_window`: `(prompt_tokens, context_length)` when the prompt left less than
/// `min_headroom` in the window; `None` when either number is unknown or there is room.
pub fn window_filled(prompt: u64, context: u64, min_headroom: u64) -> Option<(u64, u64)> {
    if prompt > 0 && context > prompt && context - prompt < min_headroom {
        Some((prompt, context))
    } else {
        None
    }
}

/// `boosted_output_cap`: `base * 2^n`, never below the failed cap, at most
/// `max(32768, 2 * cap)` and never above the model's output limit.
pub fn boosted_output_cap(requested_cap: Option<u64>, limit: Option<u64>, n: usize) -> u64 {
    let base = requested_cap.unwrap_or(4096);
    if let Some(limit) = limit
        && base >= limit
    {
        return base;
    }
    let doubled = base.saturating_mul(1u64 << n.min(32));
    let boost = doubled
        .max(requested_cap.unwrap_or(0))
        .min(32768u64.max(base.saturating_mul(2)));
    limit.map_or(boost, |limit| boost.min(limit))
}

/// `_join_truncated_parts` for continuation fragments: a seam between two non-whitespace edges
/// gets a newline.
pub fn join_parts(parts: &[String]) -> String {
    let mut joined = String::new();
    for part in parts {
        if joined
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace())
            && part.chars().next().is_some_and(|c| !c.is_whitespace())
        {
            joined.push('\n');
        }
        joined.push_str(part);
    }
    joined
}

static THINK_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<(?:think|thinking|reasoning|REASONING_SCRATCHPAD)\b[^>]*>.*?(?:</(?:think|thinking|reasoning|REASONING_SCRATCHPAD)>|\z)")
        .expect("static pattern")
});
static THINK_OPEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<(?:think|thinking|reasoning|REASONING_SCRATCHPAD)[^>]*>")
        .expect("static pattern")
});

/// Strip inline thinking blocks. Kept public so adapters and the runtime share one grammar.
pub fn strip_think_blocks(text: &str) -> Cow<'_, str> {
    THINK_BLOCK.replace_all(text, "")
}

/// `_abort_reason`: reasoning blocks with no visible text after them mean the thinking
/// budget ate the output cap, and continuing would burn it again.
pub fn thinking_exhausted(text: &str) -> bool {
    THINK_OPEN.is_match(text) && strip_think_blocks(text).trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boost_follows_upstream_arithmetic() {
        assert_eq!(boosted_output_cap(None, None, 1), 8192);
        assert_eq!(boosted_output_cap(None, None, 2), 16384);
        assert_eq!(boosted_output_cap(None, None, 3), 32768);
        assert_eq!(boosted_output_cap(None, None, 4), 32768);
        assert_eq!(boosted_output_cap(Some(64_000), Some(64_000), 1), 64_000);
        assert_eq!(boosted_output_cap(Some(1000), Some(1500), 1), 1500);
        assert_eq!(boosted_output_cap(Some(4096), None, 1), 8192);
        assert_eq!(boosted_output_cap(Some(4096), None, 2), 16384);
        assert_eq!(boosted_output_cap(Some(4096), None, 3), 32768);
        assert_eq!(boosted_output_cap(Some(4096), None, 4), 32768);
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
    fn seams_get_a_newline_only_between_non_whitespace_edges() {
        let parts = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(join_parts(&parts(&["a", "b"])), "a\nb");
        assert_eq!(join_parts(&parts(&["a ", "b"])), "a b");
        assert_eq!(join_parts(&parts(&["a", " b"])), "a b");
    }

    #[test]
    fn window_filled_requires_known_prompt_and_low_headroom() {
        assert_eq!(window_filled(900, 1000, 512), Some((900, 1000)));
        assert_eq!(window_filled(100, 1000, 512), None);
        assert_eq!(window_filled(0, 1000, 512), None);
        assert_eq!(window_filled(1000, 1000, 512), None);
    }

    #[test]
    fn ladder_continues_three_times_then_keeps_the_partial() {
        let mut ladder = TruncationLadder::new(TruncationPolicy::default());
        for n in 1..4 {
            assert_eq!(
                ladder.handle(TruncatedReply::text("more "), None, 100_000),
                TruncationAction::ContinueText {
                    nudge: prompts::OUTPUT_LIMIT_NUDGE
                },
                "attempt {n}"
            );
        }
        let TruncationAction::Finish { response } =
            ladder.handle(TruncatedReply::text("end"), None, 100_000)
        else {
            panic!("ceiling must finish");
        };
        assert_eq!(response, "more more more end");
    }

    #[test]
    fn truncated_tool_calls_boost_and_never_execute() {
        let mut ladder = TruncationLadder::new(TruncationPolicy::default());
        let call = TruncatedReply {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "call-1".into(),
                name: "lookup".into(),
                arguments: serde_json::json!({}),
            }],
            reasoning: Vec::new(),
        };
        for expected in [8192, 16384, 32768, 32768] {
            assert_eq!(
                ladder.handle(call.clone(), None, 100_000),
                TruncationAction::RetryToolCall {
                    output_cap: expected
                }
            );
        }
        let action = ladder.handle(call, None, 100_000);
        assert_eq!(
            action,
            TruncationAction::Finish {
                response: prompts::TRUNCATED_FINAL.to_owned()
            }
        );
    }
}
