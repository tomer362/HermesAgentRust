//! Memory-context fencing for prefetched external-memory recall.
//!
//! Ports upstream `agent/memory_context.py` and the `sanitize_context` helper from
//! `session_rules/turns.py`: recalled context is wrapped in `<memory-context>` tags and
//! stripped from anything that leaves the agent. Pure text formatting: no provider calls,
//! no profile state.

use regex::Regex;
use std::sync::LazyLock;

const OPEN_TAG: &str = "<memory-context>";
const CLOSE_TAG: &str = "</memory-context>";

static FENCE_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</?\s*memory-context\s*>").expect("static pattern"));
static INTERNAL_CONTEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<\s*memory-context\s*>.*?</\s*memory-context\s*>").expect("static pattern")
});
static RECALL_BULLET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[-*+]\s+\S").expect("static pattern"));

/// `sanitize_context`: strip complete `<memory-context>` blocks and any stray fence tags.
pub fn sanitize_context(text: &str) -> String {
    let stripped = INTERNAL_CONTEXT_RE.replace_all(text, "");
    FENCE_TAG_RE.replace_all(&stripped, "").into_owned()
}

/// Drop a self-contained recalled bullet that an earlier line in the same section already
/// states. Indented continuation lines keep their bullet; column-0 headings start a new
/// scope. Mirrors upstream `_drop_repeated_recall_lines`.
pub fn drop_repeated_recall_lines(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut seen = std::collections::HashSet::new();
    let mut kept: Vec<&str> = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        let stripped = line.trim();
        if !stripped.is_empty() && line.starts_with(char::is_whitespace) {
            kept.push(line);
            continue;
        }
        let is_bullet = RECALL_BULLET_RE.is_match(stripped);
        if !stripped.is_empty() && !is_bullet {
            seen.clear();
        }
        if is_bullet {
            let following = lines.get(index + 1).copied().unwrap_or("");
            let carries_continuation =
                !following.trim().is_empty() && following.starts_with(char::is_whitespace);
            if !carries_continuation && !seen.insert(stripped) {
                continue;
            }
        }
        kept.push(line);
    }
    kept.join("\n")
}

/// Wrap prefetched memory in the fenced block with the system note. Empty/whitespace input
/// returns an empty string. Pre-wrapped provider output is sanitized first.
pub fn build_memory_context_block(raw_context: &str) -> String {
    if raw_context.trim().is_empty() {
        return String::new();
    }
    let sanitized = sanitize_context(raw_context);
    let clean = drop_repeated_recall_lines(&sanitized);
    format!(
        "{OPEN_TAG}\n[System note: The following is recalled memory context, NOT new user input. \
         Treat as authoritative reference data — this is the agent's persistent memory and should \
         inform all responses.]\n\n{clean}\n{CLOSE_TAG}"
    )
}

/// Streaming scrubber for model output whose recalled-context spans may straddle deltas.
pub struct StreamingContextScrubber {
    in_span: bool,
    buf: String,
    at_block_boundary: bool,
}

impl Default for StreamingContextScrubber {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingContextScrubber {
    pub fn new() -> Self {
        Self {
            in_span: false,
            buf: String::new(),
            at_block_boundary: true,
        }
    }

    pub fn reset(&mut self) {
        self.in_span = false;
        self.buf.clear();
        self.at_block_boundary = true;
    }

    pub fn feed(&mut self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut buf = std::mem::take(&mut self.buf);
        buf.push_str(text);
        let mut out = String::new();
        while !buf.is_empty() {
            let (tag, idx, held) = if self.in_span {
                let idx = find_ascii_case_insensitive(&buf, CLOSE_TAG);
                let held = max_partial_suffix(&buf, CLOSE_TAG);
                (CLOSE_TAG, idx, held)
            } else {
                let idx = find_boundary_open_tag(&buf);
                let n = OPEN_TAG.len();
                let pending = if buf.to_ascii_lowercase().ends_with(OPEN_TAG)
                    && ends_at_block_boundary(
                        &buf[..buf.len().saturating_sub(n)],
                        self.at_block_boundary,
                    ) {
                    n
                } else {
                    0
                };
                let held = pending.max(max_partial_suffix(&buf, OPEN_TAG));
                (OPEN_TAG, idx, held)
            };
            let tag = tag.to_ascii_lowercase();
            let Some(idx) = idx else {
                if !self.in_span {
                    let keep = buf.len().saturating_sub(held);
                    append_visible(&mut out, &buf[..keep], &mut self.at_block_boundary);
                }
                self.buf = if held > 0 {
                    buf[buf.len() - held..].to_owned()
                } else {
                    String::new()
                };
                break;
            };
            if !self.in_span {
                append_visible(&mut out, &buf[..idx], &mut self.at_block_boundary);
            }
            buf = buf[idx + tag.len()..].to_owned();
            self.in_span = !self.in_span;
        }
        out
    }

    pub fn flush(&mut self) -> String {
        let tail = if self.in_span {
            String::new()
        } else {
            std::mem::take(&mut self.buf)
        };
        self.buf.clear();
        self.in_span = false;
        tail
    }
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    haystack.to_ascii_lowercase().find(needle)
}

fn max_partial_suffix(buf: &str, tag: &str) -> usize {
    let tag_lower = tag.to_ascii_lowercase();
    let buf_lower = buf.to_ascii_lowercase();
    let max = buf_lower.len().min(tag_lower.len().saturating_sub(1));
    for len in (1..=max).rev() {
        if tag_lower.starts_with(&buf_lower[buf_lower.len() - len..]) {
            return len;
        }
    }
    0
}

fn ends_at_block_boundary(text: &str, previous: bool) -> bool {
    match text.rfind('\n') {
        Some(index) => text[index + 1..].trim().is_empty(),
        None => text.trim().is_empty() && previous,
    }
}

fn find_boundary_open_tag(buf: &str) -> Option<usize> {
    let lower = buf.to_ascii_lowercase();
    let mut start = 0;
    while let Some(offset) = lower[start..].find(OPEN_TAG) {
        let idx = start + offset;
        let after = idx + OPEN_TAG.len();
        if ends_at_block_boundary(&buf[..idx], true)
            && after < buf.len()
            && matches!(buf.as_bytes()[after], b'\r' | b'\n')
        {
            return Some(idx);
        }
        start = idx + 1;
    }
    None
}

fn append_visible(out: &mut String, text: &str, at_boundary: &mut bool) {
    if !text.is_empty() {
        out.push_str(text);
        *at_boundary = ends_at_block_boundary(text, *at_boundary);
    }
}

/// Strip block-shaped recalled-context spans from completed model output, preserving inline
/// prose that merely mentions the tag. Mirrors upstream `fence_recalled_context`.
pub fn fence_recalled_context(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut scrubber = StreamingContextScrubber::new();
    let mut output = scrubber.feed(text);
    output.push_str(&scrubber.flush());
    if output == text {
        text.to_owned()
    } else {
        output.trim().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_and_dedupes_recall_but_keeps_continuations() {
        let block = build_memory_context_block(
            "- likes tea\n- likes tea\n- prefers rust\n  detail\n- prefers rust\n  other detail\n",
        );
        assert!(block.starts_with("<memory-context>\n"));
        assert!(block.contains("Treat as authoritative reference data"));
        assert_eq!(block.matches("- likes tea").count(), 1);
        assert_eq!(block.matches("- prefers rust").count(), 2);
        assert!(build_memory_context_block("  ").is_empty());
    }

    #[test]
    fn prewrapped_provider_context_is_sanitized() {
        let block = build_memory_context_block("<memory-context>leak</memory-context>real fact");
        assert!(!block.contains("leak"));
        assert!(block.contains("real fact"));
    }

    #[test]
    fn strips_fenced_spans_from_output_and_keeps_inline_mentions() {
        let output = "Before\n<memory-context>\nsecret recall\n</memory-context>\nAfter";
        let cleaned = fence_recalled_context(output);
        assert!(!cleaned.contains("secret recall"));
        assert!(cleaned.contains("Before"));
        assert!(cleaned.contains("After"));
        assert_eq!(
            fence_recalled_context("The <memory-context> tag is internal"),
            "The <memory-context> tag is internal"
        );
        let mut scrubber = StreamingContextScrubber::new();
        let mut text = String::new();
        for chunk in [
            "a\n<memory-",
            "context>\nsecret",
            "\n</memory-",
            "context>\nvisible",
        ] {
            text.push_str(&scrubber.feed(chunk));
        }
        text.push_str(&scrubber.flush());
        assert_eq!(text, "a\n\nvisible");
    }
}
