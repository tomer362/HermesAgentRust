//! User/model-facing copy shared by truncation, repetition and empty-response ladders.
//!
//! Strings intentionally match the pinned upstream copy (`session_rules/turns.py`,
//! `agent/turn_truncation.py`, `agent/repetition_guard.py`, `agent/turn_empty_response.py`).

/// `_LENGTH_CONTINUATION_OUTPUT_LIMIT`.
pub const OUTPUT_LIMIT_NUDGE: &str = "[System: Your previous response was truncated by the output length limit. Continue exactly where you left off. Do not restart or repeat prior text. Finish the answer directly.]";

/// `_CODEX_INCOMPLETE_NUDGE`: a reasoning-only reply gets a completion reminder.
pub const INCOMPLETE_NUDGE: &str = "[System: Your previous response contained only internal reasoning and never produced a visible answer or tool call. Do not keep thinking. Produce your final answer as plain text now (or make the tool call you were planning).]";

/// `_EMPTY_TOOL_RESPONSE_NUDGE`: an empty reply right after tool results.
pub const EMPTY_TOOL_NUDGE: &str = "You just executed tool calls but returned an empty response. Please process the tool results above and continue with the task.";

/// `site_copy("truncated")`: a cut-off tool call is never executed.
pub const TRUNCATED_FINAL: &str = "The model's reply was cut off before it finished (it hit its output length limit), so Hermes didn't run the incomplete action. Nothing was changed. Send `continue`, ask for the work in smaller steps, or raise max_tokens for this model.";

/// `_CEILING_NO_TEXT`.
pub const CEILING_NO_TEXT: &str = "\u{26a0}\u{fe0f} **No visible answer was produced.** The model hit its output-token limit on every continuation attempt \u{2014} its reasoning consumed the entire budget each time.\n\nTo fix this:\n\u{2192} Lower reasoning effort: `/reasoning low` or `/reasoning none`\n\u{2192} Or raise max_tokens for this model";

/// `_THINKING_EXHAUSTED` user copy.
pub const THINKING_EXHAUSTED: &str = "\u{26a0}\u{fe0f} **Thinking Budget Exhausted**\n\nThe model used all its output tokens on reasoning and had none left for the actual response.\n\nTo fix this:\n\u{2192} Lower reasoning effort: `/reasoning low` or `/reasoning minimal`\n\u{2192} Or switch to a larger/non-reasoning model with `/model`";

/// `repetition_copy` user copy: `outcome` names where the turn stopped.
pub fn repetition_notice(outcome: &str) -> String {
    format!(
        "\u{26a0}\u{fe0f} **Response Stopped \u{2014} Repetition Detected**\n\nThe model fell into a repetition loop while writing this response, {outcome}\n\n\u{2192} Switch to a different model with `/model`\n\u{2192} Or resend your message (your conversation history is preserved)"
    )
}

/// `_REPETITION_DOMINATED`: a length-truncated fragment that is mostly repeats.
pub fn repetition_truncated() -> String {
    repetition_notice(
        "so continuing would only produce more repeated text. The partial response was discarded.",
    )
}

/// `_REPETITION_STREAM_CUT`: the stream was cut while the loop was live.
pub fn repetition_stream_cut() -> String {
    repetition_notice(
        "so the stream was stopped instead of running on. The partial response was discarded.",
    )
}

/// `_REPETITION_STOPPED`: a completed (`stop`) answer at runaway scale.
pub fn repetition_stopped() -> String {
    repetition_notice("so the repeated output was discarded.")
}

/// `_WINDOW_FILLED`: the prompt itself filled the context window.
pub fn window_filled(prompt: u64, context: u64) -> String {
    format!(
        "\u{26a0}\u{fe0f} **Context window full.** The prompt used {prompt} of this model's {context}-token context window, leaving no room to answer in. This is a context-window limit, not an output-length limit.\n\nTo fix this:\n\u{2192} Compress the conversation with `/compress` or start a new session\n\u{2192} Or raise the model's context window (e.g. Ollama `num_ctx`)"
    )
}
