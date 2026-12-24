//! Control/zero-width and ANSI CSI-split prefix-token masking (`agent/redact_control_split.py`).
//!
//! A credential split by control or zero-width characters (`sk-abc\x1bdef...`,
//! `ghp_abc\n123...`) or wrapped in ANSI colour codes escapes the contiguous prefix matcher.
//! Match on a shadow copy with that noise removed, then mask the corresponding original span.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

use super::provider_tokens;

static CONTROL_CHARS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\x00-\x1f\x7f\u200b-\u200f\u2028-\u202f\u2060\ufeff]")
        .expect("control char regex")
});

/// A complete escape sequence: 7-/8-bit CSI, nF (`ESC ( B`), SS2/SS3 + one char and the
/// cursor escapes `ESC 7/8/=/>/M`. Matched only at an introducer; unterminated OSC/DCS
/// strings are not matched so one stray ESC never swallows the rest of the text.
static CSI_SEQ: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:\x1b\[|\x9b)[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]",
        r"|\x1b(?:[\x20-\x2f]+[\x30-\x7e]|[NO][^\x00-\x1f\x7f]|[78=>M])"
    ))
    .expect("CSI sequence regex")
});

const TOKEN_BODY_CHARS: &str =
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-.+/";

struct Shadow {
    text: String,
    chars: Vec<char>,
    noise: Vec<bool>,
    orig_idx: Vec<usize>,
    byte_positions: Vec<usize>,
}

fn shadow(text: &str) -> Shadow {
    let orig: Vec<char> = text.chars().collect();
    let mut shadow_chars = Vec::with_capacity(orig.len());
    let mut noise = vec![false; orig.len()];
    let mut orig_idx = Vec::with_capacity(orig.len());
    let mut index = 0usize;
    while index < orig.len() {
        let ch = orig[index];
        if matches!(ch, '\x1b' | '\u{9b}') {
            // Match a CSI sequence starting at this char. Build a tiny slice from the original
            // byte offset to avoid scanning past the introducer.
            let byte = orig[..index].iter().map(|c| c.len_utf8()).sum::<usize>();
            if let Some(found) = CSI_SEQ.find_at(text, byte)
                && found.start() == byte
            {
                let seq_chars = text[found.start()..found.end()].chars().count();
                for offset in 0..seq_chars {
                    if index + offset < noise.len() {
                        noise[index + offset] = true;
                    }
                }
                index += seq_chars;
                continue;
            }
        }
        if CONTROL_CHARS.is_match(&ch.to_string()) {
            noise[index] = true;
        } else {
            shadow_chars.push(ch);
            orig_idx.push(index);
        }
        index += 1;
    }
    let mut text = String::with_capacity(shadow_chars.len());
    let mut byte_positions = Vec::with_capacity(shadow_chars.len() + 1);
    let mut offset = 0usize;
    for ch in &shadow_chars {
        byte_positions.push(offset);
        text.push(*ch);
        offset += ch.len_utf8();
    }
    byte_positions.push(offset);
    Shadow {
        text,
        chars: shadow_chars,
        noise,
        orig_idx,
        byte_positions,
    }
}

fn shadow_char_at_byte(shadow: &Shadow, byte: usize) -> usize {
    shadow
        .byte_positions
        .partition_point(|position| *position <= byte)
        .saturating_sub(1)
        .min(shadow.chars.len())
}

struct Candidate {
    start: usize,
    end: usize,
}

fn candidate_spans(text_chars: &[char], shadow: &Shadow) -> Vec<Candidate> {
    let mut spans = Vec::new();
    let mut search = 0usize;
    while search < shadow.text.len() {
        let Some(found) = provider_tokens::TOKEN.find_at(&shadow.text, search) else {
            break;
        };
        let next_search = found.start()
            + shadow.text[found.start()..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
        if found.start() >= found.end() {
            search = next_search;
            continue;
        }
        let shadow_start = shadow_char_at_byte(shadow, found.start());
        let shadow_end = shadow_char_at_byte(shadow, found.end().saturating_sub(1)) + 1;
        if shadow_start >= shadow_end || shadow_end > shadow.orig_idx.len() {
            search = next_search;
            continue;
        }
        let start = shadow.orig_idx[shadow_start];
        let mut end = shadow.orig_idx[shadow_end - 1] + 1;

        let mut skip = false;
        if let Some(previous) = shadow_start
            .checked_sub(1)
            .and_then(|index| shadow.chars.get(index))
            .copied()
        {
            if previous.is_ascii_alphanumeric() {
                skip = true;
            } else if matches!(previous, '-' | '_') {
                let field = live_field(text_chars, &shadow.noise, start, end);
                if provider_tokens::is_glued_identifier(&field, Some(previous)) {
                    skip = true;
                }
            }
        }
        let shadow_next = shadow.chars.get(shadow_end).copied();
        if shadow_next.is_some_and(|ch| ch.is_ascii_alphanumeric()) {
            skip = true;
        }

        let mut clipped = false;
        if let Some(line_break) =
            (start..end).find(|index| matches!(text_chars[*index], '\n' | '\r'))
        {
            let boundary = shadow
                .orig_idx
                .iter()
                .position(|orig| *orig >= line_break)
                .unwrap_or(shadow.orig_idx.len());
            if boundary <= shadow_start {
                search = next_search;
                continue;
            }
            // Only clip when the first line itself already holds a complete token (for
            // example `sk-learn-config.` followed by a line with `ghp_...`, where the glued
            // sk token swallowed the next line in the shadow). A token genuinely split by
            // the newline keeps its whole shadow span so both fragments are masked.
            let first_line: String = shadow.chars[shadow_start..boundary].iter().collect();
            if provider_tokens::TOKEN.find(&first_line).is_some() {
                // Clip to the last shadow char before the line break so trailing noise (e.g.
                // an ANSI reset before CRLF) stays outside the masked span and the next line
                // survives.
                end = shadow.orig_idx[boundary - 1] + 1;
                clipped = true;
                if start >= end {
                    search = next_search;
                    continue;
                }
            }
        }
        let span_noise = shadow.noise[start..end].iter().any(|noise| *noise);
        let glued_left = start > 0 && shadow.noise[start - 1];
        if clipped && !(span_noise || glued_left) {
            // A complete token before a newline: the ordinary contiguous pass masks it
            // without joining the next line. Rescan from inside the match so a later key on
            // the next line is still discovered.
            search = next_search;
            continue;
        }
        let mut trimmed_end = end;
        while trimmed_end > start
            && text_chars[trimmed_end - 1] == '='
            && !shadow.noise[trimmed_end - 1]
        {
            trimmed_end -= 1;
        }
        if text_chars[..trimmed_end]
            .iter()
            .enumerate()
            .skip(start)
            .any(|(index, ch)| !shadow.noise[index] && !TOKEN_BODY_CHARS.contains(*ch))
        {
            skip = true;
        }
        if text_chars.get(end) == Some(&'=') && !shadow.noise[end] {
            skip = true;
        }
        if skip {
            search = next_search;
            continue;
        }
        spans.push(Candidate { start, end });
        search = if clipped { next_search } else { found.end() };
    }
    spans.sort_by_key(|span| (span.start, span.end));
    let mut merged: Vec<Candidate> = Vec::new();
    for span in spans {
        if let Some(last) = merged.last_mut()
            && span.start < last.end
        {
            last.end = last.end.max(span.end);
            continue;
        }
        merged.push(span);
    }
    merged
}

fn live_field(text_chars: &[char], noise: &[bool], start: usize, end: usize) -> String {
    let mut field = String::new();
    for (index, ch) in text_chars.iter().enumerate().take(end).skip(start) {
        if matches!(ch, '\t' | '\n' | '\r') {
            break;
        }
        if !noise[index] {
            field.push(*ch);
        }
    }
    field
}

/// Mask prefix tokens split by control/zero-width characters or CSI sequences. Returns `None`
/// when the text contains no control/CSI noise or no candidate span was masked.
pub(crate) fn mask_control_split_tokens(text: &str) -> Option<Cow<'_, str>> {
    if !text.contains('\u{9b}') && CONTROL_CHARS.find(text).is_none() {
        return None;
    }
    let shadow = shadow(text);
    if shadow.text.len() == text.len() {
        return None;
    }
    let text_chars: Vec<char> = text.chars().collect();
    let spans = candidate_spans(&text_chars, &shadow);
    if spans.is_empty() {
        return None;
    }
    let mut byte_offsets = Vec::with_capacity(text_chars.len() + 1);
    let mut offset = 0usize;
    for ch in &text_chars {
        byte_offsets.push(offset);
        offset += ch.len_utf8();
    }
    byte_offsets.push(offset);
    let mut out = String::with_capacity(text.len());
    let mut position = 0usize;
    for span in spans {
        if span.start < position {
            continue;
        }
        out.push_str(&text[byte_offsets[position]..byte_offsets[span.start]]);
        let cleaned: String = text_chars[span.start..span.end]
            .iter()
            .enumerate()
            .filter(|(index, _)| !shadow.noise[span.start + index])
            .map(|(_, ch)| *ch)
            .collect();
        out.push_str(&provider_tokens::nonreusable(&cleaned));
        position = span.end;
    }
    out.push_str(&text[byte_offsets[position]..]);
    Some(Cow::Owned(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redact(text: &str) -> String {
        provider_tokens::mask(text).into_owned()
    }

    #[test]
    fn masks_csi_wrapped_and_split_tokens_keeping_colour_codes() {
        let body = "a".repeat(24);
        for (before, after) in [
            ("\x1b[32m", "\x1b[0m"),
            ("\x1b[38;5;200m", "\x1b[?25h"),
            ("\u{9b}31m", "\u{9b}0m"),
        ] {
            let result = redact(&format!("{before}sk-{body}{after}"));
            assert!(!result.contains(&body[..12]), "{result}");
            assert!(
                result.starts_with(before) && result.ends_with(after),
                "{result}"
            );
        }
        let result = redact(&format!("sk-{}\x1b[31m{}", "a".repeat(12), "b".repeat(12)));
        assert!(!result.contains(&"a".repeat(12)));
        assert!(!result.contains(&"b".repeat(12)));
    }

    #[test]
    fn split_remainder_before_newline_masks_and_next_line_survives() {
        let head = format!("sk-{}", "a".repeat(15));
        let mid = "b".repeat(25);
        for ending in ["\n", "\x1b[0m\r\n"] {
            let text = format!("{head}\x1b{mid}{ending}button [ref=e3]");
            let result = redact(&text);
            assert!(!result.contains(&mid), "{result}");
            assert!(
                result.ends_with(&format!("{ending}button [ref=e3]")),
                "{result}"
            );
        }
        let body = "a".repeat(24);
        for after in ["\x1b[0m", ""] {
            let text = format!("\x1b[32msk-{body}{after}\nbutton [ref=e3]");
            let result = redact(&text);
            assert!(!result.contains(&body[..12]), "{result}");
            assert!(result.starts_with("\x1b[32m"), "{result}");
            assert!(
                result.ends_with(&format!("{after}\nbutton [ref=e3]")),
                "{result}"
            );
        }
        let token = format!("ghp_{}", "F".repeat(29));
        let text = format!("{token}\x1b[0m\nbutton [ref=e3]");
        let result = redact(&text);
        assert!(!result.contains(&"F".repeat(20)), "{result}");
        assert!(result.ends_with("\x1b[0m\nbutton [ref=e3]"), "{result}");
    }

    #[test]
    fn orphan_escapes_and_coloured_prose_are_untouched() {
        for text in [
            "sk-aaaaa\x1bNOT TOKEN, prose!\x1b[31mbbbbbbbbbb end",
            "\x1b[1mbold\x1b[0m plain \x1b[32msk-learn\x1b[0m",
            "backup-sk-\x1blearn-model-weights-final",
            "scikit-\x1blearn",
            "x_sk-le\u{200b}arn_rate_schedule_v2",
            "task_sk-learn\tpip\tInstalled2024Version",
            "x-fc-config\tValue123\nNextLine",
            "my-xoxb-not-a-token-name\tAbc123Def456Ghi789\n",
            "backup-sk-\x1blearn-model-weights-final\nVersion1234567890abcdef",
            "see /usr/lib/\x1bfoo/bar.so",
            "https://example.com/a\u{200b}/b/c",
        ] {
            assert_eq!(redact(text), text, "{text:?}");
        }
    }

    #[test]
    fn glued_short_runs_split_by_control_are_masked_whole() {
        for split in ["\x1b", "\u{200b}"] {
            let result = redact(&format!(
                "msg='log-ghp_Lx7zP2mX9vLk4nR{split}t8wYb1cDf6gHj3s'"
            ));
            assert!(!result.contains("t8wYb1cDf6gHj3s"), "{result}");
        }
        let text = "my-sk-learn-config.\nghp_Lx7zP2\u{200b}mX9vLk4nRt8wYb1cDf6gHj3sA0".to_owned();
        let result = redact(&text);
        assert!(result.starts_with("my-sk-learn-config.\n"), "{result}");
        assert!(!result.contains("mX9vLk4n"), "{result}");
    }

    #[test]
    fn non_csi_escapes_and_base64_glc_tail_are_masked() {
        for seq in [
            "\x1b(B\x1b[m",
            "\x1b(B",
            "\x1b7",
            "\x1b8",
            "\x1bM",
            "\x1bOA",
        ] {
            let body = "Q".repeat(40);
            let text = format!("\x1b[31mOPENAI key:{seq}sk-proj-{body}");
            let result = redact(&text);
            assert!(!result.contains(&body[..12]), "{result}");
        }
        // base64 payload with "==" padding and with "+" in the body.
        let payload = b"{\"o\":\"1234567\",\"n\":\"stack-xx\",\"k\":\"Zq9\"}";
        let token = format!("glc_{}", base64_encode(payload));
        for split in ["\u{200b}", "\x1b", "\x1b[32m"] {
            let text = format!("{}{split}{} done", &token[..30], &token[30..]);
            let result = redact(&text);
            assert!(!result.contains(&token[34..token.len() - 4]), "{result}");
            assert!(result.ends_with(" done"), "{result}");
        }
    }

    fn base64_encode(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
            let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
            let combined = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((combined >> 18) & 63) as usize] as char);
            out.push(TABLE[((combined >> 12) & 63) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((combined >> 6) & 63) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(combined & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }
}
