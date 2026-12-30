//! Lightweight markdown + fenced-code rendering for the TUI transcript.
//!
//! A bounded subset of upstream `ui-tui/src/components/markdown.tsx` and
//! `ui-tui/src/lib/syntax.ts`: headings (ATX + setext), bullets/tasks,
//! numbered items, quotes, rules, footnotes, pipe tables, inline
//! emphasis/code/links/autolinks/math/highlight/super/subscript, media lines
//! and fenced code blocks with bounded syntax highlighting (rust, python,
//! JS/TS, shell, Go, SQL, JSON, YAML, C/C++, Java, TOML, diff). Plain text
//! passes through unchanged.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::math::{BOX_CLOSE, BOX_OPEN, tex_to_unicode};
use crate::theme::Palette;

const MIN_COL_WIDTH: usize = 3;
const COL_GAP: usize = 2;
const TABLE_PADDING_LEFT: usize = 2;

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

fn push_math_spans(
    spans: &mut Vec<Span<'static>>,
    converted: &str,
    palette: &Palette,
    base: Style,
    italic: bool,
) {
    let mut style = base.fg(palette.accent);
    if italic {
        style = style.add_modifier(Modifier::ITALIC);
    }
    let boxed_style = style.add_modifier(Modifier::BOLD | Modifier::REVERSED);
    let mut outside = String::new();
    let mut inside = String::new();
    let mut in_box = false;
    let flush = |spans: &mut Vec<Span<'static>>,
                 outside: &mut String,
                 inside: &mut String,
                 in_box: bool| {
        if in_box {
            if !inside.is_empty() {
                spans.push(Span::styled(format!(" {inside} "), boxed_style));
                inside.clear();
            }
        } else if !outside.is_empty() {
            spans.push(Span::styled(std::mem::take(outside), style));
        }
    };
    for ch in converted.chars() {
        if ch == BOX_OPEN {
            flush(spans, &mut outside, &mut inside, in_box);
            in_box = true;
        } else if ch == BOX_CLOSE {
            flush(spans, &mut outside, &mut inside, in_box);
            in_box = false;
        } else if in_box {
            inside.push(ch);
        } else {
            outside.push(ch);
        }
    }
    flush(spans, &mut outside, &mut inside, in_box);
}

fn push_boxed_or_plain(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    let mut plain = String::new();
    let mut boxed = String::new();
    let mut in_box = false;
    for ch in text.chars() {
        if ch == BOX_OPEN {
            if !plain.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut plain), style));
            }
            in_box = true;
        } else if ch == BOX_CLOSE {
            if !boxed.is_empty() {
                spans.push(Span::styled(
                    format!(" {boxed} "),
                    style.add_modifier(Modifier::BOLD | Modifier::REVERSED),
                ));
                boxed.clear();
            }
            in_box = false;
        } else if in_box {
            boxed.push(ch);
        } else {
            plain.push(ch);
        }
    }
    if !plain.is_empty() {
        spans.push(Span::styled(plain, style));
    }
    if !boxed.is_empty() {
        spans.push(Span::styled(
            format!(" {boxed} "),
            style.add_modifier(Modifier::BOLD | Modifier::REVERSED),
        ));
    }
}

/// Parse one line of inline markdown into styled spans. Never emits control characters.
pub fn inline_spans(text: &str, palette: &Palette, base: Style) -> Vec<Span<'static>> {
    let sanitized = sanitize(text);
    let chars: Vec<char> = sanitized.chars().collect();
    let spans = parse_inline_chars(&chars, palette, base);
    if spans.is_empty() {
        vec![Span::styled(String::new(), base)]
    } else {
        spans
    }
}

fn parse_inline_chars(chars: &[char], palette: &Palette, base: Style) -> Vec<Span<'static>> {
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
        if ch == '\\'
            && chars.get(index + 1) == Some(&'(')
            && let Some(end) = find_unescaped(chars, index + 2, "\\)")
        {
            flush(&mut plain, &mut spans);
            let raw: String = chars[index + 2..end].iter().collect();
            let converted = tex_to_unicode(&raw);
            push_math_spans(&mut spans, &converted, palette, base, true);
            index = end + 2;
            continue;
        }
        if ch == '\\' && index + 1 < chars.len() {
            plain.push(chars[index + 1]);
            index += 2;
            continue;
        }
        if ch == '`'
            && let Some(end) = find_unescaped(chars, index + 1, "`")
        {
            flush(&mut plain, &mut spans);
            let code: String = chars[index + 1..end].iter().collect();
            spans.push(Span::styled(code, base.fg(palette.inline_code)));
            index = end + 1;
            continue;
        }
        if ch == '!'
            && chars.get(index + 1) == Some(&'[')
            && let Some(label_end) = find_unescaped(chars, index + 2, "](")
            && let Some(url_end) = find_unescaped(chars, label_end + 2, ")")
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
            && let Some(label_end) = find_unescaped(chars, index + 1, "](")
            && let Some(url_end) = find_unescaped(chars, label_end + 2, ")")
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
        if ch == '<'
            && let Some(end) = find_unescaped(chars, index + 1, ">")
        {
            let inner: String = chars[index + 1..end].iter().collect();
            if looks_like_autolink(&inner) {
                flush(&mut plain, &mut spans);
                let display = inner.strip_prefix("mailto:").unwrap_or(&inner).to_owned();
                spans.push(Span::styled(
                    display,
                    base.fg(palette.link).add_modifier(Modifier::UNDERLINED),
                ));
                index = end + 1;
                continue;
            }
        }
        if chars[index..].starts_with(&['~', '~'])
            && let Some(end) = find_unescaped(chars, index + 2, "~~")
            && end > index + 2
        {
            flush(&mut plain, &mut spans);
            let inner: String = chars[index + 2..end].iter().collect();
            let inner_spans = parse_inline_chars(
                &inner.chars().collect::<Vec<_>>(),
                palette,
                base.add_modifier(Modifier::CROSSED_OUT).fg(palette.muted),
            );
            spans.extend(inner_spans);
            index = end + 2;
            continue;
        }
        if ch == '~'
            && let Some(end) = find_unescaped(chars, index + 1, "~")
            && end > index + 1
            && end - index - 1 <= 8
            && chars[index + 1..end]
                .iter()
                .all(|ch| ch.is_ascii_alphanumeric())
        {
            flush(&mut plain, &mut spans);
            let inner: String = chars[index + 1..end].iter().collect();
            spans.push(Span::styled(format!("_{inner}"), base.fg(palette.muted)));
            index = end + 1;
            continue;
        }
        if ch == '['
            && chars.get(index + 1) == Some(&'^')
            && let Some(end) = find_unescaped(chars, index + 2, "]")
        {
            flush(&mut plain, &mut spans);
            let label: String = chars[index + 2..end].iter().collect();
            spans.push(Span::styled(format!("[{label}]"), base.fg(palette.muted)));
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
            && let Some(end) = find_unescaped(chars, index + 2, marker)
            && end > index + 2
        {
            let inner_chars = &chars[index + 2..end];
            let dunder_identifier =
                marker == "__" && inner_chars.iter().all(|ch| looks_like_word(*ch));
            if !dunder_identifier {
                flush(&mut plain, &mut spans);
                let inner_spans =
                    parse_inline_chars(inner_chars, palette, base.add_modifier(Modifier::BOLD));
                spans.extend(inner_spans);
                index = end + 2;
                continue;
            }
        }
        if chars[index..].starts_with(&['=', '='])
            && let Some(end) = find_unescaped(chars, index + 2, "==")
            && end > index + 2
        {
            flush(&mut plain, &mut spans);
            let inner = parse_inline_chars(
                &chars[index + 2..end],
                palette,
                base.fg(palette.accent).add_modifier(Modifier::BOLD),
            );
            spans.extend(inner);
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
            && let Some(end) = find_unescaped(chars, index + 1, &marker.to_string())
            && end > index + 1
            && (marker == '*'
                || chars
                    .get(end + 1)
                    .is_none_or(|next| !looks_like_word(*next)))
        {
            flush(&mut plain, &mut spans);
            let inner = parse_inline_chars(
                &chars[index + 1..end],
                palette,
                base.add_modifier(Modifier::ITALIC),
            );
            spans.extend(inner);
            index = end + 1;
            continue;
        }
        if ch == '^'
            && let Some(end) = find_unescaped(chars, index + 1, "^")
            && end > index + 1
            && !chars[index + 1].is_whitespace()
        {
            flush(&mut plain, &mut spans);
            let inner: String = chars[index + 1..end].iter().collect();
            spans.push(Span::styled(format!("^{inner}"), base.fg(palette.muted)));
            index = end + 1;
            continue;
        }
        if ch == '$'
            && chars
                .get(index + 1)
                .is_some_and(|next| *next != '$' && !next.is_whitespace())
            && chars
                .get(index.wrapping_sub(1))
                .is_none_or(|prev| *prev != '$')
            && let Some(end) = find_unescaped(chars, index + 1, "$")
            && end > index + 1
            && chars.get(end + 1) != Some(&'$')
            && !chars[end - 1].is_whitespace()
            && chars[index + 1..end].iter().all(|ch| *ch != '$')
        {
            flush(&mut plain, &mut spans);
            let raw: String = chars[index + 1..end].iter().collect();
            let converted = tex_to_unicode(&raw);
            push_math_spans(&mut spans, &converted, palette, base, true);
            index = end + 1;
            continue;
        }
        if (ch == 'h' || ch == 'H') && looks_like_url(&chars[index..]) {
            let mut end = index;
            while end < chars.len() && !chars[end].is_whitespace() && chars[end] != '<' {
                end += 1;
            }
            let raw: String = chars[index..end].iter().collect();
            let trimmed = raw.trim_end_matches([')', ',', '.', ';', ':', '!', '?']);
            let trailing = &raw[trimmed.len()..];
            flush(&mut plain, &mut spans);
            if !trimmed.is_empty() {
                spans.push(Span::styled(
                    trimmed.to_owned(),
                    base.fg(palette.link).add_modifier(Modifier::UNDERLINED),
                ));
            }
            plain.push_str(trailing);
            index = end;
            continue;
        }
        plain.push(ch);
        index += 1;
    }
    flush(&mut plain, &mut spans);
    spans
}

fn looks_like_autolink(inner: &str) -> bool {
    let lower = inner.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        return true;
    }
    inner.contains('@')
        && inner.contains('.')
        && !inner.chars().any(char::is_whitespace)
        && inner
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '@' | '.' | '_' | '%' | '+' | '-'))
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
        "c++" | "cc" | "cxx" => "cpp",
        "h" => "c",
        "html" | "xml" => "html",
        "md" | "markdown" => "markdown",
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
    const C: &[&str] = &[
        "auto", "break", "case", "char", "const", "continue", "default", "do", "double", "else",
        "enum", "extern", "float", "for", "goto", "if", "int", "long", "register", "return",
        "short", "signed", "sizeof", "static", "struct", "switch", "typedef", "union", "unsigned",
        "void", "volatile", "while", "true", "false", "NULL",
    ];
    const CPP: &[&str] = &[
        "auto",
        "bool",
        "break",
        "case",
        "catch",
        "char",
        "class",
        "const",
        "constexpr",
        "continue",
        "default",
        "delete",
        "do",
        "double",
        "else",
        "enum",
        "explicit",
        "export",
        "extern",
        "false",
        "float",
        "for",
        "friend",
        "if",
        "inline",
        "int",
        "long",
        "namespace",
        "new",
        "noexcept",
        "nullptr",
        "operator",
        "private",
        "protected",
        "public",
        "return",
        "short",
        "signed",
        "sizeof",
        "static",
        "struct",
        "switch",
        "template",
        "this",
        "throw",
        "true",
        "try",
        "typedef",
        "typename",
        "union",
        "unsigned",
        "using",
        "virtual",
        "void",
        "volatile",
        "while",
    ];
    const JAVA: &[&str] = &[
        "abstract",
        "assert",
        "boolean",
        "break",
        "byte",
        "case",
        "catch",
        "char",
        "class",
        "const",
        "continue",
        "default",
        "do",
        "double",
        "else",
        "enum",
        "extends",
        "false",
        "final",
        "finally",
        "float",
        "for",
        "goto",
        "if",
        "implements",
        "import",
        "instanceof",
        "int",
        "interface",
        "long",
        "native",
        "new",
        "null",
        "package",
        "private",
        "protected",
        "public",
        "return",
        "short",
        "static",
        "strictfp",
        "super",
        "switch",
        "synchronized",
        "this",
        "throw",
        "throws",
        "transient",
        "true",
        "try",
        "void",
        "volatile",
        "while",
    ];
    const TOML: &[&str] = &["true", "false"];
    const HTML: &[&str] = &[];
    match key {
        "c" => Some(("//", C)),
        "cpp" => Some(("//", CPP)),
        "go" => Some(("//", GO)),
        "html" => Some(("<!--", HTML)),
        "java" => Some(("//", JAVA)),
        "json" => Some(("", JSON)),
        "markdown" => Some(("<!--", &[])),
        "py" => Some(("#", PY)),
        "rust" => Some(("//", RUST)),
        "sh" => Some(("#", SH)),
        "sql" => Some(("--", SQL)),
        "toml" | "ini" => Some(("#", TOML)),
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
    let clean = sanitize(line);
    if lang.trim().eq_ignore_ascii_case("diff") {
        let style = if clean.starts_with('+') {
            base.fg(palette.diff_added)
        } else if clean.starts_with('-') {
            base.fg(palette.diff_removed)
        } else if clean.starts_with("@@") {
            base.fg(palette.muted)
        } else {
            base
        };
        return vec![Span::styled(clean, style)];
    }
    let Some((comment, keywords)) = language_spec(lang) else {
        return vec![Span::styled(clean, base)];
    };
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
        if ch.is_alphabetic() || ch == '_' || ch == '$' || ch == '-' {
            let start = index;
            index += 1;
            while index < chars.len()
                && (chars[index].is_alphanumeric()
                    || chars[index] == '_'
                    || chars[index] == '$'
                    || chars[index] == '-')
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

fn spans_from_chars(chars: &[(char, Style)]) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut current = String::new();
    let mut current_style = None;
    for (ch, style) in chars {
        if current_style.is_some_and(|existing| existing != *style) {
            spans.push(Span::styled(
                std::mem::take(&mut current),
                current_style.unwrap_or_default(),
            ));
        }
        current_style = Some(*style);
        current.push(*ch);
    }
    if !current.is_empty() {
        spans.push(Span::styled(current, current_style.unwrap_or_default()));
    }
    spans
}

/// Wrap styled spans at word boundaries while preserving styles and stripping
/// terminal escapes/control characters. Long words break at character
/// boundaries. Continuation lines drop the whitespace at the break.
pub fn wrap_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let fallback_style = spans.first().map(|span| span.style).unwrap_or_default();
    let mut chars: Vec<(char, Style)> = Vec::new();
    for span in spans {
        let style = span.style;
        for ch in span.content.chars() {
            chars.push((ch, style));
        }
    }
    if chars.is_empty() {
        return vec![vec![Span::styled(String::new(), fallback_style)]];
    }
    let mut lines: Vec<Vec<(char, Style)>> = Vec::new();
    let mut line: Vec<(char, Style)> = Vec::new();
    let mut line_width = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        let (ch, style) = chars[index];
        if line.is_empty() && !lines.is_empty() && ch.is_whitespace() {
            index += 1;
            continue;
        }
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if !line.is_empty() && char_width > 0 && line_width + char_width > width {
            if ch.is_whitespace() {
                while line.last().is_some_and(|(c, _)| c.is_whitespace()) {
                    line.pop();
                }
                if !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                }
                line_width = 0;
                index += 1;
                continue;
            }
            if let Some(ws) = line.iter().rposition(|(c, _)| c.is_whitespace()) {
                let remainder: Vec<(char, Style)> = line[ws + 1..].to_vec();
                let mut emitted: Vec<(char, Style)> = line[..ws].to_vec();
                while emitted.last().is_some_and(|(c, _)| c.is_whitespace()) {
                    emitted.pop();
                }
                if !emitted.is_empty() {
                    lines.push(emitted);
                }
                line.clear();
                line_width = 0;
                for (c, s) in remainder {
                    if line.is_empty() && c.is_whitespace() {
                        continue;
                    }
                    line_width += UnicodeWidthChar::width(c).unwrap_or(0);
                    line.push((c, s));
                }
                continue;
            }
            lines.push(line);
            line = Vec::new();
            line_width = 0;
            continue;
        }
        line.push((ch, style));
        line_width += char_width;
        index += 1;
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
        .into_iter()
        .map(|line| {
            let spans = spans_from_chars(&line);
            if spans.is_empty() {
                vec![Span::styled(String::new(), fallback_style)]
            } else {
                spans
            }
        })
        .collect()
}

fn push_wrapped(lines: &mut Vec<Line<'static>>, spans: Vec<Span<'static>>, width: usize) {
    for wrapped in wrap_spans(spans, width) {
        lines.push(Line::from(wrapped));
    }
}

fn spans_plain(spans: &[Span<'_>]) -> String {
    spans.iter().map(|span| span.content.as_ref()).collect()
}

fn split_table_row(row: &str) -> Vec<String> {
    let trimmed = row.trim().trim_matches('|');
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for ch in trimmed.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '|' {
            cells.push(current.trim().to_owned());
            current.clear();
        } else {
            current.push(ch);
        }
    }
    cells.push(current.trim().to_owned());
    cells
}

fn is_table_divider(row: &str) -> bool {
    let cells = split_table_row(row);
    cells.len() > 1
        && cells.iter().all(|cell| {
            let cell = cell.trim();
            let cell = cell.trim_start_matches(':').trim_end_matches(':');
            cell.len() >= 3 && cell.chars().all(|ch| ch == '-')
        })
}

fn cell_wrapped(
    cell: &str,
    width: usize,
    palette: &Palette,
    style: Style,
) -> Vec<Vec<Span<'static>>> {
    let spans = inline_spans(cell, palette, style);
    wrap_spans(spans, width.max(1))
}

#[allow(clippy::too_many_arguments)]
fn table_lines(
    header: &[String],
    rows: &[Vec<String>],
    width: usize,
    palette: &Palette,
    base: Style,
) -> Vec<Line<'static>> {
    let cols = header.len();
    if cols == 0 {
        return Vec::new();
    }
    let normalized: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            let mut row = row.clone();
            row.truncate(cols);
            while row.len() < cols {
                row.push(String::new());
            }
            row
        })
        .collect();
    let header_style = base.fg(palette.accent).add_modifier(Modifier::BOLD);
    let plain_header: Vec<String> = header
        .iter()
        .map(|cell| spans_plain(&inline_spans(cell, palette, header_style)))
        .collect();
    let plain_rows: Vec<Vec<String>> = normalized
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| spans_plain(&inline_spans(cell, palette, base)))
                .collect()
        })
        .collect();
    let mut ideal = vec![MIN_COL_WIDTH; cols];
    let mut min = vec![MIN_COL_WIDTH; cols];
    for col in 0..cols {
        let header_width = UnicodeWidthStr::width(plain_header[col].as_str());
        ideal[col] = ideal[col].max(header_width);
        for word in plain_header[col].split_whitespace() {
            min[col] = min[col].max(UnicodeWidthStr::width(word));
        }
        for row in &plain_rows {
            ideal[col] = ideal[col].max(UnicodeWidthStr::width(row[col].as_str()));
            for word in row[col].split_whitespace() {
                min[col] = min[col].max(UnicodeWidthStr::width(word));
            }
        }
    }
    let gap_overhead = cols.saturating_sub(1) * COL_GAP;
    let available = width
        .saturating_sub(TABLE_PADDING_LEFT + gap_overhead)
        .max(cols);
    let total_ideal: usize = ideal.iter().sum();
    let total_min: usize = min.iter().sum();
    let mut column_widths = vec![MIN_COL_WIDTH; cols];
    let mut hard_wrap = false;
    if total_ideal <= available {
        column_widths = ideal.clone();
    } else if total_min <= available {
        hard_wrap = true;
        let extra = available.saturating_sub(total_min);
        let overflows: Vec<usize> = ideal
            .iter()
            .zip(min.iter())
            .map(|(ideal, min)| ideal.saturating_sub(*min))
            .collect();
        let total_overflow: usize = overflows.iter().sum();
        if total_overflow == 0 {
            column_widths = min.clone();
        } else {
            let mut raw = Vec::with_capacity(cols);
            for col in 0..cols {
                raw.push(
                    min[col] as f64
                        + (overflows[col] as f64 / total_overflow as f64) * extra as f64,
                );
            }
            let mut widths: Vec<usize> = raw.iter().map(|value| value.floor() as usize).collect();
            let mut remainder = available.saturating_sub(widths.iter().sum());
            let mut order: Vec<usize> = (0..cols).collect();
            order.sort_by(|left, right| {
                let left_frac = raw[*left] - raw[*left].floor();
                let right_frac = raw[*right] - raw[*right].floor();
                right_frac
                    .partial_cmp(&left_frac)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| left.cmp(right))
            });
            for col in order {
                if remainder == 0 {
                    break;
                }
                widths[col] += 1;
                remainder -= 1;
            }
            column_widths = widths;
        }
    } else {
        hard_wrap = true;
        let scale = available as f64 / total_min.max(1) as f64;
        let mut widths: Vec<usize> = min
            .iter()
            .map(|width| ((*width as f64) * scale).floor() as usize)
            .map(|width| width.max(1))
            .collect();
        let mut total: usize = widths.iter().sum();
        while total > available {
            let Some((col, _)) = widths
                .iter()
                .enumerate()
                .filter(|(_, width)| **width > 1)
                .max_by_key(|(_, width)| **width)
            else {
                break;
            };
            widths[col] -= 1;
            total -= 1;
        }
        let mut order: Vec<usize> = (0..cols).collect();
        order.sort_by_key(|col| std::cmp::Reverse(min[*col]));
        for col in order {
            if total >= available {
                break;
            }
            widths[col] += 1;
            total += 1;
        }
        column_widths = widths;
    }

    let build_rows =
        |cells: &[String], style: Style, heights: &mut Vec<usize>| -> Vec<Vec<Span<'static>>> {
            let wrapped: Vec<Vec<Vec<Span<'static>>>> = cells
                .iter()
                .enumerate()
                .map(|(col, cell)| cell_wrapped(cell, column_widths[col], palette, style))
                .collect();
            let max_lines = wrapped.iter().map(Vec::len).max().unwrap_or(1);
            if let Some(entry) = heights.last_mut() {
                *entry = (*entry).max(max_lines);
            }
            let mut lines = Vec::new();
            for line_index in 0..max_lines {
                let mut spans = vec![Span::styled(" ".repeat(TABLE_PADDING_LEFT), base)];
                for col in 0..cols {
                    let content = wrapped[col].get(line_index).cloned().unwrap_or_default();
                    let used: usize = content
                        .iter()
                        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                        .sum();
                    spans.extend(content);
                    if used < column_widths[col] {
                        spans.push(Span::styled(" ".repeat(column_widths[col] - used), style));
                    }
                    if col + 1 < cols {
                        spans.push(Span::styled(" ".repeat(COL_GAP), base));
                    }
                }
                lines.push(spans);
            }
            lines
        };

    let mut heights = Vec::new();
    let mut body_entries: Vec<Vec<Vec<Span<'static>>>> = Vec::new();
    let header_lines = build_rows(header, header_style, &mut heights);
    let tallest_body = normalized
        .iter()
        .map(|row| {
            let mut local = Vec::new();
            let lines = build_rows(row, base, &mut local);
            let height = local.first().copied().unwrap_or(1);
            body_entries.push(lines);
            height
        })
        .max()
        .unwrap_or(0);
    let _ = heights;

    let separator_spans = || -> Vec<Span<'static>> {
        let mut spans = vec![Span::styled(" ".repeat(TABLE_PADDING_LEFT), base)];
        for (col, width) in column_widths.iter().take(cols).enumerate() {
            if col > 0 {
                spans.push(Span::styled(" ".repeat(COL_GAP), base));
            }
            spans.push(Span::styled(
                "─".repeat((*width).max(1)),
                base.fg(palette.muted),
            ));
        }
        spans
    };

    let mut built: Vec<Vec<Span<'static>>> = Vec::new();
    built.extend(header_lines);
    if !normalized.is_empty() {
        built.push(separator_spans());
    }
    for lines in body_entries {
        built.extend(lines);
    }
    let max_line_width = built
        .iter()
        .map(|spans| {
            spans
                .iter()
                .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                .sum::<usize>()
        })
        .max()
        .unwrap_or(0);
    let threshold = if cols <= 3 {
        8
    } else if cols <= 6 {
        5
    } else {
        4
    };
    let safety_overflow = max_line_width > width.saturating_sub(TABLE_PADDING_LEFT);
    let use_vertical = hard_wrap && (tallest_body > threshold || safety_overflow);

    if use_vertical {
        let mut vertical = Vec::new();
        if normalized.is_empty() {
            let mut spans = vec![Span::styled(" ".repeat(TABLE_PADDING_LEFT), base)];
            spans.push(Span::styled(
                header.join(" · "),
                base.fg(palette.accent).add_modifier(Modifier::BOLD),
            ));
            vertical.push(spans);
            return vertical.into_iter().map(Line::from).collect();
        }
        let sep_width = width.saturating_sub(TABLE_PADDING_LEFT).clamp(1, 40);
        for (row_index, row) in normalized.iter().enumerate() {
            if row_index > 0 {
                vertical.push(vec![
                    Span::styled(" ".repeat(TABLE_PADDING_LEFT), base),
                    Span::styled("─".repeat(sep_width), base.fg(palette.muted)),
                ]);
            }
            for col in 0..cols {
                let label = if plain_header[col].trim().is_empty() {
                    format!("Col {}", col + 1)
                } else {
                    plain_header[col].clone()
                };
                let mut spans = vec![
                    Span::styled(" ".repeat(TABLE_PADDING_LEFT), base),
                    Span::styled(
                        format!("{label}: "),
                        base.fg(palette.accent).add_modifier(Modifier::BOLD),
                    ),
                ];
                spans.extend(inline_spans(&row[col], palette, base));
                vertical.extend(wrap_spans(spans, width.max(1)));
            }
        }
        return vertical.into_iter().map(Line::from).collect();
    }
    built.into_iter().map(Line::from).collect()
}

fn is_quote(trimmed: &str) -> bool {
    trimmed.starts_with('>')
}

fn media_target(trimmed: &str) -> Option<&str> {
    let value = trimmed.strip_prefix("MEDIA:")?;
    let value = value.trim().trim_matches(['`', '"', '\'']);
    if value.is_empty() || value.contains(char::is_whitespace) {
        None
    } else {
        Some(value)
    }
}

fn renders_media_line(trimmed: &str) -> Option<&str> {
    if let Some(rest) = media_target(trimmed) {
        return Some(rest);
    }
    if trimmed.len() >= 2
        && ((trimmed.starts_with('`') && trimmed.ends_with('`'))
            || (trimmed.starts_with('"') && trimmed.ends_with('"')))
    {
        let inner = &trimmed[1..trimmed.len() - 1];
        return media_target(inner);
    }
    None
}

fn fence_open(trimmed: &str) -> Option<(char, usize, String)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|ch| *ch == first).count();
    if count < 3 {
        return None;
    }
    let info = trimmed[count..].trim().to_owned();
    Some((first, count, info))
}

fn fence_close(trimmed: &str, marker: char, length: usize) -> bool {
    let count = trimmed.chars().take_while(|ch| *ch == marker).count();
    count >= length && trimmed[count..].trim().is_empty()
}

fn heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.chars().take_while(|ch| *ch == '#').count();
    if (1..=6).contains(&hashes) {
        let rest = trimmed[hashes..].trim_start();
        if hashes > 0 && rest.is_empty() {
            return None;
        }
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

fn setext_marker(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|ch| !ch.is_whitespace()).collect();
    !compact.is_empty()
        && (compact.chars().all(|ch| ch == '=') || compact.chars().all(|ch| ch == '-'))
        && (compact.starts_with('=') || compact.len() >= 3)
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

fn task_marker(text: &str) -> Option<(char, &str)> {
    let rest = text.strip_prefix('[')?;
    let mut chars = rest.chars();
    let mark = chars.next()?;
    let close = chars.next()?;
    if close != ']' {
        return None;
    }
    let rest = &rest[2..];
    let rest = rest.strip_prefix(' ').unwrap_or(rest);
    match mark {
        ' ' => Some(('☐', rest)),
        'x' | 'X' => Some(('☑', rest)),
        _ => None,
    }
}

fn trim_starting_math(trimmed: &str) -> Option<(bool, &str)> {
    if let Some(rest) = trimmed.strip_prefix("$$") {
        Some((true, rest))
    } else if let Some(rest) = trimmed.strip_prefix("\\[") {
        Some((false, rest))
    } else {
        None
    }
}

fn math_close_tail(line: &str, dollar: bool) -> Option<&str> {
    let trimmed_end = line.trim_end();
    let closer = if dollar { "$$" } else { "\\]" };
    let tail = trimmed_end.strip_suffix(closer)?;
    Some(tail)
}

/// Render markdown text into terminal lines within `width` columns.
pub fn markdown_lines(
    text: &str,
    width: usize,
    palette: &Palette,
    base: Style,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let normalized = crate::emoji::ensure_emoji_presentation(text);
    let raw_lines: Vec<String> = normalized.split('\n').map(sanitize).collect();
    let mut lines = Vec::new();
    let mut index = 0usize;
    while index < raw_lines.len() {
        let clean = &raw_lines[index];
        let trimmed = clean.trim_start();
        if let Some((marker, marker_len, info)) = fence_open(trimmed) {
            let lang = info.split_whitespace().next().unwrap_or("").to_owned();
            let label = if lang.is_empty() {
                "code".to_owned()
            } else {
                lang.clone()
            };
            let mut block = Vec::new();
            let mut cursor = index + 1;
            let mut closed = false;
            while cursor < raw_lines.len() {
                if fence_close(raw_lines[cursor].trim_start(), marker, marker_len) {
                    closed = true;
                    cursor += 1;
                    break;
                }
                block.push(raw_lines[cursor].clone());
                cursor += 1;
            }
            if matches!(lang.to_ascii_lowercase().as_str(), "md" | "markdown") {
                let nested = markdown_lines(&block.join("\n"), width, palette, base);
                lines.extend(nested);
                index = cursor;
                continue;
            }
            push_wrapped(
                &mut lines,
                vec![Span::styled(
                    format!("┌─ {label}"),
                    base.fg(palette.code_border),
                )],
                width,
            );
            let content_width = width.saturating_sub(2).max(1);
            let code_style = base.fg(palette.code);
            for code_line in &block {
                let spans = highlight_code_line(code_line, &lang, palette, code_style);
                let wrapped = wrap_spans(spans, content_width);
                for segment in wrapped {
                    let mut row = vec![Span::styled("│ ", base.fg(palette.code_border))];
                    row.extend(segment);
                    lines.push(Line::from(row));
                }
            }
            if closed {
                push_wrapped(
                    &mut lines,
                    vec![Span::styled("└─", base.fg(palette.code_border))],
                    width,
                );
            }
            index = cursor;
            continue;
        }
        if trimmed.is_empty() {
            lines.push(Line::from(Span::styled(String::new(), base)));
            index += 1;
            continue;
        }
        if let Some((dollar, head_rest)) = trim_starting_math(trimmed) {
            let closer = if dollar { "$$" } else { "\\]" };
            let same_line_inner = if head_rest.trim_end().ends_with(closer) {
                head_rest.trim_end().strip_suffix(closer).map(str::to_owned)
            } else {
                None
            };
            if let Some(inner) = same_line_inner {
                let converted = tex_to_unicode(inner.trim());
                let mut spans = vec![Span::styled("  ".to_owned(), base)];
                push_boxed_or_plain(&mut spans, &converted, base.fg(palette.accent));
                push_wrapped(&mut lines, spans, width);
                index += 1;
                continue;
            }
            let mut close_index = None;
            for (offset, candidate) in raw_lines.iter().enumerate().skip(index + 1) {
                if math_close_tail(candidate.trim_start(), dollar).is_some() {
                    close_index = Some(offset);
                    break;
                }
            }
            if let Some(close_index) = close_index {
                let mut block = Vec::new();
                if !head_rest.trim().is_empty() {
                    block.push(head_rest.trim().to_owned());
                }
                for candidate in &raw_lines[index + 1..close_index] {
                    block.push(candidate.clone());
                }
                let close_line = raw_lines[close_index].trim_start();
                let tail = math_close_tail(close_line, dollar)
                    .unwrap_or_default()
                    .trim();
                if !tail.is_empty() {
                    block.push(tail.to_owned());
                }
                for line in block {
                    let converted = tex_to_unicode(&line);
                    let mut spans = vec![Span::styled("  ".to_owned(), base)];
                    push_boxed_or_plain(&mut spans, &converted, base.fg(palette.accent));
                    push_wrapped(&mut lines, spans, width);
                }
                index = close_index + 1;
                continue;
            }
        }
        if index + 1 < raw_lines.len() {
            let next_trimmed = raw_lines[index + 1].trim_start();
            if !trimmed.starts_with('#') && setext_marker(next_trimmed) {
                let style = base.fg(palette.heading).add_modifier(Modifier::BOLD);
                let mut spans = vec![Span::styled("▌ ", style)];
                spans.extend(inline_spans(trimmed, palette, style));
                push_wrapped(&mut lines, spans, width);
                index += 2;
                continue;
            }
        }
        if let Some((_level, heading_text)) = heading(trimmed) {
            let style = base.fg(palette.heading).add_modifier(Modifier::BOLD);
            let mut spans = vec![Span::styled("▌ ", style)];
            spans.extend(inline_spans(heading_text, palette, style));
            push_wrapped(&mut lines, spans, width);
            index += 1;
            continue;
        }
        if is_rule(trimmed) {
            let count = width.min(60);
            lines.push(Line::from(Span::styled(
                "─".repeat(count),
                base.fg(palette.muted),
            )));
            index += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("[^")
            && let Some(end) = rest.find("]:")
        {
            let label = &rest[..end];
            let content = rest[end + 2..].trim();
            let mut spans = vec![Span::styled(format!("[{label}] "), base.fg(palette.muted))];
            spans.extend(inline_spans(content, palette, base.fg(palette.system_text)));
            push_wrapped(&mut lines, spans, width);
            index += 1;
            while index < raw_lines.len()
                && raw_lines[index].starts_with("  ")
                && !raw_lines[index].trim().is_empty()
            {
                let continuation = raw_lines[index].trim();
                let mut spans = vec![Span::styled("  ".to_owned(), base)];
                spans.extend(inline_spans(
                    continuation,
                    palette,
                    base.fg(palette.system_text),
                ));
                push_wrapped(&mut lines, spans, width);
                index += 1;
            }
            continue;
        }
        if index + 1 < raw_lines.len()
            && trimmed.contains('|')
            && is_table_divider(&raw_lines[index + 1])
        {
            let header = split_table_row(clean);
            let mut rows = Vec::new();
            let mut cursor = index + 2;
            while cursor < raw_lines.len() {
                let candidate = &raw_lines[cursor];
                if candidate.trim().is_empty() || !candidate.contains('|') {
                    break;
                }
                if is_table_divider(candidate) {
                    cursor += 1;
                    continue;
                }
                rows.push(split_table_row(candidate));
                cursor += 1;
            }
            lines.extend(table_lines(&header, &rows, width, palette, base));
            index = cursor;
            continue;
        }
        if trimmed.starts_with('|') && trimmed.contains('|') {
            let mut parsed_rows = Vec::new();
            let mut cursor = index;
            while cursor < raw_lines.len() {
                let candidate = raw_lines[cursor].trim_start();
                if !candidate.starts_with('|') {
                    break;
                }
                if !is_table_divider(candidate) {
                    parsed_rows.push(split_table_row(candidate));
                }
                cursor += 1;
            }
            if let Some((header, rows)) = parsed_rows.split_first() {
                lines.extend(table_lines(header, rows, width, palette, base));
                index = cursor;
                continue;
            }
        }
        if let Some(media) = renders_media_line(trimmed) {
            let mut spans = vec![Span::styled("[media] ".to_owned(), base.fg(palette.accent))];
            spans.push(Span::styled(
                media.to_owned(),
                base.fg(palette.link).add_modifier(Modifier::UNDERLINED),
            ));
            push_wrapped(&mut lines, spans, width);
            index += 1;
            continue;
        }
        if trimmed.eq_ignore_ascii_case("<details>") || trimmed.eq_ignore_ascii_case("</details>") {
            index += 1;
            continue;
        }
        if trimmed.to_ascii_lowercase().starts_with("<summary>")
            && trimmed.to_ascii_lowercase().ends_with("</summary>")
            && trimmed.len() >= 19
        {
            let inner = &trimmed[9..trimmed.len() - 10];
            push_wrapped(
                &mut lines,
                vec![Span::styled(format!("▶ {inner}"), base.fg(palette.muted))],
                width,
            );
            index += 1;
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
            if let Some((marker, content)) = task_marker(rest) {
                let mut spans = vec![Span::styled(
                    format!("{indent}{marker} "),
                    base.fg(palette.bullet).add_modifier(Modifier::BOLD),
                )];
                spans.extend(inline_spans(content, palette, base));
                push_wrapped(&mut lines, spans, width);
            } else {
                let mut spans = vec![Span::styled(
                    format!("{indent}• "),
                    base.fg(palette.bullet).add_modifier(Modifier::BOLD),
                )];
                spans.extend(inline_spans(rest, palette, base));
                push_wrapped(&mut lines, spans, width);
            }
            index += 1;
            continue;
        }
        if let Some((number, rest)) = numbered_item(trimmed) {
            let mut spans = vec![Span::styled(
                format!("{indent}{number} "),
                base.fg(palette.bullet),
            )];
            spans.extend(inline_spans(rest, palette, base));
            push_wrapped(&mut lines, spans, width);
            index += 1;
            continue;
        }
        if is_quote(trimmed) {
            let mut depth = 0usize;
            let mut rest = trimmed;
            while let Some(stripped) = rest.strip_prefix('>') {
                depth += 1;
                rest = stripped;
                if let Some(stripped) = rest.strip_prefix(' ') {
                    rest = stripped;
                }
            }
            let indent = " ".repeat(depth.saturating_sub(1) * 2);
            let mut spans = vec![Span::styled(format!("{indent}│ "), base.fg(palette.quote))];
            spans.extend(inline_spans(
                rest,
                palette,
                base.fg(palette.system_text).add_modifier(Modifier::ITALIC),
            ));
            push_wrapped(&mut lines, spans, width);
            index += 1;
            continue;
        }
        let spans = inline_spans(clean, palette, base);
        push_wrapped(&mut lines, spans, width);
        index += 1;
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(String::new(), base)));
    }
    lines
}

#[allow(dead_code)]
pub fn visible_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::DARK_PALETTE;

    fn rendered(text: &str, width: usize) -> Vec<String> {
        markdown_lines(text, width, &DARK_PALETTE, Style::default())
            .into_iter()
            .map(|line| spans_plain(&line.spans))
            .collect()
    }

    #[test]
    fn renders_tables_including_wrapped_and_vertical_fallbacks() {
        let lines = rendered(
            "| Name | Value |\n| --- | ---: |\n| alpha | 1 |\n| beta | 2 |",
            80,
        );
        let joined = lines.join("\n");
        assert!(joined.contains("Name"), "{joined}");
        assert!(joined.contains("Value"), "{joined}");
        assert!(joined.contains("alpha"), "{joined}");
        assert!(joined.contains("─"), "{joined}");

        let narrow = rendered(
            "| A | B |\n| --- | --- |\n| one | two |\n| three | four |",
            8,
        );
        let joined = narrow.join("\n");
        assert!(
            joined.contains("A:") || joined.contains("A ─"),
            "expected vertical fallback:\n{joined}"
        );
    }

    #[test]
    fn renders_math_blocks_tasks_footnotes_and_setext() {
        let joined = rendered(
            "Title\n=====\n- [x] done\n- [ ] todo\n\n$$\n\\frac{a}{b} \\leq \\alpha\n$$\n\nInline $\\mathbb{R}$ and \\(x^2\\)\n\n[^1]: note",
            80,
        )
        .join("\n");
        assert!(joined.contains("Title"), "{joined}");
        assert!(joined.contains("☑ done"), "{joined}");
        assert!(joined.contains("☐ todo"), "{joined}");
        assert!(joined.contains("a/b ≤ α"), "{joined}");
        assert!(joined.contains("ℝ"), "{joined}");
        assert!(joined.contains("x²"), "{joined}");
        assert!(joined.contains("[1] note"), "{joined}");
    }

    #[test]
    fn renders_inline_math_currency_images_autolinks_and_dunder() {
        let joined = rendered(
            "Cost $5 and $10; $x^2$ H~2~O ==hi== <https://e.com> ![alt](img.png) __name__ [^1] \\boxed{x}",
            100,
        )
        .join("\n");
        assert!(joined.contains("Cost $5 and $10"), "{joined}");
        assert!(joined.contains("x²"), "{joined}");
        assert!(joined.contains("H_2O"), "{joined}");
        assert!(joined.contains("hi"), "{joined}");
        assert!(joined.contains("https://e.com"), "{joined}");
        assert!(joined.contains("[image: alt] img.png"), "{joined}");
        assert!(joined.contains("__name__"), "{joined}");
        assert!(joined.contains("[1]"), "{joined}");
    }

    #[test]
    fn renders_wrapped_table_cells_with_inline_styles() {
        let joined = rendered(
            "| Feature | Notes |\n| --- | --- |\n| **bold** | a longer note that wraps inside the narrow column |",
            32,
        )
        .join("\n");
        assert!(joined.contains("Feature"), "{joined}");
        assert!(joined.contains("bold"), "{joined}");
        assert!(!joined.contains("**bold**"), "{joined}");
        assert!(
            joined.contains("wraps") || joined.contains("longer"),
            "{joined}"
        );
    }

    #[test]
    fn wraps_at_word_boundaries_and_preserves_styles() {
        let palette = DARK_PALETTE;
        let spans = inline_spans("Let me wrap this sentence", &palette, Style::default());
        let wrapped = wrap_spans(spans, 6);
        let rows: Vec<String> = wrapped.iter().map(|line| spans_plain(line)).collect();
        assert_eq!(rows, vec!["Let me", "wrap", "this", "senten", "ce"]);

        let lines = rendered("---\n```diff\n+added\n-removed\n```", 40).join("\n");
        assert!(lines.contains("+added"), "{lines}");
        assert!(lines.contains("-removed"), "{lines}");
    }
}
