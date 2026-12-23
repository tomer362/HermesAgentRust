//! Lightweight markdown + fenced-code rendering for the TUI transcript.
//!
//! A bounded subset of upstream `ui-tui/src/components/markdown.tsx` and
//! `ui-tui/src/lib/syntax.ts`: headings, bullets, quotes, rules, inline
//! emphasis/code/links and fenced code blocks with keyword/string/number/comment
//! highlighting for common languages. Plain text passes through unchanged.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::Palette;

fn sanitize(line: &str) -> String {
    let expanded = line.replace('\t', "    ");
    let mut out = String::with_capacity(expanded.len());
    let mut escape = false;
    for ch in expanded.chars() {
        if escape {
            if ch.is_ascii_alphabetic() || ch == '~' || ch == '\\' || ch == '\x07' {
                escape = false;
            }
            continue;
        }
        if ch == '\x1b' {
            escape = true;
            continue;
        }
        if ch.is_control() {
            continue;
        }
        out.push(ch);
    }
    out
}

fn looks_like_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn find_unescaped(chars: &[char], start: usize, needle: &str) -> Option<usize> {
    let pattern: Vec<char> = needle.chars().collect();
    if pattern.is_empty() || start + pattern.len() > chars.len() {
        return None;
    }
    let mut index = start;
    while index + pattern.len() <= chars.len() {
        if chars[index..index + pattern.len()] == pattern[..] {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// Parse one line of inline markdown into styled spans. Never emits control characters.
pub fn inline_spans(text: &str, palette: &Palette, base: Style) -> Vec<Span<'static>> {
    let chars: Vec<char> = sanitize(text).chars().collect();
    let mut spans = Vec::new();
    let mut plain = String::new();
    let mut index = 0;
    let flush = |plain: &mut String, spans: &mut Vec<Span<'static>>| {
        if !plain.is_empty() {
            spans.push(Span::styled(std::mem::take(plain), base));
        }
    };
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\\' && index + 1 < chars.len() {
            plain.push(chars[index + 1]);
            index += 2;
            continue;
        }
        if ch == '`'
            && let Some(end) = find_unescaped(&chars, index + 1, "`")
        {
            flush(&mut plain, &mut spans);
            let code: String = chars[index + 1..end].iter().collect();
            spans.push(Span::styled(code, base.fg(palette.inline_code)));
            index = end + 1;
            continue;
        }
        let bold = if chars[index..].starts_with(&['*', '*']) {
            Some("**")
        } else if chars[index..].starts_with(&['_', '_']) {
            Some("__")
        } else {
            None
        };
        if let Some(marker) = bold
            && let Some(end) = find_unescaped(&chars, index + 2, marker)
        {
            if end > index + 2 {
                flush(&mut plain, &mut spans);
                let inner: String = chars[index + 2..end].iter().collect();
                spans.push(Span::styled(inner, base.add_modifier(Modifier::BOLD)));
                index = end + 2;
                continue;
            }
        }
        if chars[index..].starts_with(&['~', '~'])
            && let Some(end) = find_unescaped(&chars, index + 2, "~~")
            && end > index + 2
        {
            flush(&mut plain, &mut spans);
            let inner: String = chars[index + 2..end].iter().collect();
            spans.push(Span::styled(
                inner,
                base.add_modifier(Modifier::CROSSED_OUT).fg(palette.muted),
            ));
            index = end + 2;
            continue;
        }
        let italic_marker = if ch == '*' {
            Some('*')
        } else if ch == '_'
            && (index == 0 || !looks_like_word(chars[index - 1]))
            && chars
                .get(index + 1)
                .is_some_and(|next| !next.is_whitespace())
        {
            Some('_')
        } else {
            None
        };
        if let Some(marker) = italic_marker
            && let Some(end) = find_unescaped(&chars, index + 1, &marker.to_string())
            && end > index + 1
            && (marker == '*'
                || chars
                    .get(end + 1)
                    .is_none_or(|next| !looks_like_word(*next)))
        {
            flush(&mut plain, &mut spans);
            let inner: String = chars[index + 1..end].iter().collect();
            spans.push(Span::styled(inner, base.add_modifier(Modifier::ITALIC)));
            index = end + 1;
            continue;
        }
        if ch == '!'
            && chars.get(index + 1) == Some(&'[')
            && let Some(label_end) = find_unescaped(&chars, index + 2, "](")
            && let Some(url_end) = find_unescaped(&chars, label_end + 2, ")")
        {
            flush(&mut plain, &mut spans);
            let label: String = chars[index + 2..label_end].iter().collect();
            let url: String = chars[label_end + 2..url_end].iter().collect();
            spans.push(Span::styled(
                format!("[image: {label}] "),
                base.fg(palette.muted),
            ));
            spans.push(Span::styled(
                url,
                base.fg(palette.link).add_modifier(Modifier::UNDERLINED),
            ));
            index = url_end + 1;
            continue;
        }
        if ch == '['
            && let Some(label_end) = find_unescaped(&chars, index + 1, "](")
            && let Some(url_end) = find_unescaped(&chars, label_end + 2, ")")
        {
            flush(&mut plain, &mut spans);
            let label: String = chars[index + 1..label_end].iter().collect();
            let url: String = chars[label_end + 2..url_end].iter().collect();
            let link_style = base.fg(palette.link).add_modifier(Modifier::UNDERLINED);
            spans.push(Span::styled(
                if label.trim().is_empty() {
                    url.clone()
                } else {
                    label
                },
                link_style,
            ));
            if !url.is_empty() {
                spans.push(Span::styled(format!(" ({url})"), base.fg(palette.muted)));
            }
            index = url_end + 1;
            continue;
        }
        if (ch == 'h' || ch == 'H') && looks_like_url(&chars[index..]) {
            let mut end = index;
            while end < chars.len() && !chars[end].is_whitespace() {
                end += 1;
            }
            flush(&mut plain, &mut spans);
            let url: String = chars[index..end].iter().collect();
            spans.push(Span::styled(
                url,
                base.fg(palette.link).add_modifier(Modifier::UNDERLINED),
            ));
            index = end;
            continue;
        }
        plain.push(ch);
        index += 1;
    }
    flush(&mut plain, &mut spans);
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

fn looks_like_url(chars: &[char]) -> bool {
    let prefix: String = chars
        .iter()
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase();
    prefix.starts_with("http://") || prefix.starts_with("https://")
}

fn language_spec(lang: &str) -> Option<(&'static str, &'static [&'static str])> {
    let normalized = lang.trim().to_ascii_lowercase();
    let key = match normalized.as_str() {
        "bash" | "shell" | "zsh" => "sh",
        "javascript" | "js" | "jsx" | "tsx" | "typescript" => "ts",
        "python" => "py",
        "rs" => "rust",
        "yml" => "yaml",
        other => other,
    };
    const TS: &[&str] = &[
        "abstract",
        "as",
        "async",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "false",
        "finally",
        "for",
        "from",
        "function",
        "get",
        "if",
        "implements",
        "import",
        "in",
        "instanceof",
        "interface",
        "is",
        "let",
        "new",
        "null",
        "of",
        "return",
        "set",
        "static",
        "super",
        "switch",
        "this",
        "throw",
        "true",
        "try",
        "type",
        "typeof",
        "undefined",
        "var",
        "void",
        "while",
        "yield",
    ];
    const PY: &[&str] = &[
        "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class",
        "continue", "def", "del", "elif", "else", "except", "finally", "for", "from", "global",
        "if", "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return",
        "try", "while", "with", "yield",
    ];
    const SH: &[&str] = &[
        "if", "then", "else", "elif", "fi", "for", "in", "do", "done", "while", "until", "case",
        "esac", "function", "return", "break", "continue", "local", "export", "readonly",
        "declare", "typeset",
    ];
    const GO: &[&str] = &[
        "break",
        "case",
        "chan",
        "const",
        "continue",
        "default",
        "defer",
        "else",
        "fallthrough",
        "for",
        "func",
        "go",
        "goto",
        "if",
        "import",
        "interface",
        "map",
        "package",
        "range",
        "return",
        "select",
        "struct",
        "switch",
        "type",
        "var",
        "nil",
        "true",
        "false",
    ];
    const RUST: &[&str] = &[
        "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
        "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
        "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait",
        "true", "type", "unsafe", "use", "where", "while", "yield",
    ];
    const SQL: &[&str] = &[
        "select",
        "from",
        "where",
        "and",
        "or",
        "not",
        "in",
        "is",
        "null",
        "as",
        "by",
        "group",
        "order",
        "limit",
        "offset",
        "insert",
        "into",
        "values",
        "update",
        "set",
        "delete",
        "create",
        "table",
        "drop",
        "alter",
        "add",
        "column",
        "primary",
        "key",
        "foreign",
        "references",
        "join",
        "left",
        "right",
        "inner",
        "outer",
        "on",
    ];
    const YAML: &[&str] = &["true", "false", "null", "yes", "no", "on", "off"];
    const JSON: &[&str] = &["true", "false", "null"];
    match key {
        "go" => Some(("//", GO)),
        "json" => Some(("", JSON)),
        "py" => Some(("#", PY)),
        "rust" => Some(("//", RUST)),
        "sh" => Some(("#", SH)),
        "sql" => Some(("--", SQL)),
        "ts" => Some(("//", TS)),
        "yaml" => Some(("#", YAML)),
        _ => None,
    }
}

pub fn is_highlightable(lang: &str) -> bool {
    language_spec(lang).is_some()
}

/// Highlight one code line. Unknown languages return the line unstyled.
pub fn highlight_code_line(
    line: &str,
    lang: &str,
    palette: &Palette,
    base: Style,
) -> Vec<Span<'static>> {
    let Some((comment, keywords)) = language_spec(lang) else {
        return vec![Span::styled(sanitize(line), base)];
    };
    let clean = sanitize(line);
    if !comment.is_empty() && clean.trim_start().starts_with(comment) {
        return vec![Span::styled(clean, base.fg(palette.syntax_comment))];
    }
    let chars: Vec<char> = clean.chars().collect();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '"' || ch == '\'' || ch == '`' {
            let quote = ch;
            let start = index;
            index += 1;
            while index < chars.len() {
                if chars[index] == '\\' && index + 1 < chars.len() {
                    index += 2;
                    continue;
                }
                if chars[index] == quote {
                    index += 1;
                    break;
                }
                index += 1;
            }
            let token: String = chars[start..index].iter().collect();
            spans.push(Span::styled(token, base.fg(palette.syntax_string)));
            continue;
        }
        if ch.is_ascii_digit() {
            let start = index;
            index += 1;
            while index < chars.len()
                && (chars[index].is_ascii_digit() || chars[index] == '.' || chars[index] == '_')
            {
                index += 1;
            }
            let token: String = chars[start..index].iter().collect();
            spans.push(Span::styled(token, base.fg(palette.syntax_number)));
            continue;
        }
        if ch.is_alphabetic() || ch == '_' || ch == '$' {
            let start = index;
            index += 1;
            while index < chars.len()
                && (chars[index].is_alphanumeric() || chars[index] == '_' || chars[index] == '$')
            {
                index += 1;
            }
            let token: String = chars[start..index].iter().collect();
            let lowered = token.to_ascii_lowercase();
            let keyword = keywords.iter().any(|candidate| {
                if candidate.chars().all(char::is_lowercase) {
                    lowered == *candidate
                } else {
                    token == *candidate
                }
            });
            let style = if keyword {
                base.fg(palette.syntax_keyword)
            } else {
                base
            };
            spans.push(Span::styled(token, style));
            continue;
        }
        spans.push(Span::styled(ch.to_string(), base));
        index += 1;
    }
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

/// Wrap styled spans at character boundaries while preserving styles and stripping
/// terminal escapes/control characters.
pub fn wrap_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = Vec::new();
    let mut current_width = 0usize;
    for span in spans {
        let style = span.style;
        let mut piece = String::new();
        for ch in span.content.chars() {
            let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if !piece.is_empty() && char_width > 0 && current_width + char_width > width {
                current.push(Span::styled(std::mem::take(&mut piece), style));
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
            piece.push(ch);
            current_width += char_width;
        }
        if !piece.is_empty() || current.is_empty() && lines.is_empty() {
            current.push(Span::styled(piece, style));
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

fn push_wrapped(lines: &mut Vec<Line<'static>>, spans: Vec<Span<'static>>, width: usize) {
    for wrapped in wrap_spans(spans, width) {
        lines.push(Line::from(wrapped));
    }
}

/// Render markdown text into terminal lines within `width` columns.
pub fn markdown_lines(
    text: &str,
    width: usize,
    palette: &Palette,
    base: Style,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut fence: Option<(String, String)> = None;
    for raw in text.split('\n') {
        let clean = sanitize(raw);
        let trimmed = clean.trim_start();
        if let Some((lang, marker)) = fence.clone() {
            if trimmed.starts_with(&marker) && trimmed[marker.len()..].trim().is_empty() {
                push_wrapped(
                    &mut lines,
                    vec![Span::styled("└─", base.fg(palette.code_border))],
                    width,
                );
                fence = None;
                continue;
            }
            let content_width = width.saturating_sub(2).max(1);
            let code_style = base.fg(palette.code);
            let spans = highlight_code_line(&clean, &lang, palette, code_style);
            let wrapped = wrap_spans(spans, content_width);
            for segment in wrapped {
                let mut row = vec![Span::styled("│ ", base.fg(palette.code_border))];
                row.extend(segment);
                lines.push(Line::from(row));
            }
            continue;
        }
        if let Some(marker) = fence_marker(trimmed) {
            let info = trimmed[marker.len()..].trim();
            let lang = info.split_whitespace().next().unwrap_or("").to_owned();
            let label = if lang.is_empty() {
                "code".to_owned()
            } else {
                lang.clone()
            };
            push_wrapped(
                &mut lines,
                vec![Span::styled(
                    format!("┌─ {label}"),
                    base.fg(palette.code_border),
                )],
                width,
            );
            fence = Some((lang, marker));
            continue;
        }
        if let Some((level, heading)) = heading(trimmed) {
            let _ = level;
            let style = base.fg(palette.heading).add_modifier(Modifier::BOLD);
            let mut spans = vec![Span::styled("▌ ", style)];
            spans.extend(inline_spans(heading, palette, style));
            push_wrapped(&mut lines, spans, width);
            continue;
        }
        if is_rule(trimmed) {
            let count = width.min(60);
            lines.push(Line::from(Span::styled(
                "─".repeat(count),
                base.fg(palette.muted),
            )));
            continue;
        }
        let indent_len = clean.len() - trimmed.len();
        let indent = " ".repeat(
            clean[..indent_len]
                .chars()
                .map(|ch| if ch == ' ' { 1 } else { 0 })
                .sum(),
        );
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            let mut spans = vec![Span::styled(
                format!("{indent}• "),
                base.fg(palette.bullet).add_modifier(Modifier::BOLD),
            )];
            spans.extend(inline_spans(rest, palette, base));
            push_wrapped(&mut lines, spans, width);
            continue;
        }
        if let Some((number, rest)) = numbered_item(trimmed) {
            let mut spans = vec![Span::styled(
                format!("{indent}{number} "),
                base.fg(palette.bullet),
            )];
            spans.extend(inline_spans(rest, palette, base));
            push_wrapped(&mut lines, spans, width);
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('>') {
            let rest = rest.strip_prefix(' ').unwrap_or(rest);
            let mut spans = vec![Span::styled(format!("{indent}│ "), base.fg(palette.quote))];
            spans.extend(inline_spans(
                rest,
                palette,
                base.fg(palette.system_text).add_modifier(Modifier::ITALIC),
            ));
            push_wrapped(&mut lines, spans, width);
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("MEDIA:") {
            let rest = rest.trim().trim_matches(['`', '"', '\'']);
            let mut spans = vec![Span::styled(
                format!("{indent}[media] "),
                base.fg(palette.accent),
            )];
            spans.push(Span::styled(
                rest.to_owned(),
                base.fg(palette.link).add_modifier(Modifier::UNDERLINED),
            ));
            push_wrapped(&mut lines, spans, width);
            continue;
        }
        let spans = inline_spans(&clean, palette, base);
        push_wrapped(&mut lines, spans, width);
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(String::new(), base)));
    }
    lines
}

fn fence_marker(trimmed: &str) -> Option<String> {
    for marker in ["```", "~~~"] {
        if trimmed.starts_with(marker) {
            return Some(marker.to_owned());
        }
    }
    None
}

fn heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.chars().take_while(|ch| *ch == '#').count();
    if (1..=6).contains(&hashes) {
        let rest = trimmed[hashes..].trim_start();
        let rest = rest.trim_end_matches('#').trim_end();
        if !rest.is_empty() {
            return Some((hashes, rest));
        }
    }
    None
}

fn is_rule(trimmed: &str) -> bool {
    for marker in ['-', '*', '_'] {
        let compact: String = trimmed.chars().filter(|ch| !ch.is_whitespace()).collect();
        if compact.len() >= 3 && compact.chars().all(|ch| ch == marker) {
            return true;
        }
    }
    false
}

fn numbered_item(trimmed: &str) -> Option<(String, &str)> {
    let digits = trimmed.chars().take_while(|ch| ch.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let rest = &trimmed[digits..];
    if let Some(content) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
        return Some((format!("{}.", &trimmed[..digits]), content));
    }
    None
}

#[allow(dead_code)]
pub fn visible_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
}
