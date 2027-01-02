//! Additive plugin-registered redaction patterns (`agent/redact.py` plugin registry).
//!
//! Plugins may add credential-token regexes keyed by registration source; they can only
//! over-redact, never weaken built-ins. Registration validates patterns (valid regex, at least a
//! two-character literal prefix, no top-level alternation, no nested unbounded repeats), skips
//! duplicates and built-ins, and keeps the bounded registry in memory. Rust's regex engine has
//! no lookaround, so a trailing positive/negative `(?=...)`/`(?!...)` is compiled separately and
//! checked against the text following each match, and the upstream per-pattern trailing guard is
//! applied manually.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock, Mutex, RwLock};

use regex::Regex;

use super::provider_tokens;

/// Host-owned fallback matcher for plugin regexes using Python-only constructs the Rust `regex`
/// crate cannot compile (backreferences, non-trailing lookaround, atomic groups). The default is
/// unset: such patterns are rejected exactly as before. Broadcasting hosts/tests can inject a
/// bounded matcher (or a Python-side bridge) through [`set_plugin_redaction_fallback`].
pub trait PluginPatternFallbackMatcher: Send + Sync {
    /// Return non-overlapping `(start, end)` byte spans for `pattern` in `text`. Invalid spans
    /// are ignored by the masker.
    fn find_spans(&self, pattern: &str, text: &str) -> Vec<(usize, usize)>;
}

enum CompiledPattern {
    Regex {
        base: Regex,
        lookahead: Option<(bool, Regex)>,
        suppress_after_underscore: bool,
        suppress_after_hyphen: bool,
    },
    Fallback,
}

struct RegisteredPattern {
    source: String,
    original: String,
    prefix: String,
    compiled: CompiledPattern,
}

static PATTERNS: LazyLock<RwLock<Vec<RegisteredPattern>>> =
    LazyLock::new(|| RwLock::new(Vec::new()));
static REGISTRATION_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
static FALLBACK_MATCHER: LazyLock<RwLock<Option<Arc<dyn PluginPatternFallbackMatcher>>>> =
    LazyLock::new(|| RwLock::new(None));

/// Install or clear the host-owned fallback matcher for unsupported plugin regex constructs.
pub fn set_plugin_redaction_fallback(matcher: Option<Arc<dyn PluginPatternFallbackMatcher>>) {
    *FALLBACK_MATCHER
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = matcher;
}

fn strip_comments(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len());
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] == '\\' && index + 1 < chars.len() {
            out.push(chars[index]);
            out.push(chars[index + 1]);
            index += 2;
            continue;
        }
        if chars[index] == '('
            && index + 2 < chars.len()
            && chars[index + 1] == '?'
            && chars[index + 2] == '#'
        {
            index += 3;
            while index < chars.len() && chars[index] != ')' {
                index += 1;
            }
            if index < chars.len() {
                index += 1;
            }
            continue;
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn skip_char_class(bytes: &[u8], mut index: usize) -> usize {
    index += 2;
    while index < bytes.len() && bytes[index] != b']' {
        index += if bytes[index] == b'\\' { 2 } else { 1 };
    }
    (index + 1).min(bytes.len())
}

fn unbounded_quantifier_follows(bytes: &[u8], index: usize) -> bool {
    let Some(&ch) = bytes.get(index) else {
        return false;
    };
    if ch == b'*' || ch == b'+' {
        return true;
    }
    if ch == b'{' {
        let rest = &bytes[index + 1..];
        if let Some(close) = rest.iter().position(|byte| *byte == b'}') {
            let body = &rest[..close];
            return body.ends_with(b",") && body[..body.len() - 1].iter().all(u8::is_ascii_digit);
        }
    }
    false
}

/// `(has_top_level_alternation, has_nested_unbounded_repeat)`.
fn pattern_structure(pattern: &str) -> (bool, bool) {
    let bytes = pattern.as_bytes();
    let mut top_level = false;
    let mut nested = false;
    let mut groups = vec![false];
    let mut index = 0usize;
    while index < bytes.len() {
        let ch = bytes[index];
        if ch == b'\\' {
            index += 2;
            continue;
        }
        if ch == b'[' {
            index = skip_char_class(bytes, index);
            continue;
        }
        if ch == b'(' {
            groups.push(false);
        } else if ch == b')' {
            let inner = if groups.len() > 1 {
                groups.pop().unwrap_or(false)
            } else {
                false
            };
            if inner && unbounded_quantifier_follows(bytes, index + 1) {
                nested = true;
            }
            if let Some(last) = groups.last_mut() {
                *last = *last || inner;
            }
        } else if ch == b'|' && groups.len() == 1 {
            top_level = true;
        } else if unbounded_quantifier_follows(bytes, index) {
            if let Some(last) = groups.last_mut() {
                *last = true;
            }
            if ch == b'{'
                && let Some(close) = bytes[index..].iter().position(|byte| *byte == b'}')
            {
                index += close;
            }
        }
        index += 1;
    }
    (top_level, nested)
}

fn extract_literal_prefix(pattern: &str) -> String {
    const META: &[char] = &['[', '(', '\\', '.', '?', '*', '+', '|', '{', '^', '$'];
    pattern
        .chars()
        .take_while(|ch| !META.contains(ch))
        .collect()
}

fn last_char_class(pattern: &str) -> Option<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut last = None;
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] == '\\' {
            index += 2;
            continue;
        }
        if chars[index] == '[' {
            let mut end = index + 1;
            if chars.get(end) == Some(&'^') {
                end += 1;
            }
            if chars.get(end) == Some(&']') {
                end += 1;
            }
            while end < chars.len() && chars[end] != ']' {
                end += if chars[end] == '\\' { 2 } else { 1 };
            }
            let stop = (end + 1).min(chars.len());
            last = Some(chars[index..stop].iter().collect::<String>());
            index = stop;
            continue;
        }
        index += 1;
    }
    last
}

fn class_admits(class: &str, candidate: char) -> bool {
    let inner = class
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(class);
    Regex::new(&format!("^[{inner}]$"))
        .map(|regex| regex.is_match(&candidate.to_string()))
        .unwrap_or(true)
}

/// Split one trailing lookaround group off the pattern so the base regex can compile without
/// Rust regex lookaround support. Returns `(base, Some((positive, inner)))`.
fn split_trailing_lookaround(pattern: &str) -> (String, Option<(bool, String)>) {
    let chars: Vec<char> = pattern.chars().collect();
    if chars.last() != Some(&')') {
        return (pattern.to_owned(), None);
    }
    let mut depth = 0usize;
    let mut start = None;
    for index in (0..chars.len()).rev() {
        match chars[index] {
            ')' => depth += 1,
            '(' if depth > 0 => {
                depth -= 1;
                if depth == 0
                    && chars.get(index + 1) == Some(&'?')
                    && matches!(chars.get(index + 2), Some('=' | '!'))
                {
                    start = Some(index);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(start) = start else {
        return (pattern.to_owned(), None);
    };
    let positive = chars.get(start + 2) == Some(&'=');
    let inner: String = chars[start + 3..chars.len() - 1].iter().collect();
    let base: String = chars[..start].iter().collect();
    (base, Some((positive, inner)))
}

fn is_builtin_pattern(pattern: &str) -> bool {
    provider_tokens::TOKEN.as_str().contains(pattern)
}

/// Python-only regex constructs Rust's `regex` crate rejects (outside character classes).
fn has_python_only_construct(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut index = 0usize;
    let mut in_class = false;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => {
                if let Some(next) = bytes.get(index + 1)
                    && !in_class
                    && next.is_ascii_digit()
                    && *next != b'0'
                {
                    return true;
                }
                index += 2;
                continue;
            }
            b'[' if !in_class => in_class = true,
            b']' if in_class => in_class = false,
            b'(' if !in_class => {
                let rest = &bytes[index..];
                if rest.starts_with(b"(?<=")
                    || rest.starts_with(b"(?<!")
                    || rest.starts_with(b"(?=")
                    || rest.starts_with(b"(?!")
                    || rest.starts_with(b"(?>")
                    || rest.starts_with(b"(?(")
                {
                    return true;
                }
            }
            b'*' | b'+' | b'?' if !in_class && bytes.get(index + 1) == Some(&b'+') => {
                // Possessive quantifiers are accepted by Python 3.11+ but not Rust regex.
                return true;
            }
            _ => {}
        }
        index += 1;
    }
    false
}

fn mask_token(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() < 18 {
        return "***".to_owned();
    }
    let head: String = chars[..6].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

fn compile_pattern(source: &str, raw: &str, prefix: String) -> Option<RegisteredPattern> {
    let cleaned = strip_comments(raw.trim());
    if cleaned.is_empty() {
        return None;
    }
    let (top_alt, nested) = pattern_structure(&cleaned);
    if top_alt || nested {
        return None;
    }
    let (base_text, lookahead_text) = split_trailing_lookaround(&cleaned);
    if extract_literal_prefix(&base_text).chars().count() < 2 {
        return None;
    }
    let parsed = Regex::new(&base_text).ok().and_then(|base| {
        let lookahead = match lookahead_text {
            Some((positive, inner)) => Some((positive, Regex::new(&inner).ok()?)),
            None => None,
        };
        let (suppress_after_underscore, suppress_after_hyphen) = match last_char_class(&cleaned) {
            Some(class) => (class_admits(&class, '_'), class_admits(&class, '-')),
            None => (true, true),
        };
        Some(CompiledPattern::Regex {
            base,
            lookahead,
            suppress_after_underscore,
            suppress_after_hyphen,
        })
    });
    let compiled = match parsed {
        Some(compiled) => compiled,
        None => {
            let fallback_available = FALLBACK_MATCHER
                .read()
                .map(|fallback| fallback.is_some())
                .unwrap_or(false);
            if fallback_available && has_python_only_construct(&cleaned) {
                CompiledPattern::Fallback
            } else {
                return None;
            }
        }
    };
    Some(RegisteredPattern {
        source: source.to_owned(),
        original: cleaned,
        prefix,
        compiled,
    })
}

/// Additively register credential-token regexes from `source`; returns the accepted count.
/// Invalid entries, duplicates and built-ins are skipped, never raised.
pub fn register_redaction_patterns(source: &str, patterns: &[String]) -> usize {
    let _guard = REGISTRATION_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut accepted = Vec::new();
    for raw in patterns {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = strip_comments(trimmed);
        if is_builtin_pattern(&cleaned) {
            continue;
        }
        {
            let registry = PATTERNS
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if registry.iter().any(|pattern| pattern.original == cleaned)
                || accepted
                    .iter()
                    .any(|pattern: &RegisteredPattern| pattern.original == cleaned)
            {
                continue;
            }
        }
        let prefix = extract_literal_prefix(&cleaned);
        if let Some(compiled) = compile_pattern(source, trimmed, prefix) {
            accepted.push(compiled);
        }
    }
    let count = accepted.len();
    if count > 0 {
        PATTERNS
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(accepted);
    }
    count
}

/// Host-owned unload seam: drop every pattern registered by one plugin source.
pub fn unregister_redaction_patterns(source: &str) {
    PATTERNS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|pattern| pattern.source != source);
}

/// Drop every plugin-registered pattern (tests/host teardown only).
pub fn reset_plugin_redaction_patterns() {
    PATTERNS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

enum PatternSnapshot {
    Regex {
        base: Regex,
        suppress_underscore: bool,
        suppress_hyphen: bool,
        lookahead: Option<(bool, Regex)>,
        prefix: String,
    },
    Fallback {
        original: String,
        prefix: String,
    },
}

/// Mask plugin-registered patterns in text. Returns `None` when no pattern matched.
pub fn mask(text: &str, file_read: bool) -> Option<String> {
    let fallback = FALLBACK_MATCHER
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let snapshot: Vec<PatternSnapshot> = {
        let registry = PATTERNS
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if registry.is_empty() {
            return None;
        }
        registry
            .iter()
            .filter_map(|pattern| match &pattern.compiled {
                CompiledPattern::Regex {
                    base,
                    lookahead,
                    suppress_after_underscore,
                    suppress_after_hyphen,
                } => Some(PatternSnapshot::Regex {
                    base: Regex::new(base.as_str()).expect("valid base regex"),
                    suppress_underscore: *suppress_after_underscore,
                    suppress_hyphen: *suppress_after_hyphen,
                    lookahead: lookahead.as_ref().map(|(positive, regex)| {
                        (
                            *positive,
                            Regex::new(regex.as_str()).expect("valid lookahead"),
                        )
                    }),
                    prefix: pattern.prefix.clone(),
                }),
                CompiledPattern::Fallback => fallback.as_ref().map(|_| PatternSnapshot::Fallback {
                    original: pattern.original.clone(),
                    prefix: pattern.prefix.clone(),
                }),
            })
            .collect()
    };
    let mut current: Cow<'_, str> = Cow::Borrowed(text);
    let mut changed = false;
    for pattern in snapshot {
        let source = current.as_ref().to_owned();
        let mut out = String::new();
        let mut written = 0usize;
        let mut local_changed = false;
        match pattern {
            PatternSnapshot::Regex {
                base,
                suppress_underscore,
                suppress_hyphen,
                lookahead,
                prefix,
            } => {
                for found in base.find_iter(&source) {
                    if found.start() < written {
                        continue;
                    }
                    let end = found.end();
                    let bytes = source.as_bytes();
                    let next = bytes.get(end).copied();
                    let left_ok = found.start() == 0
                        || !bytes
                            .get(found.start() - 1)
                            .is_some_and(|byte| byte.is_ascii_alphanumeric());
                    let right_ok = !next.is_some_and(|byte| byte.is_ascii_alphanumeric())
                        && !(suppress_underscore && next == Some(b'_'))
                        && !(suppress_hyphen && next == Some(b'-'));
                    let look_ok = match &lookahead {
                        Some((positive, regex)) => {
                            let suffix = &source[end..];
                            let matches = regex.find(suffix).is_some_and(|hit| hit.start() == 0);
                            matches == *positive
                        }
                        None => true,
                    };
                    if !left_ok || !right_ok || !look_ok {
                        continue;
                    }
                    let token = &source[found.start()..end];
                    out.push_str(&source[written..found.start()]);
                    if file_read {
                        out.push_str(&format!("«redacted:{prefix}…»"));
                    } else {
                        out.push_str(&mask_token(token));
                    }
                    written = end;
                    local_changed = true;
                }
            }
            PatternSnapshot::Fallback { original, prefix } => {
                if let Some(matcher) = fallback.as_ref() {
                    let mut spans = matcher.find_spans(&original, &source);
                    spans.sort_unstable();
                    let mut masked = 0usize;
                    for (start, end) in spans {
                        if masked >= 4096 {
                            break;
                        }
                        if start >= end
                            || end > source.len()
                            || start < written
                            || !source.is_char_boundary(start)
                            || !source.is_char_boundary(end)
                        {
                            continue;
                        }
                        let token = &source[start..end];
                        out.push_str(&source[written..start]);
                        if file_read {
                            out.push_str(&format!("«redacted:{prefix}…»"));
                        } else {
                            out.push_str(&mask_token(token));
                        }
                        written = end;
                        local_changed = true;
                        masked += 1;
                    }
                }
            }
        }
        if local_changed {
            out.push_str(&source[written..]);
            current = Cow::Owned(out);
            changed = true;
        }
    }
    changed.then(|| current.into_owned())
}

/// Cheap gate for the hot redaction path.
pub fn has_patterns() -> bool {
    PATTERNS
        .read()
        .map(|registry| !registry.is_empty())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    #[test]
    fn registration_validation_masking_and_reset_follow_upstream_semantics() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_plugin_redaction_patterns();
        let key = format!("nvapi-{}", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcdEFGH");
        let pattern = r"nvapi-[A-Za-z0-9_-]{20,}".to_owned();
        // Unregistered shape passes through.
        assert_eq!(
            crate::redact::redact_sensitive_text(&format!("connect failed: {key}"), true),
            format!("connect failed: {key}")
        );
        assert_eq!(
            register_redaction_patterns("test", std::slice::from_ref(&pattern)),
            1
        );
        let normal = crate::redact::redact_sensitive_text(&format!("connect failed: {key}"), true);
        assert!(!normal.contains(&key), "{normal}");
        assert!(
            normal.contains("nvapi-") && normal.contains("..."),
            "{normal}"
        );
        let file = crate::redact::redact_sensitive_text_full(
            &format!("api_base_key: {key}"),
            crate::redact::RedactOptions {
                force: true,
                file_read: true,
                ..crate::redact::RedactOptions::default()
            },
        );
        assert!(file.contains("«redacted:nvapi-…»"), "{file}");

        // Duplicate, built-in, invalid regex, unprefixed, top-level alternation and nested
        // unbounded quantifiers are rejected.
        assert_eq!(
            register_redaction_patterns("test", std::slice::from_ref(&pattern)),
            0
        );
        let builtin = provider_tokens::TOKEN
            .as_str()
            .split('|')
            .next()
            .unwrap()
            .to_owned();
        assert_eq!(register_redaction_patterns("test", &[builtin]), 0);
        assert_eq!(
            register_redaction_patterns("test", &["nvapi-[unclosed".to_owned()]),
            0
        );
        assert_eq!(
            register_redaction_patterns("test", &[".*secret.*".to_owned()]),
            0
        );
        assert_eq!(
            register_redaction_patterns("test", &["x[A-Za-z0-9]{30,}".to_owned()]),
            0
        );
        assert_eq!(
            register_redaction_patterns("test", &["ab|.*".to_owned(), "ab|cd".to_owned()]),
            0
        );
        assert_eq!(
            register_redaction_patterns(
                "test",
                &[
                    "ab(a+)+".to_owned(),
                    "ab(?:x*)*".to_owned(),
                    "ab((x+)y)*".to_owned()
                ]
            ),
            0
        );
        // Grouped alternation and escaped/class pipes are accepted.
        assert_eq!(
            register_redaction_patterns(
                "test",
                &[
                    r"zq(?:tok|key)-[A-Za-z0-9]{20,}".to_owned(),
                    r"xy\|[A-Za-z0-9]{20,}".to_owned(),
                    r"wv[|][A-Za-z0-9]{20,}".to_owned(),
                ]
            ),
            3
        );
        // Trailing guard: narrow body masks token and keeps an underscore suffix, bounded body
        // does not mask a prefix of a longer run, and lookahead/comment patterns still work.
        assert_eq!(
            register_redaction_patterns(
                "test",
                &[
                    r"zzkey-[A-Za-z0-9]{10,}".to_owned(),
                    r"zzlook-[A-Za-z0-9]{10,}(?=[\s.,])".to_owned(),
                    r"qqkey-[a-z0-9-]{8}".to_owned(),
                    r"qqkey_[a-z0-9_]{8}".to_owned(),
                    r"zzcomment-[A-Za-z0-9]{10,}(?# [)".to_owned(),
                    r"wwkey-[A-Za-z0-9+/]{20}".to_owned(),
                ]
            ),
            6
        );
        let token = format!("zzkey-{}", "K".repeat(12));
        let out = crate::redact::redact_sensitive_text(&format!("failed: {token}_RETRY"), true);
        assert!(!out.contains(&token), "{out}");
        assert!(out.contains("_RETRY"), "{out}");
        let look = "zzlook-Ab3dE5gH7jK9mN1pQ3sT5vX7";
        let out = crate::redact::redact_sensitive_text(&format!("failed: {look} here"), true);
        assert!(!out.contains(look), "{out}");
        for text in [
            "see qqkey-abcd-efg-hijk-lmno for details",
            "see qqkey_abcd_efg_hijk_lmno for details",
            "the nvapi-endpoint docs describe rate limits",
        ] {
            assert_eq!(
                crate::redact::redact_sensitive_text(text, true),
                text,
                "{text}"
            );
        }
        let ww = "wwkey-Ab3dE5gH7jK9mN1pQ3s";
        let out = crate::redact::redact_sensitive_text(&format!("failed: {ww}/+next"), true);
        assert!(!out.contains(ww), "{out}");
        let comment = format!("zzcomment-{}", "K".repeat(12));
        assert!(
            !crate::redact::redact_sensitive_text(&format!("x {comment} y"), true)
                .contains(&comment)
        );
        unregister_redaction_patterns("test");
        reset_plugin_redaction_patterns();
        assert!(!has_patterns());
    }

    struct TokenFallback;

    impl PluginPatternFallbackMatcher for TokenFallback {
        fn find_spans(&self, pattern: &str, text: &str) -> Vec<(usize, usize)> {
            if !pattern.contains("\\1") {
                return Vec::new();
            }
            let mut spans = Vec::new();
            for (start, _) in text.match_indices("tbk-") {
                let end = text[start..]
                    .find(|ch: char| ch.is_whitespace())
                    .map_or(text.len(), |offset| start + offset);
                spans.push((start, end));
            }
            spans
        }
    }

    #[test]
    fn plugin_regex_fallback_seam_handles_python_only_constructs() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_plugin_redaction_patterns();
        set_plugin_redaction_fallback(None);
        let pattern = r"tbk-([A-Za-z0-9]{8,})-\1".to_owned();
        // Without a fallback matcher, Python-only backreferences are rejected as before.
        assert_eq!(
            register_redaction_patterns("fallback-test", std::slice::from_ref(&pattern)),
            0
        );
        set_plugin_redaction_fallback(Some(Arc::new(TokenFallback)));
        // Malformed regexes remain rejected even with a matcher installed.
        assert_eq!(
            register_redaction_patterns(
                "fallback-test",
                &[
                    "tbk-[unclosed".to_owned(),
                    "ab|.*".to_owned(),
                    "tbk-([A-Za-z0-9]{8,})+".to_owned(),
                ]
            ),
            0
        );
        assert_eq!(
            register_redaction_patterns("fallback-test", std::slice::from_ref(&pattern)),
            1
        );
        let token = "tbk-AbCd1234-AbCd1234";
        let out = crate::redact::redact_sensitive_text(&format!("failed: {token} done"), true);
        assert!(!out.contains(token), "{out}");
        assert!(out.contains("tbk-") && out.contains("..."), "{out}");
        let file = crate::redact::redact_sensitive_text_full(
            &format!("failed: {token} done"),
            crate::redact::RedactOptions {
                force: true,
                file_read: true,
                ..crate::redact::RedactOptions::default()
            },
        );
        assert!(file.contains("«redacted:tbk-…»"), "{file}");
        assert!(file.contains("done"), "{file}");
        unregister_redaction_patterns("fallback-test");
        reset_plugin_redaction_patterns();
        set_plugin_redaction_fallback(None);
    }
}
