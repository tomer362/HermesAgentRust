//! Matrix outbound HTML: bounded Markdown renderer, allowlist sanitizer and TeX
//! (`$...$` / `$$...$$`) expansion to Element `data-mx-maths` markup, modelled on upstream
//! `plugins/platforms/matrix/adapter_html.py` and the fallback converter in `adapter.py`.

use regex::Regex;
use std::sync::LazyLock;

static TEX_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"HERMESTEX(?:DISPLAY|INLINE)(\d+)HERMESTEXEND").expect("tex token regex")
});
static LANGUAGE_CLASS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^language-[A-Za-z0-9_+.-]{1,64}$").expect("language class"));
static ALLOWED_TAGS: &[&str] = &[
    "a",
    "b",
    "blockquote",
    "br",
    "code",
    "del",
    "em",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "i",
    "li",
    "ol",
    "p",
    "pre",
    "s",
    "strike",
    "strong",
    "table",
    "tbody",
    "td",
    "th",
    "thead",
    "tr",
    "ul",
];
const VOID_TAGS: &[&str] = &["br", "hr"];

pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

fn safe_url(value: &str) -> Option<String> {
    let cleaned: String = value
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .trim()
        .to_owned();
    if cleaned.is_empty() {
        return None;
    }
    let lower = cleaned.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("matrix:")
        || lower.starts_with("mailto:")
        || lower.starts_with("mxc://")
    {
        Some(cleaned)
    } else {
        None
    }
}

fn token(tag: &str, index: usize) -> String {
    if tag == "div" {
        format!("HERMESTEXDISPLAY{index}HERMESTEXEND")
    } else {
        format!("HERMESTEXINLINE{index}HERMESTEXEND")
    }
}

/// Replace `$...$` / `$$...$$` outside code spans/fences with opaque tokens.
fn protect_latex(text: &str) -> (String, Vec<(&'static str, String)>) {
    if !text.contains('$') {
        return (text.to_owned(), Vec::new());
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut store: Vec<(&'static str, String)> = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        // Preserve fenced code blocks verbatim.
        if chars[index..].starts_with(&['`', '`', '`']) {
            let start = index;
            index += 3;
            while index < chars.len() && !chars[index..].starts_with(&['`', '`', '`']) {
                index += 1;
            }
            index = (index + 3).min(chars.len());
            out.extend(&chars[start..index]);
            continue;
        }
        // Preserve inline code spans verbatim.
        if chars[index] == '`' {
            let start = index;
            index += 1;
            while index < chars.len() && chars[index] != '`' && chars[index] != '\n' {
                index += 1;
            }
            if index < chars.len() && chars[index] == '`' {
                index += 1;
            }
            out.extend(&chars[start..index]);
            continue;
        }
        if chars[index..].starts_with(&['$', '$'])
            && let Some(close) = find_math_close(&chars, index + 2, true)
        {
            let tex: String = chars[index + 2..close].iter().collect();
            let trimmed = tex.trim();
            if !trimmed.is_empty() && !trimmed.contains('\n') {
                let slot = store.len();
                store.push(("div", trimmed.to_owned()));
                out.push_str(&token("div", slot));
                index = close + 2;
                continue;
            }
        }
        if chars[index] == '$'
            && !(index > 0 && (chars[index - 1] == '\\' || chars[index - 1] == '$'))
            && !(chars.get(index + 1).is_some_and(|ch| ch.is_whitespace()))
            && let Some(close) = find_math_close(&chars, index + 1, false)
        {
            let after = chars.get(close + 1).copied();
            let before = if index > 0 {
                chars.get(index - 1).copied()
            } else {
                None
            };
            let boundary_ok = !before.is_some_and(|ch| ch.is_alphanumeric())
                && !after.is_some_and(|ch| ch.is_alphanumeric());
            if boundary_ok {
                let tex: String = chars[index + 1..close].iter().collect();
                let trimmed = tex.trim();
                if !trimmed.is_empty() && !trimmed.contains('\n') {
                    let slot = store.len();
                    store.push(("span", trimmed.to_owned()));
                    out.push_str(&token("span", slot));
                    index = close + 1;
                    continue;
                }
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    (out, store)
}

fn find_math_close(chars: &[char], start: usize, display: bool) -> Option<usize> {
    let mut index = start;
    while index < chars.len() {
        if chars[index] == '\n' {
            return None;
        }
        if display && chars[index..].starts_with(&['$', '$']) {
            return Some(index);
        }
        if !display && chars[index] == '$' && !(index > start && chars[index - 1] == '\\') {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn expand_tokens(html: &str, store: &[(&'static str, String)]) -> String {
    if store.is_empty() {
        return html.to_owned();
    }
    TEX_TOKEN_RE
        .replace_all(html, |captures: &regex::Captures<'_>| {
            let Some(index) = captures
                .get(1)
                .and_then(|m| m.as_str().parse::<usize>().ok())
            else {
                return captures[0].to_owned();
            };
            let Some((tag, tex)) = store.get(index) else {
                return captures[0].to_owned();
            };
            let escaped = escape_html(tex);
            format!("<{tag} data-mx-maths=\"{escaped}\">{escaped}</{tag}>")
        })
        .into_owned()
}

fn restore_tokens_in_url(url: &str, store: &[(&'static str, String)]) -> String {
    if store.is_empty() {
        return url.to_owned();
    }
    TEX_TOKEN_RE
        .replace_all(url, |captures: &regex::Captures<'_>| {
            let Some(index) = captures
                .get(1)
                .and_then(|m| m.as_str().parse::<usize>().ok())
            else {
                return captures[0].to_owned();
            };
            let Some((tag, tex)) = store.get(index) else {
                return captures[0].to_owned();
            };
            if *tag == "div" {
                format!("$${tex}$$")
            } else {
                format!("${tex}$")
            }
        })
        .into_owned()
}

fn find_closing(chars: &[char], start: usize, needle: &str) -> Option<usize> {
    let needle: Vec<char> = needle.chars().collect();
    if needle.is_empty() || start >= chars.len() {
        return None;
    }
    (start..=chars.len().saturating_sub(needle.len()))
        .find(|index| chars.get(*index..*index + needle.len()) == Some(needle.as_slice()))
}

fn render_inline(text: &str, store: &[(&'static str, String)]) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index..].starts_with(&['`'])
            && let Some(close) = find_closing(&chars, index + 1, "`")
        {
            let code: String = chars[index + 1..close].iter().collect();
            out.push_str("<code>");
            out.push_str(&escape_html(&code));
            out.push_str("</code>");
            index = close + 1;
            continue;
        }
        if chars[index] == '['
            && let Some(label_close) = find_closing(&chars, index + 1, "](")
            && let Some(url_close) = find_closing(&chars, label_close + 2, ")")
        {
            let label: String = chars[index + 1..label_close].iter().collect();
            let raw_url: String = chars[label_close + 2..url_close].iter().collect();
            let restored = restore_tokens_in_url(&raw_url, store);
            if let Some(url) = safe_url(&restored) {
                out.push_str("<a href=\"");
                out.push_str(&escape_html(&url));
                out.push_str("\">");
                out.push_str(&escape_html(&label));
                out.push_str("</a>");
                index = url_close + 1;
                continue;
            }
        }
        let mut matched = false;
        for (opener, closer, open_tag, close_tag) in [
            ("**", "**", "<strong>", "</strong>"),
            ("__", "__", "<strong>", "</strong>"),
            ("~~", "~~", "<del>", "</del>"),
            ("*", "*", "<em>", "</em>"),
            ("_", "_", "<em>", "</em>"),
        ] {
            let opener_chars: Vec<char> = opener.chars().collect();
            if !chars[index..].starts_with(&opener_chars) {
                continue;
            }
            if opener == "_" && index > 0 && chars[index - 1].is_alphanumeric() {
                continue;
            }
            let inner_start = index + opener_chars.len();
            let Some(close) = find_closing(&chars, inner_start, closer) else {
                continue;
            };
            if close == inner_start {
                continue;
            }
            if opener.len() == 1
                && chars
                    .get(close + 1)
                    .is_some_and(|ch| *ch == closer.chars().next().unwrap_or('*'))
            {
                continue;
            }
            if closer == "_" && chars.get(close + 1).is_some_and(|ch| ch.is_alphanumeric()) {
                continue;
            }
            let inner: String = chars[inner_start..close].iter().collect();
            if inner.contains('\n') && opener.len() == 1 {
                continue;
            }
            out.push_str(open_tag);
            out.push_str(&render_inline(&inner, store));
            out.push_str(close_tag);
            index = close + closer.chars().count();
            matched = true;
            break;
        }
        if matched {
            continue;
        }
        match chars[index] {
            '\n' => out.push_str("<br>"),
            ch => out.push_str(&escape_html(&ch.to_string())),
        }
        index += 1;
    }
    out
}

/// Markdown -> Matrix-compatible HTML (safe for `org.matrix.custom.html`).
pub fn markdown_to_matrix_html(text: &str) -> String {
    let (tokenized, store) = protect_latex(text);
    let lines: Vec<&str> = tokenized.split('\n').collect();
    let mut pieces: Vec<String> = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed
            .strip_prefix("```")
            .or_else(|| trimmed.strip_prefix("~~~"))
        {
            let language = rest.trim();
            let mut code = Vec::new();
            index += 1;
            while index < lines.len() {
                let candidate = lines[index].trim_start();
                if candidate.starts_with("```") || candidate.starts_with("~~~") {
                    index += 1;
                    break;
                }
                code.push(lines[index]);
                index += 1;
            }
            let body = escape_html(&code.join("\n"));
            if !language.is_empty()
                && language
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '_' | '.'))
            {
                pieces.push(format!(
                    "<pre><code class=\"language-{language}\">{body}</code></pre>"
                ));
            } else {
                pieces.push(format!("<pre><code>{body}</code></pre>"));
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("> ") {
            pieces.push(format!(
                "<blockquote>{}</blockquote>",
                render_inline(rest, &store)
            ));
        } else {
            pieces.push(render_inline(line, &store));
        }
        index += 1;
    }
    let html = pieces.join("<br>");
    expand_tokens(&html, &store)
}

/// Render Matrix HTML only when the Markdown produced markup beyond escaped text.
pub fn render_matrix_html(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let html = markdown_to_matrix_html(text);
    let plain = escape_html(text).replace('\n', "<br>");
    (html != plain).then_some(html)
}

fn parse_attr_value(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&amp;", "&")
}

fn sanitize_open_tag(tag: &str, raw_attrs: &str) -> Option<String> {
    if !ALLOWED_TAGS.contains(&tag) {
        return None;
    }
    let mut safe = String::from("<");
    safe.push_str(tag);
    if tag == "a" || tag == "code" {
        let attr_re = Regex::new(r#"([A-Za-z_:][A-Za-z0-9_.:-]*)\s*=\s*("[^"]*"|'[^']*'|[^\s>]+)"#)
            .expect("attr regex");
        for capture in attr_re.captures_iter(raw_attrs) {
            let key = capture[1].to_ascii_lowercase();
            let value = parse_attr_value(&capture[2]);
            if tag == "a" && key == "href" {
                if let Some(url) = safe_url(&value) {
                    safe.push_str(" href=\"");
                    safe.push_str(&escape_html(&url));
                    safe.push('"');
                }
            } else if tag == "code" && key == "class" && LANGUAGE_CLASS_RE.is_match(&value) {
                safe.push_str(" class=\"");
                safe.push_str(&escape_html(&value));
                safe.push('"');
            }
        }
    }
    safe.push('>');
    Some(safe)
}

/// Allowlist-sanitize arbitrary Matrix HTML, dropping unsafe tags/attributes and script/style
/// bodies. Mirrors upstream `_sanitize_matrix_html`.
pub fn sanitize_matrix_html(html: &str) -> String {
    let mut output = String::new();
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        output.push_str(&rest[..start]);
        rest = &rest[start..];
        let Some(end) = rest.find('>') else {
            output.push_str(&escape_html(rest));
            break;
        };
        let inside = &rest[1..end];
        let trimmed = inside.trim();
        if trimmed.starts_with('!') || trimmed.starts_with('?') {
            rest = &rest[end + 1..];
            continue;
        }
        let closing = trimmed.starts_with('/');
        let body = trimmed.trim_start_matches('/').trim();
        let name_end = body.find(char::is_whitespace).unwrap_or(body.len());
        let tag = body[..name_end].to_ascii_lowercase();
        if matches!(tag.as_str(), "script" | "style") {
            if !closing {
                let close_marker = format!("</{tag}");
                if let Some(close_start) = rest[end + 1..].to_ascii_lowercase().find(&close_marker)
                {
                    let after = &rest[end + 1 + close_start..];
                    if let Some(close_end) = after.find('>') {
                        rest = &after[close_end + 1..];
                        continue;
                    }
                }
            }
            rest = &rest[end + 1..];
            continue;
        }
        if closing {
            if ALLOWED_TAGS.contains(&tag.as_str()) && !VOID_TAGS.contains(&tag.as_str()) {
                output.push_str(&format!("</{tag}>"));
            }
        } else if let Some(open) = sanitize_open_tag(&tag, &body[name_end..]) {
            output.push_str(&open);
        }
        rest = &rest[end + 1..];
    }
    output.push_str(&escape_html(rest));
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_markdown_and_latex() {
        let html = markdown_to_matrix_html("**bold** and $x^2$");
        assert!(render_matrix_html("plain").is_none());
        assert!(render_matrix_html("**bold**").is_some());
        assert!(html.contains("<strong>bold</strong>"));
        assert!(html.contains("<span data-mx-maths=\"x^2\">x^2</span>"));
        let link = markdown_to_matrix_html("[docs](https://example.com)");
        assert!(link.contains("<a href=\"https://example.com\">docs</a>"));
        let code = markdown_to_matrix_html("```rust\nlet x = 1;\n```");
        assert!(code.contains("<pre><code class=\"language-rust\">let x = 1;</code></pre>"));
        // Math inside code stays literal.
        let code_math = markdown_to_matrix_html("`$x$`");
        assert!(code_math.contains("<code>$x$</code>"));
        // Unsafe links are not emitted as anchors.
        let bad = markdown_to_matrix_html("[click](javascript:alert(1))");
        assert!(!bad.contains("<a "));
        assert!(!bad.contains("href=\"javascript"));
    }

    #[test]
    fn sanitizer_strips_scripts_handlers_and_unsafe_urls() {
        let clean = sanitize_matrix_html(
            "<script>alert(1)</script><b onclick=\"x()\">ok</b><a href=\"javascript:x\">bad</a><a href=\"https://ok\">yes</a>",
        );
        assert!(!clean.contains("script"));
        assert!(!clean.contains("onclick"));
        assert!(!clean.contains("javascript"));
        assert!(clean.contains("<b>ok</b>"));
        assert!(clean.contains("<a href=\"https://ok\">yes</a>"));
    }
}
