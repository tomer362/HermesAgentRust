//! Page text budgeting: head+tail truncation, base64 image placeholders, binary detection.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

pub const DEFAULT_CHAR_LIMIT: usize = 15_000;
const CHAR_LIMIT_FLOOR: usize = 2_000;
const CHAR_LIMIT_CEILING: usize = 500_000;

/// Parse a caller/config character budget, clamped to `[2k, 500k]`, or `None` for non-numeric input.
fn parse_char_limit(value: &Value) -> Option<usize> {
    let parsed = match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|float| float as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        Value::Bool(flag) => Some(i64::from(*flag)),
        _ => None,
    }?;
    Some(parsed.clamp(CHAR_LIMIT_FLOOR as i64, CHAR_LIMIT_CEILING as i64) as usize)
}

/// The caller's per-page budget clamped to `[2k, 500k]`; absent or non-numeric uses the default.
#[allow(dead_code)]
pub fn char_limit(value: Option<&Value>) -> usize {
    match value {
        None => DEFAULT_CHAR_LIMIT,
        Some(value) => parse_char_limit(value).unwrap_or(DEFAULT_CHAR_LIMIT),
    }
}

/// Upstream `_effective_char_limit`: a supplied budget clamps (or falls back to the 15k default
/// when non-numeric); an absent/null budget uses the configured `web.extract_char_limit`.
pub fn effective_char_limit(value: Option<&Value>, configured: usize) -> usize {
    match value {
        None | Some(Value::Null) => configured,
        Some(value) => parse_char_limit(value).unwrap_or(DEFAULT_CHAR_LIMIT),
    }
}

static MARKDOWN_IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"!\[([^\]]*)\]\(\s*data:image/[^;]+;base64,[A-Za-z0-9+/=\s]+\)")
        .expect("markdown image regex")
});
static PAREN_IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\(\s*data:image/[^;]+;base64,[A-Za-z0-9+/=\s]+\)").expect("paren image regex")
});
static BARE_IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"data:image/[^;]+;base64,[A-Za-z0-9+/=]+").expect("bare image regex")
});

/// Replace inline base64 image blobs with `[IMAGE: alt]` placeholders. Real http(s) image
/// links stay so the agent can fetch them.
pub fn strip_base64_images(text: &str) -> String {
    let text = MARKDOWN_IMAGE.replace_all(text, |captures: &regex::Captures<'_>| {
        let alt = captures[1].trim();
        if alt.is_empty() {
            "[IMAGE]".to_owned()
        } else {
            format!("[IMAGE: {alt}]")
        }
    });
    let text = PAREN_IMAGE.replace_all(&text, "[IMAGE]");
    BARE_IMAGE.replace_all(&text, "[IMAGE]").into_owned()
}

fn thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// Return the model text and whether it was truncated. A page over `limit` characters becomes
/// a ~75% head and ~25% tail window cut on line boundaries, plus a footer that points at the
/// stored full text when `stored_path` is present.
pub fn truncate_with_footer(
    content: &str,
    limit: usize,
    stored_path: Option<&str>,
) -> (String, bool) {
    let chars: Vec<char> = content.chars().collect();
    if chars.len() <= limit {
        return (content.to_owned(), false);
    }
    let head_budget = (limit as f64 * 0.75) as usize;
    let tail_budget = limit - head_budget;
    let mut head: Vec<char> = chars[..head_budget].to_vec();
    let mut tail: Vec<char> = chars[chars.len() - tail_budget..].to_vec();
    if let Some(newline) = head.iter().rposition(|c| *c == '\n')
        && newline as f64 > head_budget as f64 * 0.5
    {
        head.truncate(newline);
    }
    if let Some(newline) = tail.iter().position(|c| *c == '\n')
        && (newline as f64) < tail_budget as f64 * 0.5
    {
        tail.drain(..=newline);
    }
    let head: String = head.into_iter().collect();
    let tail: String = tail.into_iter().collect();
    let middle_start_line = head.matches('\n').count() + 2;
    let rule = "─".repeat(8);
    let mut footer_lines = vec![
        String::new(),
        format!("{rule} [TRUNCATED] {rule}"),
        format!(
            "Showing {} chars (head) + {} chars (tail) of {} total clean characters.",
            thousands(head.chars().count()),
            thousands(tail.chars().count()),
            thousands(chars.len())
        ),
    ];
    if let Some(path) = stored_path {
        footer_lines.push(format!("Full text saved to: {path}"));
        footer_lines.push(format!(
            "To read the omitted middle: read_file path=\"{path}\" offset={middle_start_line} limit=200  (the file is the complete page; raise/lower offset to page through it)."
        ));
    } else {
        footer_lines.push(
            "Full text could not be stored; re-run web_extract on a more specific URL or open it in the browser for the complete page."
                .to_owned(),
        );
    }
    footer_lines.push("─".repeat(29));
    let footer = footer_lines.join("\n");
    (
        format!("{head}\n\n[... middle omitted — see footer ...]\n\n{tail}\n{footer}"),
        true,
    )
}

/// `truncate_with_footer` without a stored full-text path (pure text helper for tests/helpers).
#[allow(dead_code)]
pub fn truncate(content: &str, limit: usize) -> (String, bool) {
    truncate_with_footer(content, limit, None)
}

const SIGNATURES: &[(&[u8], &str)] = &[
    (b"SQLite format 3", "SQLite database"),
    (b"PK\x03\x04", "ZIP archive"),
    (b"\x1f\x8b", "gzip archive"),
    (b"BZh", "bzip2 archive"),
    (b"\xfd7zXZ", "xz archive"),
    (b"7z\xbc\xaf\x27\x1c", "7-Zip archive"),
    (b"\x7fELF", "ELF executable"),
    (b"\xfe\xed\xfa\xce", "Mach-O binary"),
    (b"\xfe\xed\xfa\xcf", "Mach-O binary"),
    (b"\xce\xfa\xed\xfe", "Mach-O binary"),
    (b"\xcf\xfa\xed\xfe", "Mach-O binary"),
    (b"\x89PNG\r\n\x1a\n", "PNG image"),
    (b"\xff\xd8\xff", "JPEG image"),
    (b"GIF8", "GIF image"),
    (b"II*\x00", "TIFF image"),
    (b"MM\x00*", "TIFF image"),
    (b"fLaC", "FLAC audio"),
    (b"OggS", "Ogg container"),
];

/// A raw binary file's type when a backend handed its bytes back as text. Backends drop NULs,
/// so signatures are compared NUL-stripped on both sides.
pub fn binary_kind(content: &str) -> Option<&'static str> {
    let head: Vec<u8> = content
        .chars()
        .take(32)
        .filter_map(|c| u8::try_from(u32::from(c)).ok())
        .filter(|byte| *byte != 0)
        .collect();
    SIGNATURES.iter().find_map(|(prefix, name)| {
        let signature: Vec<u8> = prefix.iter().copied().filter(|byte| *byte != 0).collect();
        (!signature.is_empty() && head.starts_with(&signature)).then_some(*name)
    })
}
