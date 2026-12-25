//! Fail-closed support/debug redaction (`hermes_cli/debug_redaction.py`).
//!
//! Stricter than ordinary model/tool output: support text is leaving the process for a human or
//! remote diagnostics store. Applies forced redaction with strict URL credentials, raw and
//! percent-encoded credential query params (including double-encoded nested URLs), quoted/bare
//! headers, curl/argv secret flags and header arguments, free-text Bearer/Basic credentials, and
//! email addresses; an internal panic fails closed to `[redaction-unavailable]`.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::egress::REDACTION_UNAVAILABLE;
use super::text::{self, RedactOptions};

const REDACTED: &str = "[REDACTED]";
const REDACTED_EMAIL: &str = "[REDACTED_EMAIL]";
const SYSTEMD_SUFFIXES: [&str; 6] = ["service", "slice", "scope", "socket", "mount", "timer"];

const HEADER_NAMES: &str = "(?:proxy-authorization|authorization|set-cookie|cookie|x-goog-api-key|x-api-token|x-auth-token|x-access-token|x-api-key|api-key|apikey)";
const SECRET_ARG_FLAG: &str = r"--(?:api[-_]?key|access[-_]?token|refresh[-_]?token|id[-_]?token|auth[-_]?token|client[-_]?secret|private[-_]?key|secret[-_]?key|password|passwd|credential|token|secret)";

static SENSITIVE_URL_PARAM_NAMES: LazyLock<HashSet<String>> = LazyLock::new(|| {
    let mut names = HashSet::new();
    for name in text::SENSITIVE_QUERY_PARAMS.iter().chain(
        [
            "authtoken",
            "privatekey",
            "secretkey",
            "xamzsecuritytoken",
            "securitytoken",
        ]
        .iter(),
    ) {
        names.insert(compact_param_name(name));
    }
    names
});

fn compact_param_name(name: &str) -> String {
    let mut decoded = name.to_owned();
    for _ in 0..3 {
        let next = text::percent_decode_once(&decoded);
        if next == decoded {
            break;
        }
        decoded = next;
    }
    let folded = decoded.to_lowercase();
    let canonical = if text::SENSITIVE_QUERY_PARAMS.contains(&folded.as_str()) {
        folded
    } else {
        folded.replace('-', "_")
    };
    canonical
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .collect()
}

fn is_sensitive_url_param(name: &str) -> bool {
    SENSITIVE_URL_PARAM_NAMES.contains(&compact_param_name(name))
}

static RAW_URL_PARAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?P<sep>[?#&;])(?P<key>[A-Za-z0-9_.~+%\-]+)=(?P<value>[^?#&;\s"'<>]*)"#)
        .expect("raw URL param regex")
});

fn redact_raw_url_params(text: &str) -> String {
    RAW_URL_PARAM_RE
        .replace_all(text, |captures: &Captures<'_>| {
            if is_sensitive_url_param(&captures["key"]) {
                format!("{}{}=***", &captures["sep"], &captures["key"])
            } else {
                captures[0].to_owned()
            }
        })
        .into_owned()
}

const ENCODED_SEPS: [&str; 8] = [
    "%3f", "%23", "%26", "%3b", "%253f", "%2523", "%2526", "%253b",
];
const ENCODED_EQS: [&str; 3] = ["=", "%3d", "%253d"];

fn starts_with_ignore_case(bytes: &[u8], index: usize, needle: &str) -> bool {
    let needle = needle.as_bytes();
    bytes
        .get(index..index + needle.len())
        .is_some_and(|slice| slice.eq_ignore_ascii_case(needle))
}

fn encoded_sep_at(bytes: &[u8], index: usize) -> Option<usize> {
    ENCODED_SEPS
        .iter()
        .find(|pattern| starts_with_ignore_case(bytes, index, pattern))
        .map(|pattern| pattern.len())
}

fn encoded_eq_at(bytes: &[u8], index: usize) -> Option<usize> {
    ENCODED_EQS
        .iter()
        .find(|pattern| starts_with_ignore_case(bytes, index, pattern))
        .map(|pattern| pattern.len())
}

fn redact_encoded_url_params(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        let Some(sep_len) = encoded_sep_at(bytes, index) else {
            let ch = text[index..].chars().next().expect("char boundary");
            index += ch.len_utf8();
            continue;
        };
        let key_start = index + sep_len;
        let mut cursor = key_start;
        let mut key_end = None;
        let mut eq_len = 0usize;
        while cursor < bytes.len() && cursor - key_start <= 160 {
            if encoded_sep_at(bytes, cursor).is_some() {
                break;
            }
            if let Some(found_eq) = encoded_eq_at(bytes, cursor) {
                key_end = Some(cursor);
                eq_len = found_eq;
                break;
            }
            let ch = text[cursor..].chars().next().expect("char boundary");
            if ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>') {
                break;
            }
            cursor += ch.len_utf8();
        }
        let (Some(key_end), true) = (key_end, eq_len > 0) else {
            index += sep_len;
            continue;
        };
        let key = &text[key_start..key_end];
        if key.is_empty() || !is_sensitive_url_param(key) {
            index += sep_len;
            continue;
        }
        let value_start = key_end + eq_len;
        let mut value_end = value_start;
        while value_end < bytes.len() {
            if encoded_sep_at(bytes, value_end).is_some() {
                break;
            }
            let ch = text[value_end..].chars().next().expect("char boundary");
            if ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>') {
                break;
            }
            value_end += ch.len_utf8();
        }
        let eq = &text[key_end..value_start];
        let replacement = if eq == "=" {
            "***".to_owned()
        } else {
            let star_prefix = &eq[..eq.len() - 2];
            format!("{star_prefix}2A{star_prefix}2A{star_prefix}2A")
        };
        out.push_str(&text[last..index]);
        out.push_str(&text[index..key_start]);
        out.push_str(key);
        out.push_str(eq);
        out.push_str(&replacement);
        last = value_end;
        index = value_end;
    }
    out.push_str(&text[last..]);
    out
}

fn redact_url_params(text: &str) -> String {
    let mut text = text.to_owned();
    for _ in 0..4 {
        let redacted = redact_encoded_url_params(&redact_raw_url_params(&text));
        if redacted == text {
            break;
        }
        text = redacted;
    }
    text
}

static QUOTED_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)(?P<prefix>['"]?{HEADER_NAMES}['"]?\s*[:=]\s*)(?P<value>"(?:\\[\s\S]|[^"\\])*"|'(?:''|[^'])*')"#
    ))
    .expect("quoted header regex")
});

static BARE_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)\b{HEADER_NAMES}\b\s*[:=]\s*")).expect("bare header regex")
});

static PLAIN_HEADER_ARG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)(--header\s+{HEADER_NAMES}\s+)")).expect("plain header arg regex")
});

static SUPPORT_BEARER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:Bearer\s+|Basic\s+)").expect("support bearer regex"));

static SECRET_FLAG_EQ_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)(?P<flag>{SECRET_ARG_FLAG})(?P<sep>\s*=\s*)"))
        .expect("secret flag equals regex")
});

static SECRET_FLAG_OPERAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)(?P<flag>{SECRET_ARG_FLAG})(?P<sep>\s+)"))
        .expect("secret flag operand regex")
});

static EMAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}").expect("email regex")
});

fn is_marker(value: &str) -> bool {
    matches!(value, "***" | "[REDACTED]")
        || value.starts_with("«redacted")
        || value.starts_with("[REDACTED")
}

fn looks_key_like(token: &str) -> bool {
    const KEY_CHARS: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789._~+/-";
    if token.is_empty()
        || !token
            .chars()
            .all(|ch| KEY_CHARS.contains(ch) || matches!(ch, '=' | ':'))
    {
        return false;
    }
    let trimmed = token.trim_end_matches(':');
    if let Some((before, after)) = trimmed.split_once(':') {
        if before.chars().count() >= 4
            && before.chars().all(|ch| KEY_CHARS.contains(ch))
            && !before.chars().all(|ch| ch.is_ascii_alphabetic())
        {
            return true;
        }
        if !after.is_empty()
            && before.chars().count() >= 4
            && after.chars().any(|ch| ch.is_ascii_digit())
        {
            return true;
        }
    }
    let alpha_only = trimmed.chars().all(|ch| ch.is_ascii_alphabetic());
    if alpha_only && trimmed.chars().count() <= 7 {
        return false;
    }
    let has_alpha = token.chars().any(|ch| ch.is_ascii_alphabetic());
    let has_digit = token.chars().any(|ch| ch.is_ascii_digit());
    if token.chars().count() >= 6 && has_alpha && has_digit {
        return true;
    }
    token.chars().filter(|ch| KEY_CHARS.contains(*ch)).count() >= 8
}

fn quoted_header_pass(text: &str) -> String {
    QUOTED_HEADER_RE
        .replace_all(text, |captures: &Captures<'_>| {
            let raw = &captures["value"];
            let quote = raw.chars().next().unwrap_or('"');
            format!("{}{quote}{REDACTED}{quote}", &captures["prefix"])
        })
        .into_owned()
}

fn token_end(text: &str, start: usize) -> usize {
    let mut end = start;
    while end < text.len() {
        let ch = text[end..].chars().next().expect("char boundary");
        if ch.is_whitespace() || matches!(ch, ',' | '}' | ']') {
            break;
        }
        end += ch.len_utf8();
    }
    end
}

fn skip_whitespace(text: &str, mut index: usize) -> usize {
    while index < text.len() {
        let ch = text[index..].chars().next().expect("char boundary");
        if !matches!(ch, ' ' | '\t') {
            break;
        }
        index += ch.len_utf8();
    }
    index
}

fn redact_header_value(
    text: &str,
    prefix_end: usize,
    replacements: &mut Vec<(usize, usize, String)>,
) {
    let start = prefix_end;
    if start >= text.len() {
        return;
    }
    let rest = &text[start..];
    if rest.starts_with("\\s") {
        return;
    }
    let scheme = ["Bearer ", "Basic ", "Digest "]
        .iter()
        .find(|scheme| {
            rest.get(..scheme.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(scheme))
        })
        .copied();
    if let Some(scheme) = scheme {
        let token_start = skip_whitespace(text, start + scheme.len());
        let end = token_end(text, token_start);
        if token_start >= end {
            return;
        }
        let token = &text[token_start..end];
        if is_marker(token) {
            return;
        }
        replacements.push((token_start, end, REDACTED.to_owned()));
        return;
    }
    let end = token_end(text, start);
    if start >= end {
        return;
    }
    let first = &text[start..end];
    // A previously masked value (`***`) can still be followed by cleartext; mask only a following
    // key-shaped word and keep prose (`x-api-key: *** see docs`) intact.
    if first == "***" || first == "[REDACTED]" {
        let next_start = skip_whitespace(text, end);
        let next_end = token_end(text, next_start);
        if next_start < next_end && looks_key_like(&text[next_start..next_end]) {
            replacements.push((next_start, next_end, REDACTED.to_owned()));
        }
        return;
    }
    if is_marker(first) {
        return;
    }
    replacements.push((start, end, REDACTED.to_owned()));
}

fn apply_replacements(text: &str, mut replacements: Vec<(usize, usize, String)>) -> String {
    replacements.sort_by_key(|(start, end, _)| (*start, *end));
    let mut out = String::with_capacity(text.len());
    let mut position = 0usize;
    for (start, end, replacement) in replacements {
        if start < position || end > text.len() {
            continue;
        }
        out.push_str(&text[position..start]);
        out.push_str(&replacement);
        position = end;
    }
    out.push_str(&text[position..]);
    out
}

fn bare_header_pass(text: &str) -> String {
    let mut replacements = Vec::new();
    for found in BARE_HEADER_RE.find_iter(text) {
        redact_header_value(text, found.end(), &mut replacements);
    }
    apply_replacements(text, replacements)
}

fn plain_header_arg_pass(text: &str) -> String {
    let mut replacements = Vec::new();
    for found in PLAIN_HEADER_ARG_RE.find_iter(text) {
        let rest_start = found.end();
        let rest = &text[rest_start..];
        if rest.is_empty() {
            continue;
        }
        let scheme = ["Bearer ", "Basic ", "Digest ", "*** "]
            .iter()
            .find(|scheme| {
                rest.get(..scheme.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(scheme))
            })
            .copied();
        if let Some(scheme) = scheme {
            let token_start = skip_whitespace(text, rest_start + scheme.len());
            let end = token_end(text, token_start);
            if token_start >= end {
                continue;
            }
            let token = &text[token_start..end];
            if is_marker(token) || (scheme == "*** " && !looks_key_like(token)) {
                continue;
            }
            replacements.push((token_start, end, REDACTED.to_owned()));
            continue;
        }
        let end = token_end(text, rest_start);
        if rest_start >= end {
            continue;
        }
        let token = &text[rest_start..end];
        if is_marker(token) {
            continue;
        }
        replacements.push((rest_start, end, REDACTED.to_owned()));
    }
    apply_replacements(text, replacements)
}

fn quoted_list_regex(quote: char) -> Regex {
    let q = regex::escape(&quote.to_string());
    Regex::new(&format!(
        r#"(?i){q}(?P<flag>[^{q}\n]{{1,128}}){q}\s*,\s*{q}(?P<value>[^{q}\n]{{1,512}}){q}"#
    ))
    .expect("quoted list regex")
}

fn is_secret_flag_name(name: &str) -> bool {
    let lowered = name.trim().to_ascii_lowercase();
    let trimmed = lowered.trim_start_matches('-');
    if lowered.starts_with("--") {
        // Validate against the exact flag set through a small anchored regex.
        static FLAG_RE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(&format!(r"(?i)^{SECRET_ARG_FLAG}$")).expect("secret flag regex")
        });
        return FLAG_RE.is_match(lowered.as_str());
    }
    let _ = trimmed;
    false
}

fn quoted_argv_pass(text: &str) -> String {
    let mut current = text.to_owned();
    for quote in ['"', '\''] {
        let regex = quoted_list_regex(quote);
        let source = current.clone();
        let mut replacements = Vec::new();
        for found in regex.captures_iter(&source) {
            let Some(whole) = found.get(0) else {
                continue;
            };
            let flag = &found["flag"];
            let value = &found["value"];
            let value_match = found.name("value").expect("value group");
            if value.starts_with('-') || value.is_empty() || is_marker(value) {
                continue;
            }
            let is_docker_login_p = flag == "-p"
                && source[..whole.start()]
                    .rsplit(['[', '{', '\n'])
                    .next()
                    .is_some_and(|before| {
                        let before = before.to_ascii_lowercase();
                        ["docker", "podman", "nerdctl"]
                            .iter()
                            .any(|launcher| before.contains(launcher))
                            && before.contains("login")
                    });
            if !is_secret_flag_name(flag) && !is_docker_login_p {
                continue;
            }
            let after = &source[whole.end()..];
            if after.trim_start().starts_with(':') {
                continue;
            }
            replacements.push((value_match.start(), value_match.end(), REDACTED.to_owned()));
        }
        if !replacements.is_empty() {
            current = apply_replacements(&source, replacements);
        }
    }
    current
}

fn flag_value_span(text: &str, start: usize) -> Option<(usize, usize, char)> {
    let quote = text[start..].chars().next()?;
    if quote == '"' || quote == '\'' {
        let inner_start = start + quote.len_utf8();
        let close = text[inner_start..].find(quote)? + inner_start;
        return Some((inner_start, close, quote));
    }
    let end = token_end(text, start);
    if end == start {
        return None;
    }
    Some((start, end, '\0'))
}

fn redact_flag_assignments(text: &str, regex: &Regex) -> String {
    let mut replacements = Vec::new();
    for found in regex.find_iter(text) {
        let value_start = found.end();
        let Some((start, end, _quote)) = flag_value_span(text, value_start) else {
            continue;
        };
        if start == end {
            continue;
        }
        let value = &text[start..end];
        if is_marker(value)
            || value.starts_with('$')
            || value.starts_with('<')
            || value.starts_with('%')
            || value.starts_with('{')
        {
            continue;
        }
        if value.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        replacements.push((start, end, REDACTED.to_owned()));
    }
    apply_replacements(text, replacements)
}

fn header_argv_quoted_pass(text: &str) -> String {
    let mut current = text.to_owned();
    for quote in ['"', '\''] {
        let q = regex::escape(&quote.to_string());
        let pattern = format!(
            r#"(?i){q}--header{q}\s*,\s*{q}(?P<name>{HEADER_NAMES}){q}\s*,\s*(?:{q}(?P<scheme>Bearer|Basic|Digest){q}\s*,\s*)?{q}(?P<value>[^{q}\n]*){q}"#
        );
        let Ok(regex) = Regex::new(&pattern) else {
            continue;
        };
        let source = current.clone();
        let mut replacements = Vec::new();
        for captures in regex.captures_iter(&source) {
            if let Some(value) = captures.name("value") {
                if !is_marker(value.as_str()) {
                    replacements.push((value.start(), value.end(), REDACTED.to_owned()));
                }
            }
        }
        if !replacements.is_empty() {
            current = apply_replacements(&source, replacements);
        }
    }
    current
}

fn support_bearer_pass(text: &str) -> String {
    let mut replacements = Vec::new();
    for found in SUPPORT_BEARER_RE.find_iter(text) {
        let mut token_start = found.end();
        while token_start < text.len() {
            let ch = text[token_start..].chars().next().expect("char boundary");
            if matches!(ch, ' ' | '\t') {
                token_start += ch.len_utf8();
            } else {
                break;
            }
        }
        let mut token_end = token_start;
        while token_end < text.len() {
            let ch = text[token_end..].chars().next().expect("char boundary");
            if ch.is_whitespace() || !(ch.is_ascii_alphanumeric() || "._~+/-=:".contains(ch)) {
                break;
            }
            token_end += ch.len_utf8();
        }
        if token_start >= token_end {
            continue;
        }
        let token = &text[token_start..token_end];
        let lowered = token.to_ascii_lowercase();
        if [
            "realm=",
            "scope=",
            "error=",
            "error_description=",
            "error_uri=",
        ]
        .iter()
        .any(|prefix| lowered.starts_with(prefix))
        {
            continue;
        }
        if is_marker(token) || token.chars().count() < 8 {
            continue;
        }
        replacements.push((token_start, token_end, REDACTED.to_owned()));
    }
    apply_replacements(text, replacements)
}

fn redact_emails(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut position = 0usize;
    for found in EMAIL_RE.find_iter(text) {
        let start = found.start();
        let end = found.end();
        let left_ok = start == 0
            || !bytes.get(start - 1).is_some_and(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'%' | b'+' | b'-')
            });
        let right_ok = end >= text.len()
            || !bytes.get(end).is_some_and(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'%' | b'+' | b'-')
            });
        if !left_ok || !right_ok {
            continue;
        }
        let domain = found
            .as_str()
            .rsplit_once('@')
            .map_or("", |(_, domain)| domain);
        let suffix = domain.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        if SYSTEMD_SUFFIXES.contains(&suffix.as_str()) {
            continue;
        }
        out.push_str(&text[position..start]);
        out.push_str(REDACTED_EMAIL);
        position = end;
    }
    if position == 0 {
        return text.to_owned();
    }
    out.push_str(&text[position..]);
    out
}

/// Strictly scrub one debug/support value, then optionally cap it at `max_chars` characters.
pub fn redact_debug_support_text(value: &str, max_chars: Option<usize>) -> String {
    if value.is_empty() {
        return String::new();
    }
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut text = text::redact_sensitive_text_full(
            value,
            RedactOptions {
                force: true,
                redact_url_credentials: true,
                ..RedactOptions::default()
            },
        );
        text = redact_url_params(&text);
        text = quoted_header_pass(&text);
        text = bare_header_pass(&text);
        text = header_argv_quoted_pass(&text);
        text = quoted_argv_pass(&text);
        text = redact_flag_assignments(&text, &SECRET_FLAG_EQ_RE);
        text = redact_flag_assignments(&text, &SECRET_FLAG_OPERAND_RE);
        text = plain_header_arg_pass(&text);
        text = support_bearer_pass(&text);
        redact_emails(&text)
    }));
    let text = match outcome {
        Ok(text) => text,
        Err(_) => return REDACTION_UNAVAILABLE.to_owned(),
    };
    match max_chars {
        Some(limit) => text.chars().take(limit).collect(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_support_redaction_masks_headers_flags_urls_bearer_and_emails() {
        let canaries = [
            "r36_REDACTED_url_canary_0123456789",
            "r36_REDACTED_header_canary_0123456789",
            "r36_REDACTED_env_canary_0123456789",
            "r36_REDACTED_argv_canary_0123456789",
            "r36_REDACTED_bearer_canary_0123456789",
        ];
        let structured = format!(
            "headers={{'Proxy-Authorization': 'Basic {}'}} Command ['provider', '--api-key', '{}'] \
             Bearer {} https://a.invalid/?next=%2Fx%3Ffoo%26token%3D{} \
             ?r=x%2526access_token%253D{}",
            canaries[1], canaries[3], canaries[4], canaries[0], canaries[0]
        );
        let out = redact_debug_support_text(&structured, None);
        for canary in canaries {
            assert!(!out.contains(canary), "{out}");
        }
        assert!(out.contains("[REDACTED]"), "{out}");

        let leaky = [
            ("x-api-key: Bearer abc1234", "abc1234"),
            ("-H 'x-auth-token: *** s3cr3t'", "s3cr3t"),
            ("Bearer qwertyuiopas=\"v\"", "qwertyuiopas"),
            ("x-api-key: *** qwertyuiopas", "qwertyuiopas"),
            ("--header x-api-key *** abc1234", "abc1234"),
            ("x-api-key: *** sk-abc:xyz123456", "xyz123456"),
            ("Basic user:passw0rd", "passw0rd"),
            ("Bearer abcd1234=efgh5678 x", "efgh5678"),
            ("?r=x%2526access_token%253Dtok123456789", "tok123456789"),
            ("token=abc123456789 fetch", "abc123456789"),
        ];
        for (input, secret) in leaky {
            let out = redact_debug_support_text(input, None);
            assert!(!out.contains(secret), "{input} -> {out}");
        }
        let benign = redact_debug_support_text("x-api-key: *** see docs", None);
        assert!(benign.ends_with(" see docs"), "{benign}");
        assert_eq!(redact_debug_support_text(&benign, None), benign);
        for prose in ["see: documentation", "time: 12:30:45"] {
            let kept = redact_debug_support_text(&format!("x-api-key: *** {prose}"), None);
            assert!(kept.ends_with(&format!(" {prose}")), "{kept}");
            assert_eq!(redact_debug_support_text(&kept, None), kept);
        }
        assert_eq!(
            redact_debug_support_text("Bearer realm=\"api\"", None),
            "Bearer realm=\"api\""
        );
        assert_eq!(
            redact_debug_support_text("--header X-API-Key Basic [REDACTED]", None),
            "--header X-API-Key Basic [REDACTED]"
        );
        // Email scrub keeps systemd template instances.
        let emails = redact_debug_support_text(
            "alice@example.com user@1000.service /tmp/bob@example.org",
            None,
        );
        assert!(!emails.contains("alice@example.com"), "{emails}");
        assert!(!emails.contains("bob@example.org"), "{emails}");
        assert!(emails.contains("[REDACTED_EMAIL]"), "{emails}");
        assert!(emails.contains("user@1000.service"), "{emails}");
        // Optional character cap.
        let capped = redact_debug_support_text("abcdefghij", Some(4));
        assert_eq!(capped, "abcd");
    }
}
