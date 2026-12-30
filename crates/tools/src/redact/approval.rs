//! Approval-prompt display sanitizer (`agent/redact_approval_display.py`).
//!
//! The copy a human approves must show everything that will run: invisible controls, format and
//! private-use code points, line/paragraph separators and blank-rendering glyphs become visible
//! escapes; padding that could push the tail off screen collapses to a marker while real
//! indentation is kept. Displays are redacted first (`redact_approval_display`) so credentials
//! never reach an approval prompt either.

use regex::Regex;
use std::sync::LazyLock;

/// Code points that render blank but are ordinary letters/marks in Unicode.
fn is_blank_glyph(ch: char) -> bool {
    matches!(
        ch,
        '\u{034f}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{17b4}'
            | '\u{17b5}'
            | '\u{180b}'..='\u{180d}'
            | '\u{180f}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{ffa0}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{e0100}'..='\u{e01ef}'
    )
}

/// Best-effort Unicode category C* / Zl / Zp classification for the bounded set that can hide or
/// reorder text in an approval prompt (ASCII controls, C1 controls, format characters, private
/// use, line/paragraph separators, noncharacters).
fn is_hidden_char(ch: char) -> bool {
    let code = ch as u32;
    if code <= 0x1f || (0x7f..=0x9f).contains(&code) {
        return true;
    }
    matches!(
        code,
        0x00ad
            | 0x0600..=0x0605
            | 0x061c
            | 0x06dd
            | 0x070f
            | 0x0890..=0x0891
            | 0x08e2
            | 0x180e
            | 0x200b..=0x200f
            | 0x2028..=0x202e
            | 0x2060..=0x2064
            | 0x2066..=0x206f
            | 0xfeff
            | 0xfff9..=0xfffb
            | 0xfffe..=0xffff
            | 0xfdd0..=0xfdef
            | 0xf0000..=0xffffd
            | 0x100000..=0x10fffd
            | 0xe000..=0xf8ff
            | 0x13430..=0x1343f
            | 0x1bca0..=0x1bca3
            | 0x1d173..=0x1d17a
            | 0xe0001
            | 0xe0020..=0xe007f
    )
}

fn is_prose_hidden(ch: char) -> bool {
    let code = ch as u32;
    code <= 0x1f
        || (0x7f..=0x9f).contains(&code)
        || matches!(code, 0x2028 | 0x2029 | 0x202a..=0x202e | 0x2066..=0x2069)
}

fn unicode_escape(ch: char) -> String {
    match ch {
        '\t' => "\\t".to_owned(),
        '\n' => "\\n".to_owned(),
        '\r' => "\\r".to_owned(),
        ch if (ch as u32) <= 0xff => format!("\\x{:02x}", ch as u32),
        ch if (ch as u32) <= 0xffff => format!("\\u{:04x}", ch as u32),
        ch => format!("\\U{:08x}", ch as u32),
    }
}

fn escape_approval_run(run: &str, prose: bool) -> String {
    let mut out = String::new();
    let mut chars = run.chars().peekable();
    while let Some(ch) = chars.next() {
        let mut count = 1usize;
        while chars.peek() == Some(&ch) {
            chars.next();
            count += 1;
        }
        let hidden = if prose {
            is_prose_hidden(ch)
        } else {
            is_blank_glyph(ch) || is_hidden_char(ch)
        };
        if !hidden {
            for _ in 0..count {
                out.push(ch);
            }
            continue;
        }
        let escaped = unicode_escape(ch);
        if count >= 4 {
            out.push_str(&format!("⟨{escaped} ×{count}⟩"));
        } else {
            for _ in 0..count {
                out.push_str(&escaped);
            }
        }
    }
    out
}

const APPROVAL_SPACE: &str = " \t\u{00a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{202f}\u{205f}\u{3000}";

fn is_approval_space(ch: char) -> bool {
    APPROVAL_SPACE.contains(ch)
}

static APPROVAL_NON_ASCII_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\x20-\x7e\t\n]+").expect("approval non-ascii regex"));

static APPROVAL_BLANK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\n(?:[ \t\x{00a0}\x{1680}\x{2000}-\x{200a}\x{202f}\x{205f}\x{3000}]*\n){3,}")
        .expect("approval blank lines regex")
});

fn collapse_blank_lines(text: &str) -> String {
    APPROVAL_BLANK_RE
        .replace_all(text, |captures: &regex::Captures<'_>| {
            let count = captures[0].matches('\n').count().saturating_sub(1);
            format!("\n⟨+{count} blank lines⟩\n")
        })
        .into_owned()
}

fn collapse_padding_line(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut index = 0usize;
    let mut leading_spaces = 0usize;
    while index < chars.len() && is_approval_space(chars[index]) {
        leading_spaces += 1;
        index += 1;
    }
    if leading_spaces >= 65 {
        out.push(' ');
        out.push_str(&format!("⟨+{leading_spaces} whitespace chars⟩"));
        out.push(' ');
    } else {
        for ch in &chars[..index] {
            out.push(*ch);
        }
    }
    while index < chars.len() {
        if is_approval_space(chars[index]) {
            let start = index;
            while index < chars.len() && is_approval_space(chars[index]) {
                index += 1;
            }
            let run = index - start;
            let preceded_by_visible = start > 0 && !is_approval_space(chars[start - 1]);
            if run >= 21 && preceded_by_visible {
                out.push(' ');
                out.push_str(&format!("⟨+{run} whitespace chars⟩"));
                out.push(' ');
            } else {
                for ch in &chars[start..index] {
                    out.push(*ch);
                }
            }
            continue;
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn collapse_padding(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&collapse_padding_line(line));
    }
    out
}

/// Make hidden content in an approval-prompt string visible; clean text comes back unchanged.
/// `prose=true` is the lighter pass for question text (controls, bidi controls, separators and
/// padding; ZWJ/ZWNJ and variation selectors stay for emoji and scripts that need them).
pub fn sanitize_command_for_display(text: &str, prose: bool) -> String {
    if text.is_empty() {
        return String::new();
    }
    let escaped = APPROVAL_NON_ASCII_RE
        .replace_all(text, |captures: &regex::Captures<'_>| {
            escape_approval_run(&captures[0], prose)
        })
        .into_owned();
    let out = collapse_blank_lines(&escaped);
    collapse_padding(&out)
}

/// Secret redaction plus hidden-character sanitisation for every approval surface.
pub fn redact_approval_display(text: &str, force: bool, prose: bool) -> String {
    let redacted = super::redact_sensitive_text(text, force);
    sanitize_command_for_display(&redacted, prose)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_text_is_unchanged_and_invisible_content_becomes_visible() {
        for clean in [
            "rm -rf build",
            "echo 'hello'\nls -la",
            "python3 -c \"print('héllo')\"",
            "  indented line",
        ] {
            assert_eq!(
                sanitize_command_for_display(clean, false),
                clean,
                "{clean:?}"
            );
        }
        assert_eq!(sanitize_command_for_display("", false), "");
        let hidden = "echo a\u{200b}b\x1b[31mred\u{202e}txt\u{2800}end";
        let out = sanitize_command_for_display(hidden, false);
        assert!(out.contains("\\u200b"), "{out}");
        assert!(out.contains("\\x1b"), "{out}");
        assert!(out.contains("\\u202e"), "{out}");
        assert!(out.contains("\\u2800"), "{out}");
        assert!(!out.contains('\u{200b}'));
        // 4+ repeats collapse into a counted marker.
        let repeated = format!("x{}y", "\u{200b}".repeat(5));
        let out = sanitize_command_for_display(&repeated, false);
        assert!(out.contains("⟨\\u200b ×5⟩"), "{out}");
        // \r is visible too, real newlines/tabs remain.
        assert!(sanitize_command_for_display("a\rb\tc", false).contains("\\r"));
        assert!(sanitize_command_for_display("a\n\tb", false).contains('\n'));
    }

    #[test]
    fn prose_mode_keeps_variation_selectors_and_zero_width_joiners() {
        let text = "emoji 👨\u{200d}👩 and \u{fe0f} variation";
        assert_eq!(sanitize_command_for_display(text, true), text);
        let bidi = "safe\u{202e}evil";
        let out = sanitize_command_for_display(bidi, true);
        assert!(out.contains("\\u202e"), "{out}");
        assert!(!out.contains('\u{202e}'));
    }

    #[test]
    fn padding_and_blank_line_runs_collapse_while_indentation_survives() {
        let padded = format!("ok{}tail", " ".repeat(30));
        let out = sanitize_command_for_display(&padded, false);
        assert!(out.contains("⟨+30 whitespace chars⟩"), "{out}");
        assert!(!out.contains(&" ".repeat(30)));
        let indent = format!("{}indent", " ".repeat(16));
        assert_eq!(sanitize_command_for_display(&indent, false), indent);
        let huge_indent = format!("{}indent", " ".repeat(70));
        let out = sanitize_command_for_display(&huge_indent, false);
        assert!(out.contains("⟨+70 whitespace chars⟩"), "{out}");
        let blank = "first\n\n\n\n\nlast";
        let out = sanitize_command_for_display(blank, false);
        assert!(out.contains("⟨+4 blank lines⟩"), "{out}");
        assert!(out.contains("first") && out.contains("last"), "{out}");
    }

    #[test]
    fn approval_display_redacts_secrets_before_sanitising() {
        let out = redact_approval_display(
            "curl -H 'Authorization: Bearer abcdef0123456789abcdef' https://example.com\u{200b}",
            true,
            false,
        );
        assert!(!out.contains("abcdef0123456789abcdef"), "{out}");
        assert!(out.contains("Authorization: Bearer "), "{out}");
        assert!(out.contains("\\u200b"), "{out}");
    }
}
