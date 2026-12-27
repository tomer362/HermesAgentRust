//! Collapsed paste chips for the composer.
//!
//! Mirrors the bounded subset of upstream `ui-tui/src/domain/pasteExpand.ts`,
//! `ui-tui/src/protocol/paste.ts`, `ui-tui/src/app/pasteStore.ts` and
//! `pasteTokenLabel` needed by the Ratatui client: large pastes collapse into a
//! `[[ … ]]` chip, the chip expands back into editable text, edits inside the
//! expanded span stay attached to it, and folding writes the edited body back
//! into the chip before submission expands every chip in order.

use std::collections::{HashMap, VecDeque};

pub const PASTE_COLLAPSE_LINES: usize = 5;
pub const PASTE_COLLAPSE_CHARS: usize = 2000;
pub const PASTE_TOKEN_MAX_COUNT: usize = 32;
pub const PASTE_TOKEN_MAX_CHARS: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasteToken {
    pub label: String,
    pub text: String,
}

/// A character-index range `[start, end)` in the composer text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasteSpan {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpandedPaste {
    pub value: String,
    pub cursor: usize,
    pub span: PasteSpan,
    pub tokens: Vec<PasteToken>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollapsedPaste {
    pub value: String,
    pub cursor: usize,
    pub tokens: Vec<PasteToken>,
}

pub fn edge_preview(text: &str) -> String {
    let one = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("]]", "] ]");
    let chars: Vec<char> = one.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if chars.len() <= 16 + 28 + 4 {
        return one;
    }
    let head: String = chars[..16].iter().collect();
    let tail: String = chars[chars.len() - 28..].iter().collect();
    format!("{}.. {}", head.trim_end(), tail.trim_start())
}

pub fn paste_token_label(text: &str, line_count: usize) -> String {
    let preview = edge_preview(text);
    let chip = format!("[{line_count} lines]");
    if preview.is_empty() {
        return format!("[[ {chip} ]]");
    }
    if let Some((head, tail)) = preview.split_once(".. ") {
        format!(
            "[[ {}.. {chip} .. {} ]]",
            head.trim_end(),
            tail.trim_start()
        )
    } else {
        format!("[[ {preview} {chip} ]]")
    }
}

pub fn strip_trailing_paste_newlines(text: &str) -> String {
    if text.chars().any(|ch| ch != '\n') {
        text.trim_end_matches('\n').to_owned()
    } else {
        text.to_owned()
    }
}

pub fn should_collapse_paste(cleaned_text: &str, line_count: usize) -> bool {
    line_count >= PASTE_COLLAPSE_LINES || cleaned_text.chars().count() >= PASTE_COLLAPSE_CHARS
}

/// Insert text at a character cursor, padding with spaces when either
/// neighbour is non-whitespace (upstream `insertAtCursor`).
pub fn insert_at_cursor(value: &str, cursor: usize, text: &str, spaced: bool) -> (String, usize) {
    let chars: Vec<char> = value.chars().collect();
    let at = cursor.min(chars.len());
    let mut insert = text.to_owned();
    if spaced {
        let lead = at > 0 && !chars[at - 1].is_whitespace();
        let tail = at < chars.len() && !chars[at].is_whitespace();
        if lead {
            insert.insert(0, ' ');
        }
        if tail {
            insert.push(' ');
        }
    }
    let mut out: String = chars[..at].iter().collect();
    let inserted_chars = insert.chars().count();
    out.push_str(&insert);
    out.extend(chars[at..].iter());
    (out, at + inserted_chars)
}

pub fn prune_tokens(value: &str, tokens: &[PasteToken]) -> Vec<PasteToken> {
    let mut expected: HashMap<&str, usize> = HashMap::new();
    for token in tokens {
        *expected.entry(token.label.as_str()).or_default() += 1;
    }
    // Count occurrences of each known label in the text.
    let chars: Vec<char> = value.chars().collect();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut index = 0usize;
    while index + 1 < chars.len() {
        if chars[index] == '['
            && chars[index + 1] == '['
            && let Some(end) = find_chip_end(&chars, index)
        {
            let label: String = chars[index..end].iter().collect();
            if expected.contains_key(label.as_str()) {
                *counts.entry(label).or_default() += 1;
                index = end;
                continue;
            }
        }
        index += 1;
    }
    tokens
        .iter()
        .filter(|token| {
            counts.get_mut(&token.label).is_some_and(|remaining| {
                if *remaining == 0 {
                    false
                } else {
                    *remaining -= 1;
                    true
                }
            })
        })
        .cloned()
        .collect()
}

fn chip_positions(value: &str) -> Vec<(usize, usize)> {
    let chars: Vec<char> = value.chars().collect();
    let mut out = Vec::new();
    let mut index = 0usize;
    while index + 1 < chars.len() {
        if chars[index] == '['
            && chars[index + 1] == '['
            && let Some(end) = find_chip_end(&chars, index)
        {
            out.push((index, end));
            index = end;
            continue;
        }
        index += 1;
    }
    out
}

/// End index (exclusive) of a `[[ … ]]` chip starting at `start`, stopping at
/// newlines (upstream `PASTE_SNIPPET_RE = /\[\[[^\n]*?\]\]/g`).
fn find_chip_end(chars: &[char], start: usize) -> Option<usize> {
    if chars.get(start) != Some(&'[') || chars.get(start + 1) != Some(&'[') {
        return None;
    }
    let mut index = start + 2;
    while index + 1 < chars.len() {
        if chars[index] == '\n' {
            return None;
        }
        if chars[index] == ']' && chars[index + 1] == ']' {
            return Some(index + 2);
        }
        index += 1;
    }
    None
}

/// Pair every literal chip in `value` with the token carrying the same label,
/// same-label tokens claimed left-to-right (upstream `tokenChips`).
fn matched_chips(value: &str, tokens: &[PasteToken]) -> Vec<(usize, usize, usize)> {
    let mut by_label: HashMap<&str, VecDeque<usize>> = HashMap::new();
    for (index, token) in tokens.iter().enumerate() {
        by_label
            .entry(token.label.as_str())
            .or_default()
            .push_back(index);
    }
    let chars: Vec<char> = value.chars().collect();
    let mut out = Vec::new();
    let mut index = 0usize;
    while index + 1 < chars.len() {
        if chars[index] == '['
            && chars[index + 1] == '['
            && let Some(end) = find_chip_end(&chars, index)
        {
            let label: String = chars[index..end].iter().collect();
            if let Some(token_index) = by_label
                .get_mut(label.as_str())
                .and_then(VecDeque::pop_front)
            {
                out.push((index, end, token_index));
            }
            index = end;
            continue;
        }
        index += 1;
    }
    out
}

pub fn expand_paste_chip(
    value: &str,
    cursor: usize,
    tokens: &[PasteToken],
) -> Option<ExpandedPaste> {
    let chips = matched_chips(value, tokens);
    let (start, end, token_index) = chips
        .iter()
        .copied()
        .find(|(start, end, _)| cursor >= *start && cursor <= *end)
        .or_else(|| chips.last().copied())?;
    let token = tokens.get(token_index)?;
    let chars: Vec<char> = value.chars().collect();
    let text_chars: Vec<char> = token.text.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    out.extend_from_slice(&chars[..start]);
    out.extend_from_slice(&text_chars);
    out.extend_from_slice(&chars[end..]);
    let cursor = start + text_chars.len();
    let mut remaining = tokens.to_vec();
    remaining.remove(token_index);
    Some(ExpandedPaste {
        value: out.into_iter().collect(),
        cursor,
        span: PasteSpan {
            start,
            end: start + text_chars.len(),
        },
        tokens: remaining,
    })
}

/// Keep `span` on the same characters across an edit `prev` → `next`.
pub fn shift_span(prev: &str, next: &str, span: PasteSpan) -> Option<PasteSpan> {
    if prev == next {
        return Some(span);
    }
    let prev: Vec<char> = prev.chars().collect();
    let next: Vec<char> = next.chars().collect();
    let max = prev.len().min(next.len());
    let mut head = 0usize;
    while head < max && prev[head] == next[head] {
        head += 1;
    }
    let mut tail = 0usize;
    while tail < max - head && prev[prev.len() - 1 - tail] == next[next.len() - 1 - tail] {
        tail += 1;
    }
    let old_end = prev.len() - tail;
    let new_end = next.len() - tail;
    let delta = new_end as isize - old_end as isize;
    let mut start = span.start as isize;
    let mut end = span.end as isize;
    if (old_end as isize) <= start {
        start += delta;
        end += delta;
    } else if head > end as usize {
        // after the span: nothing moves
    } else if head >= start as usize && old_end <= end as usize {
        end += delta;
    } else if head <= start as usize && old_end >= end as usize {
        return None;
    } else if head < start as usize {
        start = head as isize;
        end += delta;
    } else {
        end = new_end as isize;
    }
    if end <= start || start < 0 {
        None
    } else {
        Some(PasteSpan {
            start: start as usize,
            end: end as usize,
        })
    }
}

pub fn inside_span(span: Option<PasteSpan>, cursor: usize) -> bool {
    span.is_some_and(|span| cursor > span.start && cursor <= span.end)
}

pub fn collapse_paste_span(
    value: &str,
    span: PasteSpan,
    tokens: &[PasteToken],
) -> Option<CollapsedPaste> {
    let chars: Vec<char> = value.chars().collect();
    if span.start >= span.end || span.end > chars.len() {
        return None;
    }
    if chip_positions(value)
        .into_iter()
        .any(|(start, end)| start < span.end && end > span.start)
    {
        return None;
    }
    let text: String = chars[span.start..span.end].iter().collect();
    let label = paste_token_label(&text, text.split('\n').count());
    let token = PasteToken {
        label: label.clone(),
        text,
    };
    let before: String = chars[..span.start].iter().collect();
    let before_count = before.matches(&label).count();
    let mut at = tokens.len();
    let mut seen = 0usize;
    for (index, existing) in tokens.iter().enumerate() {
        if existing.label == label {
            if seen == before_count {
                at = index;
                break;
            }
            seen += 1;
        }
    }
    let mut next_tokens = tokens.to_vec();
    next_tokens.insert(at, token);
    let mut out: String = before;
    out.push_str(&label);
    out.extend(chars[span.end..].iter());
    Some(CollapsedPaste {
        value: out,
        cursor: span.start + label.chars().count(),
        tokens: next_tokens,
    })
}

/// Resolve every `[[ … ]]` paste chip to its body. Repeated labels expand in
/// submission order. This is `expandTokens` for paste-only token lists.
pub fn expand_paste_tokens(value: &str, tokens: &[PasteToken]) -> String {
    let mut by_label: HashMap<&str, VecDeque<&PasteToken>> = HashMap::new();
    for token in tokens {
        by_label
            .entry(token.label.as_str())
            .or_default()
            .push_back(token);
    }
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::new();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] == '['
            && chars.get(index + 1) == Some(&'[')
            && let Some(end) = find_chip_end(&chars, index)
        {
            let label: String = chars[index..end].iter().collect();
            if let Some(token) = by_label
                .get_mut(label.as_str())
                .and_then(VecDeque::pop_front)
            {
                out.push_str(&token.text);
                index = end;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out.trim().to_owned()
}

pub fn trim_tokens(tokens: Vec<PasteToken>) -> Vec<PasteToken> {
    let mut total = 0usize;
    let mut out = Vec::new();
    for token in tokens.into_iter().rev() {
        let size = token.text.chars().count();
        if out.len() >= PASTE_TOKEN_MAX_COUNT || total + size > PASTE_TOKEN_MAX_CHARS {
            break;
        }
        total += size;
        out.push(token);
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(middle: &str) -> String {
        (0..60)
            .map(|index| {
                if index == 30 {
                    middle.to_owned()
                } else {
                    format!("line {}", index + 1)
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn expands_edits_and_folds_the_same_paste_back_into_a_chip() {
        let body = lines("line 31");
        let label = paste_token_label(&body, 60);
        let token = PasteToken {
            label: label.clone(),
            text: body.clone(),
        };
        let draft = format!("review: {label}");
        let expanded = expand_paste_chip(&draft, draft.chars().count(), &[token]).unwrap();
        assert_eq!(expanded.value, format!("review: {body}"));
        let at = expanded.value.find("line 30").unwrap();
        let mut value = format!("{}EDITED {}", &expanded.value[..at], &expanded.value[at..]);
        let mut span = shift_span(&expanded.value, &value, expanded.span).unwrap();
        for next in [format!("{value}!"), format!("please {value}!")] {
            span = shift_span(&value, &next, span).unwrap();
            value = next;
        }
        let collapsed = collapse_paste_span(&value, span, &expanded.tokens).unwrap();
        let sent = expand_paste_tokens(&collapsed.value, &collapsed.tokens);
        assert_eq!(
            sent,
            format!(
                "please review: {}!",
                body.replace("line 30", "EDITED line 30")
            )
        );
        assert!(collapsed.value.starts_with("please review: [["));
    }

    #[test]
    fn keeps_two_same_label_pastes_on_their_own_bodies() {
        let label = paste_token_label(&lines("line 31"), 60);
        let a = PasteToken {
            label: label.clone(),
            text: lines("ALPHA"),
        };
        let b = PasteToken {
            label: label.clone(),
            text: lines("BRAVO"),
        };
        let mut value = format!("one {label} two {label}");
        let mut tokens = vec![a, b];
        let first_at = value.find(&label).unwrap();
        let expanded =
            expand_paste_chip(&value, value[..first_at].chars().count(), &tokens).unwrap();
        let edited = expanded.value.replace("ALPHA", "ALPHA-2");
        let span = shift_span(&expanded.value, &edited, expanded.span).unwrap();
        let collapsed = collapse_paste_span(&edited, span, &expanded.tokens).unwrap();
        value = collapsed.value;
        tokens = collapsed.tokens;
        let last_at = value.rfind(&label).unwrap();
        let expanded =
            expand_paste_chip(&value, value[..last_at].chars().count(), &tokens).unwrap();
        let edited = expanded.value.replace("BRAVO", "BRAVO-2");
        let span = shift_span(&expanded.value, &edited, expanded.span).unwrap();
        let collapsed = collapse_paste_span(&edited, span, &expanded.tokens).unwrap();
        value = collapsed.value;
        tokens = collapsed.tokens;
        assert_eq!(
            expand_paste_tokens(&value, &tokens),
            format!("one {} two {}", lines("ALPHA-2"), lines("BRAVO-2"))
        );
    }

    #[test]
    fn refuses_to_fold_a_span_holding_another_chip() {
        let body = lines("middle");
        let label = paste_token_label(&body, 60);
        let token = PasteToken {
            label: label.clone(),
            text: body,
        };
        let expanded = expand_paste_chip(&label, 0, &[token]).unwrap();
        let value = format!("{}[[ image ]]", expanded.value);
        let span = shift_span(&expanded.value, &value, expanded.span).unwrap();
        assert!(collapse_paste_span(&value, span, &expanded.tokens).is_none());
    }

    #[test]
    fn labels_thresholds_and_prose_helpers_match_bounds() {
        let body = lines("line 31");
        let label = paste_token_label(&body, 60);
        assert!(label.starts_with("[[ line 1"), "{label}");
        assert!(label.contains("[60 lines]"), "{label}");
        assert!(label.ends_with("]]"), "{label}");
        assert_eq!(strip_trailing_paste_newlines("a\nb\n\n"), "a\nb");
        assert_eq!(strip_trailing_paste_newlines("\n\n"), "\n\n");
        assert!(should_collapse_paste("a\nb\nc\nd\ne", 5));
        assert!(!should_collapse_paste("a\nb", 2));
        assert!(should_collapse_paste(&"x".repeat(2000), 1));
        let (value, cursor) = insert_at_cursor("ab", 1, "[[ x ]]", true);
        assert_eq!(value, "a [[ x ]] b");
        assert_eq!(cursor, 10);
    }
}
