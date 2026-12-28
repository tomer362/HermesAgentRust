//! Bounded Markdown -> Telegram MarkdownV2 conversion, modelled on the legacy (non-rich) send
//! path in upstream `plugins/platforms/telegram/telegram_markdown.py`.
//!
//! Only constructs that have a direct MarkdownV2 equivalent are emitted (bold, italic,
//! strikethrough, spoiler, inline code, fenced code, links); everything else is escaped. Plain
//! text without any formatting returns `None` so callers keep sending byte-identical bodies with
//! no `parse_mode`, preserving existing behaviour and tests.

const SPECIAL: &[char] = &[
    '_', '*', '[', ']', '(', ')', '~', '`', '>', '#', '+', '-', '=', '|', '{', '}', '.', '!', '\\',
];

/// Escape one literal run for MarkdownV2.
pub fn escape_markdown_v2(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        if SPECIAL.contains(&ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn escape_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 4);
    for ch in text.chars() {
        if matches!(ch, '`' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn escape_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len() + 4);
    for ch in url.chars() {
        if matches!(ch, ')' | '(' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn safe_link_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("tg://")
        || lower.starts_with("mailto:")
}

struct Formatter {
    chars: Vec<char>,
    pos: usize,
    output: String,
    formatted: bool,
    depth: usize,
    expandable_quote: bool,
}

impl Formatter {
    fn new(input: &str) -> Self {
        Self {
            chars: input.chars().collect(),
            pos: 0,
            output: String::new(),
            formatted: false,
            depth: 0,
            expandable_quote: false,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn starts_with(&self, needle: &str) -> bool {
        let needle: Vec<char> = needle.chars().collect();
        self.chars
            .get(self.pos..self.pos + needle.len())
            .is_some_and(|slice| slice == needle.as_slice())
    }

    fn find_from(&self, start: usize, needle: &str) -> Option<usize> {
        let needle: Vec<char> = needle.chars().collect();
        if needle.is_empty() || start >= self.chars.len() {
            return None;
        }
        (start..=self.chars.len().saturating_sub(needle.len()))
            .find(|index| self.chars.get(*index..*index + needle.len()) == Some(needle.as_slice()))
    }

    fn render(mut self) -> (String, bool) {
        self.render_inline(None);
        (self.output, self.formatted)
    }

    fn render_inline(&mut self, stop: Option<&str>) {
        while self.pos < self.chars.len() {
            if let Some(stop) = stop
                && self.starts_with(stop)
            {
                return;
            }
            // Escaped literal character: keep escaped escaped.
            // Escaped literal character: keep escaped escaped.
            if self.peek() == Some('\\')
                && let Some(next) = self.chars.get(self.pos + 1).copied()
                && SPECIAL.contains(&next)
            {
                // A backslash-escaped markdown character is literal text; escape both the
                // backslash and the character for MarkdownV2.
                self.output.push_str("\\\\");
                self.output.push('\\');
                self.output.push(next);
                self.pos += 2;
                continue;
            }
            // Blockquote markers are only syntax at the start of a line (`>` regular,
            // `**>` expandable quote opener); mid-line `>` stays escaped literal text.
            if (self.pos == 0 || self.chars.get(self.pos.wrapping_sub(1)) == Some(&'\n'))
                && self.starts_with("**>")
            {
                self.output.push_str("**>");
                self.pos += 3;
                if self.peek() == Some(' ') {
                    self.pos += 1;
                }
                self.formatted = true;
                self.expandable_quote = true;
                continue;
            }
            if (self.pos == 0 || self.chars.get(self.pos.wrapping_sub(1)) == Some(&'\n'))
                && self.peek() == Some('>')
            {
                self.output.push('>');
                self.pos += 1;
                if self.peek() == Some(' ') {
                    self.pos += 1;
                }
                self.formatted = true;
                continue;
            }
            // The closing `||` of an expandable quote is syntax only at the end of its last quote
            // line; a raw `||` before a continued quote line is escaped literal text.
            if self.expandable_quote && self.starts_with("||") {
                let closes = match self.chars.get(self.pos + 2).copied() {
                    None => true,
                    Some('\n') => {
                        let mut next = self.pos + 3;
                        while self.chars.get(next) == Some(&' ') {
                            next += 1;
                        }
                        !(self.chars.get(next) == Some(&'>')
                            || self.chars.get(next..next + 3) == Some(&['*', '*', '>']))
                    }
                    Some(_) => false,
                };
                if closes {
                    self.output.push_str("||");
                    self.pos += 2;
                    self.expandable_quote = false;
                    self.formatted = true;
                    continue;
                }
            }
            if self.starts_with("```") && self.try_fence() {
                continue;
            }
            if self.peek() == Some('`') && self.try_inline_code() {
                continue;
            }
            if self.peek() == Some('[') && self.try_link() {
                continue;
            }
            if self.starts_with("||") && self.try_wrap("||", "||", "||", "||") {
                continue;
            }
            if self.starts_with("~~") && self.try_wrap("~~", "~~", "~", "~") {
                continue;
            }
            if self.starts_with("**") && self.try_wrap("**", "**", "*", "*") {
                continue;
            }
            if self.starts_with("__") && self.try_wrap("__", "__", "*", "*") {
                continue;
            }
            if let Some(ch) = self.peek() {
                if matches!(ch, '*' | '_') && self.try_emphasis(ch) {
                    continue;
                }
                if SPECIAL.contains(&ch) {
                    self.output.push('\\');
                }
                // Preserve run of plain characters in one push for readability.
                self.output.push(ch);
                self.pos += 1;
            }
        }
    }

    fn try_fence(&mut self) -> bool {
        let Some(end) = self.find_from(self.pos + 3, "```") else {
            return false;
        };
        let body: String = self.chars[self.pos + 3..end].iter().collect();
        let (language, code) = match body.split_once('\n') {
            Some((first, rest))
                if !first.trim().is_empty() && !first.trim().contains(char::is_whitespace) =>
            {
                let lang = first.trim();
                if lang
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '_' | '.'))
                {
                    (Some(lang.to_owned()), rest.to_owned())
                } else {
                    (None, body.clone())
                }
            }
            _ => (None, body.clone()),
        };
        let code = code.strip_suffix('\n').unwrap_or(&code).to_owned();
        self.output.push_str("```");
        if let Some(language) = language {
            self.output.push_str(&language);
        }
        self.output.push('\n');
        self.output.push_str(&escape_code(&code));
        self.output.push_str("\n```");
        self.pos = end + 3;
        self.formatted = true;
        true
    }

    fn try_inline_code(&mut self) -> bool {
        // Do not double-treat a triple fence as inline code.
        if self.starts_with("```") {
            return false;
        }
        let Some(end) = self.find_from(self.pos + 1, "`") else {
            return false;
        };
        let content: String = self.chars[self.pos + 1..end].iter().collect();
        if content.contains('\n') || content.is_empty() {
            return false;
        }
        self.output.push('`');
        self.output.push_str(&escape_code(&content));
        self.output.push('`');
        self.pos = end + 1;
        self.formatted = true;
        true
    }

    fn try_link(&mut self) -> bool {
        let Some(close_label) = self.find_from(self.pos + 1, "](") else {
            return false;
        };
        if close_label == self.pos + 1 {
            return false;
        }
        let url_start = close_label + 2;
        let mut cursor = url_start;
        let mut depth = 1usize;
        let close_url = loop {
            let Some(ch) = self.chars.get(cursor).copied() else {
                return false;
            };
            match ch {
                '\\' => cursor += 2,
                '\n' => return false,
                '(' => {
                    depth += 1;
                    cursor += 1;
                }
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        break cursor;
                    }
                    cursor += 1;
                }
                _ => cursor += 1,
            }
        };
        let label: String = self.chars[self.pos + 1..close_label].iter().collect();
        let url: String = self.chars[close_label + 2..close_url].iter().collect();
        if !safe_link_url(&url) {
            return false;
        }
        let label_markdown =
            markdown_to_markdown_v2(&label).unwrap_or_else(|| escape_markdown_v2(&label));
        self.output.push('[');
        self.output.push_str(&label_markdown);
        self.output.push_str("](");
        self.output.push_str(&escape_url(url.trim()));
        self.output.push(')');
        self.pos = close_url + 1;
        self.formatted = true;
        true
    }

    fn try_wrap(
        &mut self,
        opener: &str,
        input_closer: &str,
        emit_open: &str,
        emit_close: &str,
    ) -> bool {
        if self.depth >= 4 {
            return false;
        }
        let inner_start = self.pos + opener.chars().count();
        let Some(end) = self.find_from(inner_start, input_closer) else {
            return false;
        };
        if end == inner_start {
            return false;
        }
        let inner: String = self.chars[inner_start..end].iter().collect();
        let rendered = render_inner(&inner, self.depth + 1);
        self.output.push_str(emit_open);
        self.output.push_str(&rendered);
        self.output.push_str(emit_close);
        self.pos = end + input_closer.chars().count();
        self.formatted = true;
        true
    }

    fn try_emphasis(&mut self, delimiter: char) -> bool {
        if self.depth >= 4 {
            return false;
        }
        let next = self.chars.get(self.pos + 1).copied();
        if next.is_none() || next.is_some_and(|ch| ch.is_whitespace() || ch == delimiter) {
            return false;
        }
        // `_` only opens on a word boundary to leave snake_case alone.
        if delimiter == '_' && self.pos > 0 && self.chars[self.pos - 1].is_alphanumeric() {
            return false;
        }
        // Search for a matching single delimiter, not doubled.
        let mut cursor = self.pos + 1;
        let mut close = None;
        while cursor < self.chars.len() {
            if self.chars[cursor] == delimiter {
                let prev = self.chars.get(cursor.wrapping_sub(1)).copied();
                let after = self.chars.get(cursor + 1).copied();
                let doubled = after == Some(delimiter);
                let escaped = cursor > 0 && self.chars[cursor - 1] == '\\';
                if !doubled && !escaped && prev.is_some_and(|ch| !ch.is_whitespace()) {
                    if delimiter == '_' && after.is_some_and(|ch| ch.is_alphanumeric()) {
                        cursor += 1;
                        continue;
                    }
                    close = Some(cursor);
                    break;
                }
            }
            if self.chars[cursor] == '\n' {
                break;
            }
            cursor += 1;
        }
        let Some(end) = close else {
            return false;
        };
        if end == self.pos + 1 {
            return false;
        }
        let inner: String = self.chars[self.pos + 1..end].iter().collect();
        let rendered = render_inner(&inner, self.depth + 1);
        let marker = '_';
        self.output.push(marker);
        self.output.push_str(&rendered);
        self.output.push(marker);
        self.pos = end + 1;
        self.formatted = true;
        true
    }
}

fn render_inner(inner: &str, depth: usize) -> String {
    let mut formatter = Formatter::new(inner);
    formatter.depth = depth;
    formatter.render_inline(None);
    formatter.output
}

/// Convert Markdown to Telegram MarkdownV2. Returns `None` when no supported formatting was
/// found, so callers can keep plain-text bodies untouched (no `parse_mode`).
pub fn markdown_to_markdown_v2(input: &str) -> Option<String> {
    if input.is_empty() {
        return None;
    }
    let (output, formatted) = Formatter::new(input).render();
    formatted.then_some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_left_untouched() {
        assert!(markdown_to_markdown_v2("hello world").is_none());
        assert!(markdown_to_markdown_v2("cost 3.50 (approx)!").is_none());
    }

    #[test]
    fn converts_formatting_and_escapes_literals() {
        let converted =
            markdown_to_markdown_v2("**bold** and *it* and ~~gone~~ and ||spoil||").unwrap();
        assert_eq!(converted, "*bold* and _it_ and ~gone~ and ||spoil||");
        let code = markdown_to_markdown_v2("run `a_b\\c` now. done!").unwrap();
        assert_eq!(code, "run `a_b\\\\c` now\\. done\\!");
        let fence = markdown_to_markdown_v2("```rust\nlet x = 1; // `ok`\n```").unwrap();
        assert_eq!(fence, "```rust\nlet x = 1; // \\`ok\\`\n```");
        let link = markdown_to_markdown_v2("[docs](https://example.com/a_(b))").unwrap();
        assert_eq!(link, "[docs](https://example.com/a_\\(b\\))");
        let nested = markdown_to_markdown_v2("**bold** and *italic*").unwrap();
        assert_eq!(nested, "*bold* and _italic_");
        assert!(markdown_to_markdown_v2("javascript:alert(1)").is_none());
        assert!(
            markdown_to_markdown_v2("[x](javascript:alert(1))").is_none(),
            "unsafe links fall back to plain text"
        );
    }

    #[test]
    fn snake_case_and_escaped_markers_stay_literal() {
        assert!(markdown_to_markdown_v2("the config_file is ready").is_none());
        let text = markdown_to_markdown_v2("**Use \\*args**").unwrap();
        assert!(text.contains("*Use"));
        assert!(text.contains(r"\\\*args"));
    }

    #[test]
    fn blockquotes_are_unescaped_only_at_line_start() {
        assert_eq!(
            markdown_to_markdown_v2("> Line one\n> Line two").as_deref(),
            Some(">Line one\n>Line two")
        );
        // Plain text returns None (no parse_mode); a formatted line still escapes mid-line `>`.
        assert!(markdown_to_markdown_v2("5 > 3").is_none());
        let mid = markdown_to_markdown_v2("**b** 5 > 3").unwrap();
        assert_eq!(mid, "*b* 5 \\> 3");
        assert_eq!(
            markdown_to_markdown_v2("**> Step 1.\n> Done (ok)!||").as_deref(),
            Some("**>Step 1\\.\n>Done \\(ok\\)\\!||")
        );
        assert_eq!(
            markdown_to_markdown_v2("**> First line||\n> Second line").as_deref(),
            Some("**>First line\\|\\|\n>Second line")
        );
    }
}
