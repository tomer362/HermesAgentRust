//! Free-text credential redaction for display boundaries (upstream
//! `agent/redact.py::redact_sensitive_text`): private-key blocks, vendor-prefixed and
//! control/CSI-split tokens, ENV / YAML / dotted / spaced-config / JSON / Python-repr /
//! credential-store / cookie / labelled-field assignments, bearer and secret/cookie headers,
//! Telegram/Zhipu/Discord tokens, database and URL credentials, connection strings and Azure
//! `AccountKey`/`SharedAccessSignature` keys, JWTs, Webapp sign-in links, Signal/E.164 phone
//! numbers, force-only `NAME=user:pass` / `//user:pass@host` shapes, opt-in strict URL and
//! form-body passes, and exact-value redaction for vault/secret-source registries.
//!
//! `file_read`, `code_file` and `secret_file` mode distinctions follow upstream: file reads use
//! non-reusable sentinels and skip assignments unless the source is classified secret-bearing;
//! `secret_file` wins over `code_file` so classified files never fail open.

use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::{provider_tokens, references};

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("redaction pattern is valid")
}

/// Upstream `_mask_token`: 6 prefix / 4 suffix, 18-char floor, empty -> `***`.
fn mask_token(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() < 18 {
        return "***".to_owned();
    }
    let head: String = chars[..6].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?s)-----BEGIN[A-Z ]*PRIVATE KEY-----.*?-----END[A-Z ]*PRIVATE KEY-----")
});
static AGE_KEY: LazyLock<Regex> = LazyLock::new(|| re(r"AGE-SECRET-KEY-1[A-Z0-9]{20,}"));
static ENV_UPPER: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"([A-Z0-9_]{0,50}(?:API_?KEY|KEY|TOKEN|SECRET|PASSWORD|PASSWD|PASS|PW|CREDENTIAL|AUTH)[A-Z0-9_]{0,50})\s*=\s*(?:"([^"]*)"|'([^']*)'|(\S+))"#,
    )
});
static ENV_LOWER: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)([a-z0-9_]+_(?:key|pass|pw|token|secret|password|passwd|credential|auth))\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"']\S*))"#,
    )
});
const FLAG_NAMES: &str = r"(?:password|passwd|passphrase|pass|token|api[-_]?key|apikey|client[-_]?secret|access[-_]?key|account[-_]?key|auth[-_]?token|session[-_]?token|secret|bearer|credential)s?";
/// Upstream `_QUOTED_FLAG_VALUE`: closed double/single quotes may span newlines and honour
/// backslash escapes / shell `'\''` splices, an unterminated quote masks through end of line,
/// and bare values stop at whitespace.
const QUOTED_FLAG_VALUE: &str =
    r##""(?:\\[\s\S]|[^"\\]){1,512}"|'(?:'\\''|[^']){1,512}'|["'][^\n]*|\S+"##;
/// Upstream `_CLI_SECRET_FLAG_RE` prefix guard: a single dash right after a closer is code
/// (`(\\d+)-token`), while `--` stays a flag after `)`/`]`/`}` (`run(a)--token=x`).
static CLI_FLAG: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)(^|[^\w\-])((?:--|-){FLAG_NAMES})(\s*=|\s+)({QUOTED_FLAG_VALUE})"#
    ))
});
static QUOTED_ARGV_DOUBLE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)"(?P<flag>--?{FLAG_NAMES})"\s*,\s*"(?P<value>[^"\s\\-][^"\s\\]{{0,511}})""#
    ))
});
static QUOTED_ARGV_SINGLE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)'(?P<flag>--?{FLAG_NAMES})'\s*,\s*'(?P<value>[^'\s\\-][^'\s\\]{{0,511}})'"#
    ))
});
static DOCKER_ARGV_DOUBLE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)"(?:docker|podman|nerdctl)"\s*,\s*"login"[^\n\])]*?"-p"\s*,\s*"(?P<value>[^"\s\\-][^"\s\\]{0,511})""#,
    )
});
static DOCKER_ARGV_SINGLE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)'(?:docker|podman|nerdctl)'\s*,\s*'login'[^\n\])]*?'-p'\s*,\s*'(?P<value>[^'\s\\-][^'\s\\]{0,511})'"#,
    )
});
static DOCKER_LOGIN_P: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"\b((?:docker|podman|nerdctl)\s+login\b[^\n;|&]*?\s-p\s*)({QUOTED_FLAG_VALUE})"#
    ))
});
static BEARER: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b(bearer\s+)([A-Za-z0-9._~+/=\-]{8,})"));
static DB_CONNSTR: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)((?:postgres(?:ql)?|mysql|mongodb(?:\+srv)?|rediss?|amqps?)://[^:\s]*:)([^@\s:]+(?::[^@\s:/][^@\s:]*)*)(@)",
    )
});
static USERINFO: LazyLock<Regex> = LazyLock::new(|| re(r#"(//)([^/\s?#@"]+)@"#));
static NETWORK_PATH: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(^|[\s"'=(`,\[])(//)([^/\s?#@:"]+):([^/\s?#@"]{8,})@"#));
static ENV_LOOKUP: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(?:os\.(?:getenv|environ)|process\.env|\$ENV\{)"));
static SHELL_VAR: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^(?:\$\{?[A-Za-z_][A-Za-z0-9_]*\}?|\$\(|~|/)(?:[\w./:\-]|\$\{?[A-Za-z_][A-Za-z0-9_]*\}?)*$",
    )
});
static OPAQUE_SEGMENT: LazyLock<Regex> = LazyLock::new(|| re(r"^[^.]{16,}$"));

const CONFIG_LITERALS: [&str; 8] = ["true", "false", "yes", "no", "on", "off", "null", "none"];

type Masker = Box<dyn Fn(&str) -> String>;

fn reusable_mask(token: &str) -> String {
    mask_token(token)
}

fn file_mask() -> Masker {
    Box::new(super::provider_tokens::nonreusable)
}

static REDACTION_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^(?:\*{3}|«redacted(?::[^»\s]*|-secret)»|\[REDACTED(?: PRIVATE KEY\])?)$")
});

/// Upstream `_is_redaction_marker` full match: an earlier pass's marker is skipped, while
/// `***MyRealPass9` or `«redacted:ghp_…» tail` still carries cleartext and is masked.
fn is_marker(value: &str) -> bool {
    REDACTION_MARKER.is_match(value)
}

/// Upstream assignment guard: only a value that IS `***` or starts with the sentinel is
/// already masked; a sentinel followed by cleartext is not.
fn already_redacted(value: &str) -> bool {
    value == "***" || value.starts_with("«redacted")
}

static DSN_PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^(?:<(?:[a-z][a-z_ -]*|[A-Z][A-Z_ -]*)>|\$\{?[A-Z_][A-Z0-9_]*\}?|%[A-Z_][A-Z0-9_]*%)$")
});

/// Upstream `_is_userinfo_placeholder`: templates, docs placeholders and field names.
fn is_placeholder(value: &str) -> bool {
    (value.starts_with('{') && value.ends_with('}'))
        || DSN_PLACEHOLDER.is_match(value)
        || matches!(
            value.to_lowercase().as_str(),
            "password" | "passwd" | "pass" | "pw" | "pwd" | "secret" | "token"
        )
}

fn key_tokens(key: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut previous_lower = false;
    for ch in key.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            previous_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && previous_lower && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        previous_lower = ch.is_ascii_lowercase();
        current.push(ch.to_ascii_lowercase());
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn password_key(key: &str) -> bool {
    let lower = key.to_lowercase();
    lower.contains("passwd")
        || lower.contains("password")
        || key_tokens(key)
            .iter()
            .any(|word| matches!(word.as_str(), "pass" | "pw"))
}

fn glued_credential_env(key: &str) -> bool {
    let key = key.trim_matches(['"', '\'']);
    ["PGPASSWORD", "MYSQL_PWD", "SSHPASS"]
        .iter()
        .any(|name| key.eq_ignore_ascii_case(name))
}

fn has_secret_keyword(key: &str) -> bool {
    let lower = key.to_lowercase();
    glued_credential_env(key)
        || password_key(key)
        || ["token", "secret", "credential", "apikey"]
            .iter()
            .any(|word| lower.ends_with(word))
        || key_tokens(key).iter().any(|word| {
            matches!(
                word.as_str(),
                "token" | "secret" | "credential" | "auth" | "key" | "apikey" | "bearer"
            )
        })
}

/// Upstream `_STRONG_KEY_KEYWORD_RE`: credential-specific names regardless of value length.
fn is_qualified_key_name(key: &str) -> bool {
    let words = key_name_words(key);
    words.len() >= 2
        && words.last().is_some_and(|word| word == "key")
        && words[..words.len() - 1]
            .iter()
            .any(|word| KEY_SECRET_QUALIFIERS.contains(&word.as_str()))
}

fn strong_key(key: &str) -> bool {
    if is_qualified_key_name(key) {
        return true;
    }
    let words = key_tokens(key);
    words.iter().any(|word| {
        matches!(
            word.as_str(),
            "secret" | "credential" | "auth" | "bearer" | "apikey"
        )
    }) || words.windows(2).any(|pair| {
        matches!(
            pair[0].as_str(),
            "api" | "auth" | "access" | "refresh" | "session" | "id" | "bearer"
        ) && matches!(pair[1].as_str(), "key" | "token")
    }) || words
        .windows(2)
        .any(|pair| pair[0] == "key" && pair[1] == "material")
}

fn looks_opaque(value: &str) -> bool {
    let len = value.chars().count();
    if len >= 16 && value.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    if len >= 20
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./+=-".contains(c))
    {
        return true;
    }
    if len < 12 {
        return false;
    }
    let classes = [
        value.chars().any(|c| c.is_ascii_lowercase()),
        value.chars().any(|c| c.is_ascii_uppercase()),
        value.chars().any(|c| c.is_ascii_digit()),
    ];
    classes.iter().filter(|present| **present).count() >= 2
}

/// Upstream `_should_redact_assignment`.
fn should_redact(key: &str, value: &str, check_keyword: bool) -> bool {
    if ENV_LOOKUP.is_match(value) || already_redacted(value) {
        return false;
    }
    if CONFIG_LITERALS.contains(&value.to_lowercase().as_str()) {
        return false;
    }
    if check_keyword && !has_secret_keyword(key) {
        return false;
    }
    let password = password_key(key);
    if !password && SHELL_VAR.is_match(value) {
        let opaque_path = value.split('/').any(|segment| {
            OPAQUE_SEGMENT.is_match(segment)
                && segment.chars().any(|c| c.is_ascii_lowercase())
                && segment.chars().any(|c| c.is_ascii_uppercase())
                && segment.chars().any(|c| c.is_ascii_digit())
        });
        if value.starts_with('$') || !opaque_path {
            return false;
        }
    }
    password || strong_key(key) || glued_credential_env(key) || looks_opaque(value)
}

fn assignment(captures: &Captures<'_>, check_keyword: bool, mask: &Masker) -> String {
    let whole = captures.get(0).expect("match").as_str();
    let key = &captures[1];
    let (quote, value) = if let Some(value) = captures.get(2) {
        ("\"", value.as_str())
    } else if let Some(value) = captures.get(3) {
        ("'", value.as_str())
    } else {
        ("", captures.get(4).map_or("", |value| value.as_str()))
    };
    if value.is_empty() || !should_redact(key, value, check_keyword) {
        return whole.to_owned();
    }
    format!("{key}={quote}{}{quote}", mask(value))
}

// ---- header, token, URL and connection-string passes ----

static JWT: LazyLock<Regex> =
    LazyLock::new(|| re(r"eyJ[A-Za-z0-9_-]{10,}(?:\.[A-Za-z0-9_=-]{4,}){0,2}"));
static TELEGRAM: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?P<boundary>\\[nrtbfv]|\\x[0-9a-fA-F]{2}|\\u[0-9a-fA-F]{4}|",
        r"\\U[0-9a-fA-F]{8}|%[0-9a-fA-F]{2}|",
        r"(?P<csi>(?:\x1b|\\x1b|\\u001[bB]|\\033)\[[0-?]*[ -/]*[@-~]))?",
        r"(?P<bot>bot)?(?P<id>\d{8,}):(?P<body>[-A-Za-z0-9_]{30,})"
    ))
});
static ZHIPU: LazyLock<Regex> =
    LazyLock::new(|| re(r"(^|[^A-Za-z0-9_.\-])([0-9a-f]{32}\.[A-Za-z0-9]{16,})"));
static DISCORD: LazyLock<Regex> = LazyLock::new(|| {
    re(r"mfa\.[A-Za-z0-9_-]{84}|[MNO][A-Za-z0-9_-]{22,27}\.[A-Za-z0-9_-]{6,7}\.[A-Za-z0-9_-]{27,}")
});
const SECRET_HEADERS: &str =
    r"(?:x-api-key|x-goog-api-key|api-key|apikey|x-api-token|x-auth-token|x-access-token)";
static HEADER_LINE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?im)(^[ \t]*(?:[<>][ \t]+)?{SECRET_HEADERS}[ \t]*:[ \t]*)([^\r\n]+)"
    ))
});
/// Upstream `_SECRET_HEADER_DOUBLE_QUOTED_RE`: shell line continuations inside the option and the
/// value (`-H \\\n "x-api-key: \\\n secret"`) and escaped characters are part of the value.
static HEADER_DOUBLE_QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)((?:^|[ \t])(?:-H(?:(?:[ \t]|\\\r?\n)*|=)|--header(?:(?:[ \t]|\\\r?\n)+|=))")({SECRET_HEADERS}:[ \t]*)((?:\\\r?\n|\\.|[^"\\\r\n])+)(")"#
    ))
});
static HEADER_SINGLE_QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)((?:^|[ \t])(?:-H(?:(?:[ \t]|\\\r?\n)*|=)|--header(?:(?:[ \t]|\\\r?\n)+|=))')({SECRET_HEADERS}:[ \t]*)([^'\r\n]+)(')"#
    ))
});
static HEADER_UNQUOTED_CURL: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)((?:^|[ \t])(?:-H(?:(?:[ \t]|\\\r?\n)*|=)|--header(?:(?:[ \t]|\\\r?\n)+|=)){SECRET_HEADERS}:)((?:\\[^\r\n]|[^ \t\r\n;&|<>()$`\\])+)"#
    ))
});
static COOKIE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?im)(^[ \t]*(?:[<>][ \t]+)?(?:Set-)?Cookie:[ \t]*)([!#$%&'*+\-.^_`|~0-9A-Za-z]+=[^\r\n]*)",
    )
});
static COOKIE_DOUBLE_QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)((?:^|[ \t])(?:-H(?:(?:[ \t]|\\\r?\n)*|=)|--header(?:(?:[ \t]|\\\r?\n)+|=))")((?:Set-)?Cookie:[ \t]*)([!#$%&'*+\-.^_`|~0-9A-Za-z]+=(?:\\\r?\n|\\.|[^"\\\r\n])*)(")"#,
    )
});
static COOKIE_SINGLE_QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)((?:^|[ \t])(?:-H(?:(?:[ \t]|\\\r?\n)*|=)|--header(?:(?:[ \t]|\\\r?\n)+|=))')((?:Set-)?Cookie:[ \t]*)([!#$%&'*+\-.^_`|~0-9A-Za-z]+=[^'\r\n]*)(')"#,
    )
});
static COOKIE_UNQUOTED_CURL: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)((?:^|[ \t])(?:-H(?:(?:[ \t]|\\\r?\n)*|=)|--header(?:(?:[ \t]|\\\r?\n)+|=))(?:Set-)?Cookie:[ \t]*)([!#$%&'*+\-.^_`|~0-9A-Za-z]+=(?:\\[^\r\n]|[^ \t\r\n;&|<>()$`\\])*)"#,
    )
});
static CONTINUED_CURL_HEADER: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?:^|[ \t])(?:-H|--header)(?:[ \t]+|=).*\\[ \t]*$"));
static COOKIE_INLINE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)(\b(?:Set-)?Cookie:[ \t]*)([!#$%&'*+\-.^_`|~0-9A-Za-z]+=(?:"[^"\r\n]*"|[^\s;\\"`]*)(?:;[ \t]*[!#$%&'*+\-.^_`|~0-9A-Za-z]+=(?:"[^"\r\n]*"|[^\s;\\"`]*))*)"#,
    )
});
static AUTH_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?i)((?:Proxy-)?Authorization:\s*)(`?[A-Za-z][\w.+-]*\s+)?(\$\([^)\r\n]*\)|[^\s"']+)"#)
});
static MASKED_VALUE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(?:\*{3}|«redacted(?::[^»\s]*|-secret)»|\[REDACTED\])(?:\s|$)"));

/// Upstream `is_reference_value` (variable references and placeholders, not credentials).
fn is_reference_value(value: &str) -> bool {
    references::is_reference_value(value)
}

fn continued_curl_header(source: &str, start: usize) -> bool {
    let line_start = source[..start].rfind('\n').map_or(0, |index| index + 1);
    if line_start == 0 {
        return false;
    }
    let mut previous_end = line_start - 1;
    if previous_end > 0 && source.as_bytes()[previous_end - 1] == b'\r' {
        previous_end -= 1;
    }
    let previous_start = source[..previous_end]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    CONTINUED_CURL_HEADER.is_match(&source[previous_start..previous_end])
}

fn header_line(source: &str, captures: &Captures<'_>) -> String {
    let start = captures.get(0).map_or(0, |matched| matched.start());
    if continued_curl_header(source, start) {
        return captures[0].to_owned();
    }
    if MASKED_VALUE.is_match(&captures[2]) || is_reference_value(&captures[2]) {
        return captures[0].to_owned();
    }
    format!("{}***", &captures[1])
}

const AUTH_SCHEMES: [&str; 8] = [
    "bearer",
    "basic",
    "bot",
    "token",
    "digest",
    "negotiate",
    "ntlm",
    "oauth",
];

fn redact_headers(text: &str) -> String {
    let source = text;
    let mut text = HEADER_LINE
        .replace_all(text, |c: &Captures<'_>| header_line(source, c))
        .into_owned();
    for pattern in [&*HEADER_DOUBLE_QUOTED, &*HEADER_SINGLE_QUOTED] {
        let haystack = text.clone();
        text = pattern
            .replace_all(&haystack, |c: &Captures<'_>| {
                let value_start = c.get(3).map_or(0, |matched| matched.start());
                if is_reference_value(&c[3]) || references::reference_at(&haystack, value_start) {
                    c[0].to_owned()
                } else {
                    format!("{}{}***{}", &c[1], &c[2], &c[4])
                }
            })
            .into_owned();
    }
    {
        let haystack = text.clone();
        text = HEADER_UNQUOTED_CURL
            .replace_all(&haystack, |c: &Captures<'_>| {
                if is_reference_value(&c[2]) {
                    c[0].to_owned()
                } else {
                    format!("{}***", &c[1])
                }
            })
            .into_owned();
    }
    text = redact_secret_header_inline(&text);
    {
        let haystack = text.clone();
        text = COOKIE_LINE
            .replace_all(&haystack, |c: &Captures<'_>| header_line(&haystack, c))
            .into_owned();
    }
    for pattern in [&*COOKIE_DOUBLE_QUOTED, &*COOKIE_SINGLE_QUOTED] {
        let haystack = text.clone();
        text = pattern
            .replace_all(&haystack, |c: &Captures<'_>| {
                format!("{}{}***{}", &c[1], &c[2], &c[4])
            })
            .into_owned();
    }
    {
        let haystack = text.clone();
        text = COOKIE_UNQUOTED_CURL
            .replace_all(&haystack, |c: &Captures<'_>| format!("{}***", &c[1]))
            .into_owned();
    }
    COOKIE_INLINE
        .replace_all(&text, |c: &Captures<'_>| format!("{}***", &c[1]))
        .into_owned()
}

static HEADER_INLINE_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"(?i){SECRET_HEADERS}[ \t]*:[ \t]*")));

fn redact_secret_header_inline(text: &str) -> String {
    if !text.contains(':') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut position = 0usize;
    for found in HEADER_INLINE_PREFIX.find_iter(text) {
        if found.start() < position {
            continue;
        }
        let value_start = found.end();
        if value_start >= text.len() {
            continue;
        }
        let rest = &text[value_start..];
        let first = rest.chars().next().expect("non-empty");
        if matches!(first, '\n' | '\r' | '"' | '\'') {
            continue;
        }
        let mut cursor = value_start;
        // Leading grouping/operator characters belong to the value only when a value char
        // follows (`&opaque…` is one credential; `&& ls` is shell syntax).
        while cursor < text.len() {
            let ch = text[cursor..].chars().next().expect("char boundary");
            if !matches!(ch, '<' | '(' | '&' | ';' | '|') {
                break;
            }
            let after = cursor + ch.len_utf8();
            let next = text[after..].chars().next();
            if next.is_none_or(|next| {
                next.is_whitespace() || matches!(next, ';' | '&' | '|' | '<' | '>' | '(' | ')')
            }) {
                break;
            }
            cursor = after;
        }
        let mut end = cursor;
        while end < text.len() {
            let ch = text[end..].chars().next().expect("char boundary");
            if ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | '(' | ')' | '`' | '\\') {
                break;
            }
            if matches!(ch, ';' | '&' | '|') {
                let after = end + ch.len_utf8();
                let next = text[after..].chars().next();
                if next.is_none_or(|next| {
                    next.is_whitespace() || matches!(next, ';' | '&' | '|' | '<' | '>' | '(' | ')')
                }) {
                    break;
                }
            }
            end += ch.len_utf8();
        }
        if end == value_start {
            continue;
        }
        let value = &text[value_start..end];
        if MASKED_VALUE.is_match(value)
            || is_reference_value(value)
            || references::reference_at(text, value_start)
        {
            continue;
        }
        // A substitution whose arguments are the literal credential leaks if only `$(` is
        // masked: consume through its closing parenthesis so the literal is masked too.
        if value.starts_with("$(") {
            let mut depth = 0usize;
            let mut scan = end;
            while scan < text.len() {
                let ch = text[scan..].chars().next().expect("char boundary");
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        depth = depth.saturating_sub(1);
                        scan += ch.len_utf8();
                        if depth == 0 {
                            break;
                        }
                        continue;
                    }
                    '\n' | '\r' | '"' | '\'' => break,
                    _ => {}
                }
                scan += ch.len_utf8();
            }
            end = scan.max(end);
        }
        out.push_str(&text[position..value_start]);
        out.push_str("***");
        position = end;
    }
    if position == 0 {
        return text.to_owned();
    }
    out.push_str(&text[position..]);
    out
}

fn redact_authorization(text: &str) -> String {
    if !text.to_lowercase().contains("uthorization") {
        return text.to_owned();
    }
    let source = text;
    AUTH_HEADER
        .replace_all(text, |c: &Captures<'_>| {
            let value = &c[3];
            // A scheme word with no token after it (possibly followed only by closing
            // punctuation) is not a credential.
            let bare_scheme = value.trim_end_matches(['`', ')', ']', ',', '.', ';', ':', '!', '?']);
            if c.get(2).is_none() && AUTH_SCHEMES.contains(&bare_scheme.to_lowercase().as_str()) {
                return c[0].to_owned();
            }
            let value_start = c.get(3).map_or(0, |m| m.start());
            // A regex whitespace class right after the colon (`Authorization:\s*`) is this
            // pattern's own source, not a header credential.
            if source[value_start..].starts_with("\\s")
                && source[value_start + 2..]
                    .chars()
                    .next()
                    .is_some_and(|ch| matches!(ch, '*' | '+' | '?'))
            {
                return c[0].to_owned();
            }
            if is_reference_value(value)
                || (value.starts_with("$(") && references::reference_at(source, value_start))
            {
                return c[0].to_owned();
            }
            let masked = if value.starts_with("$(") {
                "***".to_owned()
            } else {
                mask_token(value)
            };
            format!("{}{}{}", &c[1], c.get(2).map_or("", |m| m.as_str()), masked)
        })
        .into_owned()
}

fn telegram_boundary_valid(
    boundary: Option<&str>,
    csi: bool,
    token_start: usize,
    source: &str,
) -> bool {
    if let Some(boundary) = boundary {
        if csi {
            return true;
        }
        if boundary.starts_with("\\") && boundary.len() == 2 {
            // `\n`, `\t`, `\r`, `\b`, `\f`, `\v` decode to control characters.
            return true;
        }
        let hex = if let Some(rest) = boundary.strip_prefix('%') {
            rest
        } else if boundary.starts_with("\\x")
            || boundary.starts_with("\\u")
            || boundary.starts_with("\\U")
        {
            boundary.get(2..).unwrap_or("")
        } else {
            return false;
        };
        let Ok(value) = u32::from_str_radix(hex, 16) else {
            return true;
        };
        if value > 0x10FFFF {
            return false;
        }
        let Some(ch) = char::from_u32(value) else {
            return false;
        };
        return !(ch.is_ascii_alphabetic() || ch == '_' || ch.is_numeric());
    }
    match source[..token_start].chars().next_back() {
        Some(ch) => !(ch.is_ascii_alphanumeric() || ch == '_' || ch.is_numeric()),
        None => true,
    }
}

fn redact_telegram(text: &str) -> String {
    let source = text;
    TELEGRAM
        .replace_all(text, |c: &Captures<'_>| {
            let whole = c.get(0).expect("telegram match");
            let boundary = c.name("boundary").map(|m| m.as_str());
            if !telegram_boundary_valid(boundary, c.name("csi").is_some(), whole.start(), source) {
                return whole.as_str().to_owned();
            }
            format!(
                "{}{}{}:***",
                boundary.unwrap_or(""),
                c.name("bot").map_or("", |m| m.as_str()),
                &c["id"]
            )
        })
        .into_owned()
}

fn redact_zhipu(text: &str, mask: &Masker) -> String {
    let bytes = text.as_bytes();
    ZHIPU
        .replace_all(text, |c: &Captures<'_>| {
            let end = c.get(2).expect("token").end();
            let next = bytes.get(end).copied();
            if next.is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) {
                return c[0].to_owned();
            }
            format!("{}{}", &c[1], mask(&c[2]))
        })
        .into_owned()
}

fn is_discord_snowflake_head(head: &str) -> bool {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut bits = 0u32;
    let mut count = 0u32;
    let mut decoded = Vec::new();
    for byte in head.bytes() {
        let Some(value) = ALPHABET.iter().position(|b| *b == byte) else {
            return false;
        };
        bits = (bits << 6) | value as u32;
        count += 6;
        if count >= 8 {
            count -= 8;
            decoded.push(((bits >> count) & 0xff) as u8);
        }
    }
    decoded.iter().all(u8::is_ascii_digit) && (17..=20).contains(&decoded.len())
}

fn redact_discord(text: &str, mask: &Masker) -> String {
    let bytes = text.as_bytes();
    DISCORD
        .replace_all(text, |c: &Captures<'_>| {
            let whole = c.get(0).expect("match");
            let token = whole.as_str();
            let left_ok = whole.start() == 0
                || !(bytes[whole.start() - 1].is_ascii_alphanumeric()
                    || matches!(bytes[whole.start() - 1], b'_' | b'.' | b'-'));
            let valid = if token.starts_with("mfa.") {
                left_ok
            } else {
                is_discord_snowflake_head(token.split('.').next().unwrap_or_default())
            };
            if valid { mask(token) } else { token.to_owned() }
        })
        .into_owned()
}

static DB_URL_QUERY: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)(?:postgres(?:ql)?|mysql|mariadb|mongodb|rediss?|amqps?)(?:\+[a-z0-9]+)?://[^\s?#]*\?[^\s#"<>]+"#,
    )
});
static QUERY_PW_KEY: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)[?&;](?:(?:ssl)?password|passwd|pwd)="));
static SIBLING_KEY: LazyLock<Regex> = LazyLock::new(|| re(r"^;[A-Za-z_][A-Za-z0-9_.-]*="));

fn is_template_value(value: &str) -> bool {
    value.starts_with('{') || value.starts_with("${") || is_placeholder(value)
}

/// Upstream `_mask_query_params`.
fn mask_query_params(query: &str) -> String {
    let is_end = |c: char, stop_semicolon: bool| {
        c.is_whitespace()
            || matches!(c, '#' | '"' | '\'' | '<' | '>')
            || (stop_semicolon && matches!(c, ';' | '&'))
            || c == '&'
    };
    let mut out = String::new();
    let mut pos = 0;
    while let Some(key) = QUERY_PW_KEY.find_at(query, pos) {
        let value_start = key.end();
        let head_len = query[value_start..]
            .find(|c: char| matches!(c, ';' | '&') || is_end(c, false))
            .unwrap_or(query.len() - value_start);
        let head_end = value_start + head_len;
        let head = &query[value_start..head_end];
        out.push_str(&query[pos..value_start]);
        if is_template_value(head) && SIBLING_KEY.is_match(&query[head_end..]) {
            out.push_str(head);
            pos = head_end;
            continue;
        }
        let rest_len = query[head_end..]
            .find(|c: char| c == '&' || is_end(c, false))
            .unwrap_or(query.len() - head_end);
        let end = head_end + rest_len;
        if end == head_end && is_template_value(head) {
            out.push_str(head);
        } else if end > value_start {
            out.push_str("***");
        }
        pos = end;
    }
    out.push_str(&query[pos..]);
    out
}

fn redact_db_url_query_passwords(text: &str) -> String {
    DB_URL_QUERY
        .replace_all(text, |c: &Captures<'_>| mask_query_params(&c[0]))
        .into_owned()
}

static WEBHOOK_URLS: LazyLock<Vec<(Regex, bool)>> = LazyLock::new(|| {
    let host_end = r"\.?(?::\d+)?/";
    vec![
        (
            re(&format!(
                r"(?i)(https?://hooks\.slack(?:-gov)?\.com{host_end}workflows/[A-Z0-9]+/[A-Z0-9]+/\d+/)([A-Za-z0-9]{{8,}})"
            )),
            false,
        ),
        // `(?!\d+/)`: an all-digit segment followed by `/` is a public id, checked by the caller
        (
            re(&format!(
                r"(?i)(https?://hooks\.slack(?:-gov)?\.com{host_end}(?:services|workflows|triggers)/[A-Z0-9]+/[A-Z0-9]+/)([A-Za-z0-9]{{8,}})"
            )),
            true,
        ),
        (
            re(&format!(
                r"(?i)(https?://(?:canary\.|ptb\.|www\.)?discord(?:app)?\.com{host_end}api/(?:v\d+/)?webhooks/\d+/)([\w-]{{8,}})"
            )),
            false,
        ),
        (
            re(&format!(
                r"(?i)(https?://[A-Za-z0-9.-]*\.?(?:webhook\.office\.com{host_end}webhookb2|outlook\.office\.com{host_end}webhook)/)([\w@/%+=-]{{8,}})"
            )),
            false,
        ),
        (
            re(&format!(
                r#"(?i)(https?://[A-Za-z0-9.-]+\.(?:logic\.azure\.com|api\.powerplatform\.com){host_end}(?:[^\s?#"'<>/]{{1,128}}/){{0,8}}workflows/[^\s?#"'<>]{{1,512}}?\?(?:[^\s#"'<>]{{0,1024}}?&)?sig=)([A-Za-z0-9_%-]{{8,}})"#
            )),
            false,
        ),
    ]
});
static BARE_TOKEN_URL: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?i)((?:https?|wss?|git|ssh|ftp|ftps|sftp)://)([^\s:@/"]{8,})(@[^\s]+)"#)
});

/// Upstream `_redact_url_credentials`: DB connection-string passwords, DB URL query passwords,
/// incoming-webhook secrets, bare-token and `user:pass` URL userinfo.
fn redact_url_credentials(text: &str, code_file: bool, file_read: bool) -> String {
    let mut text = DB_CONNSTR
        .replace_all(text, |c: &Captures<'_>| {
            // code_file: a pure `{...}` password is an f-string template reference
            // (`f"postgresql://{user}:{pass}@{host}"`), not a literal credential.
            let password = &c[2];
            if code_file && password.starts_with('{') && password.ends_with('}') {
                return c[0].to_owned();
            }
            // Password-only docs URLs (`redis://:<password>@`) keep their placeholder.
            if c[1].ends_with("://:") && DSN_PLACEHOLDER.is_match(password) {
                c[0].to_owned()
            } else {
                format!("{}***{}", &c[1], &c[3])
            }
        })
        .into_owned();
    text = redact_db_url_query_passwords(&text);
    for (pattern, skip_numeric_id) in WEBHOOK_URLS.iter() {
        let haystack = text.clone();
        text = pattern
            .replace_all(&haystack, |c: &Captures<'_>| {
                let secret = c.get(2).expect("secret");
                if *skip_numeric_id {
                    let rest = &haystack[secret.start()..];
                    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
                    if digits == secret.as_str().len() && rest[digits..].starts_with('/') {
                        return c[0].to_owned();
                    }
                }
                let masked = if file_read {
                    super::provider_tokens::nonreusable(secret.as_str())
                } else {
                    mask_token(secret.as_str())
                };
                format!("{}{}", &c[1], masked)
            })
            .into_owned();
    }
    text = BARE_TOKEN_URL
        .replace_all(&text, |c: &Captures<'_>| {
            format!("{}{}{}", &c[1], mask_token(&c[2]), &c[3])
        })
        .into_owned();
    USERINFO
        .replace_all(&text, |c: &Captures<'_>| match c[2].split_once(':') {
            Some((user, password)) if !password.is_empty() && !is_placeholder(password) => {
                format!("{}{user}:***@", &c[1])
            }
            _ => c[0].to_owned(),
        })
        .into_owned()
}

// ---- secret-file YAML / credential-store passes ----

const YAML_CFG_NAMES: &str = r"(?:api[ _.\-]?key|token|secret|passwd|password|credential|client[ _.\-]?key[ _.\-]?data|(?:private|signing|encryption|master|hmac)[ _.\-]?key)";
static YAML_ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        concat!(
            r"(?im)^([ \t]*(?:[0-9]+(?:[|:\-]|\t)[ \t]*)?",
            r"[A-Za-z0-9_.\-]*{names}[A-Za-z0-9_.\-]*+)",
            r"(:[ \t]+)",
            r#"("(?:\\.|[^"\\\r\n])*"|'(?:''|[^'\r\n])*'|['"][^\r\n]*|[^\s&]+)"#,
        ),
        names = YAML_CFG_NAMES,
    ))
});

fn placeholder_scalar(value: &str) -> bool {
    let inner = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
        })
        .unwrap_or(value);
    DSN_PLACEHOLDER.is_match(inner)
        || (inner.starts_with("{{") && inner.ends_with("}}"))
        || (inner.starts_with("${") && inner.ends_with('}'))
}

fn redact_yaml_assignments(text: &str, mask: &Masker) -> String {
    let source = text;
    YAML_ASSIGN
        .replace_all(text, |c: &Captures<'_>| {
            let key = &c[1];
            let separator = &c[2];
            let raw = &c[3];
            let quote = raw.chars().next().filter(|quote| {
                matches!(quote, '"' | '\'') && raw.len() >= 2 && raw.ends_with(*quote)
            });
            let inner = match quote {
                Some(quote) => &raw[quote.len_utf8()..raw.len() - quote.len_utf8()],
                None => raw,
            };
            if quote.is_some() && inner.is_empty() {
                return c[0].to_owned();
            }
            if quote.is_none() {
                // A bare template/placeholder value can contain spaces (`{{ secrets.KEY }}`,
                // `$(cat key.txt)`, `<your key>`), which the scalar match stopped at. Judge the
                // whole rest of the scalar line before masking.
                let value_start = c.get(3).map_or(0, |m| m.start());
                let eol = source[value_start..]
                    .find('\n')
                    .map_or(source.len(), |offset| value_start + offset);
                let rest = source[value_start..eol].trim_end_matches(['\r', ' ', '\t']);
                if (rest.starts_with("{{") && rest.ends_with("}}"))
                    || is_reference_value(rest)
                    || placeholder_scalar(rest)
                {
                    return c[0].to_owned();
                }
            }
            if placeholder_scalar(raw) || !should_redact(key, inner, true) {
                return c[0].to_owned();
            }
            match quote {
                Some(quote) => format!("{key}{separator}{quote}{}{quote}", mask(inner)),
                None => format!("{key}{separator}{}", mask(inner)),
            }
        })
        .into_owned()
}

static NPM_AUTH: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?m)(:_(?:authToken|auth|password)[ \t]*=[ \t]*)(\S(?:[^\r\n]*\S)?)"));
static NPM_REFERENCE: LazyLock<Regex> = LazyLock::new(|| re(r##"^"?\$\{\w+\??\}"?[ \t\r]*$"##));
static INI_ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?im)^([ \t]*(?:[0-9]+(?:[|:\-]|\t)[ \t]*)?[A-Za-z0-9_.\-]*(?:api[ _.\-]?key|token|secret|passwd|password|credential|auth)[A-Za-z0-9_.\-]*+)[ \t]*[=:][ \t]*(\S(?:[^\r\n]*\S)?)",
    )
});
static PGPASS_LINE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?m)^([ \t]*(?:[0-9]+(?:[|:\-]|\t)[ \t]*)?(?:[^:\s=#{}"]*:){2}(?:[^:\s]*:){2})(\S[^\r\n]*)"#,
    )
});
static NETRC_LINE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?m)^([ \t]*(?:[0-9]+(?:[|:\-]|\t)[ \t]*)?)((?:machine|default|login|account|port|password)\b[^\r\n]*)",
    )
});

fn redact_netrc_line(prefix: &str, body: &str, mask: &Masker) -> String {
    let mut out = String::new();
    let mut position = 0usize;
    let mut keyword: Option<String> = None;
    let mut previous: Option<String> = None;
    for token in Regex::new(r#""(?:\\.|[^"\\\r\n])*"?|(?:\\.|\S)+"#)
        .expect("netrc token")
        .find_iter(body)
    {
        let value = token.as_str();
        let secret = keyword.as_deref() == Some("password")
            || (previous.as_deref() == Some("password")
                && !matches!(
                    value,
                    "machine" | "default" | "login" | "account" | "port" | "password"
                ));
        let bare = value.trim_start_matches(['=', ':']);
        if secret && !bare.is_empty() && bare != "***" && !bare.starts_with("«redacted") {
            out.push_str(&body[position..token.start()]);
            out.push_str(&mask(value));
            position = token.end();
        }
        keyword = if keyword.is_none()
            && matches!(value, "machine" | "login" | "password" | "account" | "port")
        {
            Some(value.to_owned())
        } else {
            None
        };
        previous = Some(value.to_owned());
    }
    format!("{prefix}{out}{}", &body[position..])
}

/// Whether an INI `[section]` header precedes the byte offset (AWS `credential_process` exemption).
fn has_ini_section_before(text: &str, offset: usize) -> bool {
    let prefix = &text[..offset];
    let Some(line) = prefix.lines().rev().find(|line| !line.trim().is_empty()) else {
        return false;
    };
    let trimmed = line.trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return false;
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    inner
        .chars()
        .next()
        .is_some_and(|ch| !ch.is_whitespace() && ch != '[' && ch != ']')
        && !inner.chars().any(|ch| ch == '[' || ch == ']' || ch == '\r')
}

fn redact_credential_store(text: &str, mask: &Masker) -> String {
    let mut text = INI_ASSIGN
        .replace_all(text, |c: &Captures<'_>| {
            let whole = c.get(0).expect("match").as_str();
            let key = &c[1];
            let value = &c[2];
            if value.starts_with("«redacted") || value == "***" {
                return whole.to_owned();
            }
            let bare_key = local_key(key);
            if bare_key.eq_ignore_ascii_case("credential_process")
                && has_ini_section_before(text, c.get(0).expect("match").start())
            {
                return whole.to_owned();
            }
            if !should_redact(bare_key, value, true) {
                return whole.to_owned();
            }
            let separator = &whole[key.len()..whole.len() - value.len()];
            format!("{key}{separator}{}", mask(value))
        })
        .into_owned();
    text = NPM_AUTH
        .replace_all(&text, |c: &Captures<'_>| {
            let value = &c[2];
            if NPM_REFERENCE.is_match(value) || value.starts_with("«redacted") || value == "***" {
                return c[0].to_owned();
            }
            format!("{}{}", &c[1], mask(value))
        })
        .into_owned();
    text = PGPASS_LINE
        .replace_all(&text, |c: &Captures<'_>| {
            let value = &c[2];
            if value.starts_with("«redacted") || value == "***" {
                return c[0].to_owned();
            }
            format!("{}{}", &c[1], mask(value))
        })
        .into_owned();
    NETRC_LINE
        .replace_all(&text, |c: &Captures<'_>| {
            redact_netrc_line(&c[1], &c[2], mask)
        })
        .into_owned()
}

fn local_key(key: &str) -> &str {
    let trimmed = key.trim_start();
    if let Some(index) = trimmed.find(['|', ':', '-', '\t']) {
        // Keep only a leading line-number gutter, not an actual key colon.
        let prefix = &trimmed[..index];
        if !prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_digit()) {
            return trimmed[index + 1..].trim_start();
        }
    }
    trimmed
}

// ---- Azure connection-string keys (`redact_connstr.py`) ----

static AZURE_GATE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?:AccountKey|SharedAccessKey|SharedAccessSignature)"));
static AZURE_KEY: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(AccountKey|SharedAccessKey|SharedAccessSignature)([ \t]*=[ \t]*)"));

fn azure_allowed_boundary(previous: Option<char>) -> bool {
    match previous {
        None => true,
        Some(ch) => matches!(ch, ';' | ',' | '?' | '&' | '\'' | '"') || ch.is_whitespace(),
    }
}

fn sas_value_end(source: &str, start: usize) -> usize {
    let mut cursor = start;
    let bytes = source.as_bytes();
    while cursor < source.len() {
        let mut segment_end = cursor;
        while segment_end < source.len() {
            let ch = source[segment_end..].chars().next().expect("char boundary");
            if ch == '&'
                || ch == ';'
                || ch == ')'
                || ch == ','
                || ch == '`'
                || ch == '|'
                || ch == '\''
                || ch == '"'
                || ch.is_whitespace()
            {
                break;
            }
            segment_end += ch.len_utf8();
        }
        let segment = &source[cursor..segment_end];
        if segment.to_ascii_lowercase().starts_with("sig=") {
            return segment_end;
        }
        if segment_end < source.len() && bytes[segment_end] == b'&' {
            cursor = segment_end + 1;
            continue;
        }
        return segment_end;
    }
    start
}

fn account_key_value_end(source: &str, start: usize) -> usize {
    let mut cursor = start;
    while cursor < source.len() {
        let ch = source[cursor..].chars().next().expect("char boundary");
        if ch.is_whitespace() || matches!(ch, ';' | '\'' | '"' | '&') {
            break;
        }
        cursor += ch.len_utf8();
    }
    cursor
}

fn looks_like_spaced_azure_value(source: &str, value_start: usize, value_end: usize) -> bool {
    let value = &source[value_start..value_end];
    let data = value.trim_end_matches('=');
    value.len() - data.len() <= 2
        && data.len() >= 16
        && data
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '+' || ch == '/')
        && data.chars().any(|ch| ch.is_ascii_digit())
        && source[value_end..]
            .chars()
            .next()
            .is_none_or(|ch| !(ch.is_alphanumeric() || matches!(ch, '_' | '.' | '(')))
}

/// Upstream `_CONNSTR_SECRET_KEY_RE`: Azure `AccountKey=` / `SharedAccessKey=` /
/// `SharedAccessSignature=` values. Spaced `AccountKey = ...` only counts when the value is a
/// 16+ char base64 run carrying a digit, so source identifiers such as
/// `this.accountKey = settings.StorageAccountKey` stay byte-identical.
fn redact_azure_connection_keys(text: &str, mask: &Masker) -> String {
    if !AZURE_GATE.is_match(text) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut position = 0usize;
    for captures in AZURE_KEY.captures_iter(text) {
        let whole = captures.get(0).expect("azure key match");
        if whole.start() < position {
            continue;
        }
        let key = &captures[1];
        let separator = &captures[2];
        let previous = text[..whole.start()].chars().next_back();
        if !azure_allowed_boundary(previous) {
            continue;
        }
        let value_start = whole.end();
        let sas = key.eq_ignore_ascii_case("SharedAccessSignature");
        let value_end = if sas {
            sas_value_end(text, value_start)
        } else {
            account_key_value_end(text, value_start)
        };
        if value_end <= value_start {
            continue;
        }
        let spaced = separator.chars().any(|ch| ch == ' ' || ch == '\t');
        if spaced && !looks_like_spaced_azure_value(text, value_start, value_end) {
            continue;
        }
        let value = &text[value_start..value_end];
        out.push_str(&text[position..value_start]);
        out.push_str(&mask(value));
        position = value_end;
    }
    if position == 0 {
        return text.to_owned();
    }
    out.push_str(&text[position..]);
    out
}

// ---- cookie / labelled-field / dotted-config assignment passes ----

static COOKIE_ASSIGN_KEY: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)((?:[A-Za-z0-9]+_)*cookie)[ \t]*=[ \t]*"));

fn cookie_value_is_credential(value: &str, qualified: bool) -> bool {
    if value.starts_with("«redacted") {
        return false;
    }
    let key = if qualified { "session_token" } else { "cookie" };
    (value.contains('=') && !value.starts_with('$')) || should_redact(key, value, false)
}

fn redact_cookie_assignments(text: &str, mask: &Masker) -> String {
    if !text.to_ascii_lowercase().contains("cookie") {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut position = 0usize;
    for captures in COOKIE_ASSIGN_KEY.captures_iter(text) {
        let whole = captures.get(0).expect("cookie key match");
        if whole.start() < position {
            continue;
        }
        let previous = text[..whole.start()].chars().next_back();
        if previous.is_some_and(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '?' | '&')) {
            continue;
        }
        let key = &captures[1];
        let value_start = whole.end();
        if text[value_start..].starts_with('=') {
            continue;
        }
        let qualified = key.contains('_');
        let coerced = text[value_start..].chars().next();
        let Some(first) = coerced else {
            continue;
        };
        if first == '=' || first == '\n' || first == '\r' {
            continue;
        }
        let (value, replacement_end, quote) = if first == '\'' || first == '"' {
            let mut cursor = value_start + first.len_utf8();
            let mut closed = None;
            while cursor < text.len() {
                let ch = text[cursor..].chars().next().expect("char boundary");
                if ch == '\\' {
                    cursor += 1;
                    if cursor < text.len() {
                        cursor += text[cursor..]
                            .chars()
                            .next()
                            .expect("char boundary")
                            .len_utf8();
                    }
                    continue;
                }
                if ch == first {
                    closed = Some(cursor);
                    break;
                }
                cursor += ch.len_utf8();
            }
            let Some(close) = closed else {
                continue;
            };
            let mut end = close + first.len_utf8();
            let next = text[end..].chars().next();
            let joined = next.is_some_and(|ch| {
                !ch.is_whitespace()
                    && !matches!(
                        ch,
                        ';' | ',' | '&' | '|' | '<' | '>' | '(' | ')' | '\n' | '\r'
                    )
            });
            if joined {
                let mut tail = end;
                while tail < text.len() {
                    let ch = text[tail..].chars().next().expect("char boundary");
                    if ch.is_whitespace()
                        || matches!(ch, ';' | ',' | '&' | '|' | '<' | '>' | '(' | ')')
                    {
                        break;
                    }
                    tail += ch.len_utf8();
                }
                end = tail;
                (text[value_start..end].to_owned(), end, String::new())
            } else {
                let inner_start = value_start + first.len_utf8();
                (text[inner_start..close].to_owned(), end, first.to_string())
            }
        } else {
            let mut end = value_start;
            while end < text.len() {
                let ch = text[end..].chars().next().expect("char boundary");
                if ch.is_whitespace()
                    || matches!(
                        ch,
                        ';' | ',' | '&' | '|' | '<' | '>' | '(' | ')' | '\\' | '`'
                    )
                    || matches!(ch, '\'' | '"')
                {
                    break;
                }
                end += ch.len_utf8();
            }
            if end == value_start {
                continue;
            }
            (text[value_start..end].to_owned(), end, String::new())
        };
        if !cookie_value_is_credential(&value, qualified) {
            continue;
        }
        let masked = if quote.is_empty() && value.starts_with('\'') {
            // Joined shell word: mask the whole word without inventing quotes.
            mask(&value)
        } else {
            format!("{quote}{}{quote}", mask(&value))
        };
        out.push_str(&text[position..value_start]);
        out.push_str(&masked);
        position = replacement_end;
    }
    if position == 0 {
        return text.to_owned();
    }
    out.push_str(&text[position..]);
    out
}

static LABELLED_FIELD: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        concat!(
            r"(?im)^([ \t]{{0,64}}(?:[0-9]+(?:[|:\-]|\t)[ \t]*)?(?:db[ \t]{{1,8}})?field[ \t]{{1,8}}",
            r"[A-Za-z0-9_.\-]{{0,64}}{names}[A-Za-z0-9_.\-]{{0,64}})",
            r"(:[ \t]{{0,16}}(?:[A-Za-z][A-Za-z0-9_\[\],.]{{0,63}}[ \t]{{0,16}}=[ \t]{{0,16}})?)",
            r#"("(?:\\[^\r\n]|[^"\\\r\n])*"|'(?:''|[^'\r\n])*'|['"][^\r\n]*|<[^<>\r\n]{{1,128}}>|\$\{{[^}}\r\n]{{1,128}}\}}|[^\s&]+)"#,
        ),
        names = YAML_CFG_NAMES,
    ))
});

/// Script output for 1Password-style labelled dumps (`field password: CONCEALED = "v"`):
/// script output is not source code, so this pass is not gated on code_file.
fn redact_labelled_fields(text: &str, mask: &Masker) -> String {
    if !text.contains(':') || !text.to_ascii_lowercase().contains("field") {
        return text.to_owned();
    }
    LABELLED_FIELD
        .replace_all(text, |c: &Captures<'_>| {
            let key = &c[1];
            let separator = &c[2];
            let raw = &c[3];
            let quote = raw.chars().next().filter(|quote| {
                matches!(quote, '"' | '\'') && raw.len() >= 2 && raw.ends_with(*quote)
            });
            let inner = match quote {
                Some(quote) => &raw[quote.len_utf8()..raw.len() - quote.len_utf8()],
                None => raw,
            };
            if inner.is_empty()
                || placeholder_scalar(raw)
                || (inner.starts_with("{{") && inner.ends_with("}}"))
                || DSN_PLACEHOLDER.is_match(inner)
            {
                return c[0].to_owned();
            }
            if !has_secret_keyword(key) {
                return c[0].to_owned();
            }
            let policy_key = if separator.contains('=') && !password_key(key) {
                "api_token"
            } else {
                key
            };
            if !should_redact(policy_key, inner, true) {
                return c[0].to_owned();
            }
            match quote {
                Some(quote) => format!("{key}{separator}{quote}{}{quote}", mask(inner)),
                None => format!("{key}{separator}{}", mask(inner)),
            }
        })
        .into_owned()
}

static DOTTED_ASSIGN: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?P<key>[A-Za-z0-9_.\-]+\.[A-Za-z0-9_.\-]+)=(?P<value>[^\s&]+)"));
static ANCHORED_ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?m)^(?P<lead>[ \t]*(?:[0-9]+(?:[|:\-]|\t)[ \t]*)?(?:export[ \t]+)?)(?P<key>[A-Za-z0-9_\-]+)=(?P<value>[^\s&]+)",
    )
});

fn split_assignment_value(raw: &str) -> (String, String) {
    let mut chars = raw.chars();
    if let Some(first) = chars.next()
        && matches!(first, '"' | '\'')
        && raw.len() > first.len_utf8()
        && raw.ends_with(first)
    {
        return (
            first.to_string(),
            raw[first.len_utf8()..raw.len() - first.len_utf8()].to_owned(),
        );
    }
    (String::new(), raw.to_owned())
}

fn redact_assignments_with_key(text: &str, regex: &Regex, mask: &Masker, dotted: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut position = 0usize;
    for captures in regex.captures_iter(text) {
        let whole = captures.get(0).expect("assignment match");
        if whole.start() < position {
            continue;
        }
        let key_match = captures.name("key");
        let key = if dotted {
            key_match.map_or("", |m| m.as_str())
        } else {
            captures.name("key").map_or("", |m| m.as_str())
        };
        if dotted
            && whole.start() > 0
            && text[..whole.start()]
                .chars()
                .next_back()
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
        {
            continue;
        }
        if !key_names_secret(key, dotted) {
            continue;
        }
        if key.eq_ignore_ascii_case("credential_process")
            && has_ini_section_before(text, whole.start())
        {
            continue;
        }
        let raw = captures.name("value").map_or("", |m| m.as_str());
        let (quote, inner) = split_assignment_value(raw);
        if inner.is_empty() || !should_redact(key, &inner, true) {
            continue;
        }
        let replacement = if dotted {
            format!("{key}={quote}{}{quote}", mask(&inner))
        } else {
            let lead = captures.name("lead").map_or("", |m| m.as_str());
            format!("{lead}{key}={quote}{}{quote}", mask(&inner))
        };
        out.push_str(&text[position..whole.start()]);
        out.push_str(&replacement);
        position = whole.end();
    }
    if position == 0 {
        return text.to_owned();
    }
    out.push_str(&text[position..]);
    out
}

fn redact_dotted_assignments(text: &str, mask: &Masker) -> String {
    let mut text = redact_assignments_with_key(text, &DOTTED_ASSIGN, mask, true);
    text = redact_assignments_with_key(&text, &ANCHORED_ASSIGN, mask, false);
    text
}

// ---- JSON / escaped-JSON / header-JSON assignment passes ----

const JSON_KEY_NAMES: &str = concat!(
    r"(?:api_?key|apikey|token|secret|password|pgpassword|mysql_pwd|sshpass|",
    r"access_token|refresh_token|auth_token|bearer|secret_value|raw_secret|",
    r"secret_input|key_material|client[_.\-]?key[_.\-]?data|authorization|",
    r"private_?key|access_?key|credentials?|",
    r"[\w.\-]*(?:secret|private|signing|encryption|encrypt|master|hmac|symmetric|access)[_.\-]?(?:key|Key|KEY))"
);

static JSON_FIELD_V2: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)("(?:{JSON_KEY_NAMES})"\s*:\s*")(?P<value>(?:\\[^\r\n]|[^"\\\r\n])+)""#
    ))
});
static JSON_FIELD_ESCAPED: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)(?P<open>\\+)"(?P<key>(?:{JSON_KEY_NAMES}))(?P<key_close>\\+)"(?P<sep>\s*:\s*)(?P<vopen>\\+)"(?P<value>[^"\\]+)(?P<vclose>\\+)""#
    ))
});
static JSON_ANY_FIELD: LazyLock<Regex> = LazyLock::new(|| {
    re(r#""(?P<key>[A-Za-z0-9_.\-]{1,128})"\s*:\s*"(?P<value>(?:[^"\\\n]|\\.)+)""#)
});
static JSON_ANY_FIELD_ESCAPED: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?P<open>\\+)"(?P<key>[A-Za-z0-9_.\-]{1,128})(?P<key_close>\\+)"(?P<sep>\s*:\s*)(?P<vopen>\\+)"(?P<value>[^"\\\n]+)(?P<vclose>\\+)""#,
    )
});
static JSON_VALUE_SUFFIX: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)[_.\-]?(?:value)$"));
static SECRET_HEADER_JSON: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)("(?:x-api-key|x-goog-api-key|api-key|apikey|x-api-token|x-auth-token|x-access-token)"\s*:\s*")((?:\\[^\r\n]|[^"\\\r\n])+)(")"#,
    )
});
static COOKIE_HEADER_JSON: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)("(?:Set-)?Cookie"\s*:\s*")((?:\\[^\r\n]|[^"\\\r\n])*)(")"#));

fn mask_json_string_value(raw: &str, mask: &Masker) -> String {
    match serde_json::from_str::<String>(&format!("\"{raw}\"")) {
        Ok(decoded) => {
            let masked = mask(&decoded);
            serde_json::to_string(&masked)
                .ok()
                .and_then(|encoded| {
                    encoded
                        .strip_prefix('"')
                        .and_then(|e| e.strip_suffix('"'))
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| mask(raw))
        }
        Err(_) => mask(raw),
    }
}

fn json_field_secret(key: &str, value: &str) -> bool {
    should_redact(key, value, false)
}

fn json_affixed_key_secret(key: &str, value: &str) -> bool {
    if JSON_KEY_NAMES_FULL.is_match(key) {
        return false;
    }
    if placeholder_scalar(value) || DSN_PLACEHOLDER.is_match(value) || is_placeholder(value) {
        return false;
    }
    let stripped = JSON_VALUE_SUFFIX.replace(key, "");
    if !is_secret_field_name(&stripped) {
        return false;
    }
    should_redact(key, value, true)
}

fn redact_json_assignments(text: &str, mask: &Masker) -> String {
    let mut text = JSON_FIELD_V2
        .replace_all(text, |c: &Captures<'_>| {
            let prefix = &c[1];
            let key = prefix
                .trim_start_matches('"')
                .split('"')
                .next()
                .unwrap_or("");
            let value = &c[2];
            if json_field_secret(key, value) {
                format!("{prefix}{}\"", mask_json_string_value(value, mask))
            } else {
                c[0].to_owned()
            }
        })
        .into_owned();
    text = JSON_FIELD_ESCAPED
        .replace_all(&text, |c: &Captures<'_>| {
            let open = &c["open"];
            if open.len() != c["key_close"].len()
                || open.len() != c["vopen"].len()
                || open.len() != c["vclose"].len()
            {
                return c[0].to_owned();
            }
            let key = &c["key"];
            let value = &c["value"];
            if !json_field_secret(key, value) {
                return c[0].to_owned();
            }
            format!(
                "{open}\"{key}{key_close}\"{sep}{vopen}\"{masked}{vclose}\"",
                open = open,
                key = key,
                key_close = &c["key_close"],
                sep = &c["sep"],
                vopen = &c["vopen"],
                masked = mask(value),
                vclose = &c["vclose"],
            )
        })
        .into_owned();
    text = JSON_ANY_FIELD
        .replace_all(&text, |c: &Captures<'_>| {
            let key = &c["key"];
            let value = &c["value"];
            if !json_affixed_key_secret(key, value) {
                return c[0].to_owned();
            }
            let whole = c.get(0).expect("json field");
            let value_start = c.name("value").expect("value").start() - whole.start();
            let prefix = &whole.as_str()[..value_start];
            format!("{prefix}{}\"", mask_json_string_value(value, mask))
        })
        .into_owned();
    JSON_ANY_FIELD_ESCAPED
        .replace_all(&text, |c: &Captures<'_>| {
            let open = &c["open"];
            if open.len() != c["key_close"].len()
                || open.len() != c["vopen"].len()
                || open.len() != c["vclose"].len()
            {
                return c[0].to_owned();
            }
            let key = &c["key"];
            let value = &c["value"];
            if !json_affixed_key_secret(key, value) {
                return c[0].to_owned();
            }
            format!(
                "{open}\"{key}{key_close}\"{sep}{vopen}\"{masked}{vclose}\"",
                open = open,
                key = key,
                key_close = &c["key_close"],
                sep = &c["sep"],
                vopen = &c["vopen"],
                masked = mask(value),
                vclose = &c["vclose"],
            )
        })
        .into_owned()
}

fn redact_header_json_assignments(text: &str, mask: &Masker) -> String {
    let mut text = SECRET_HEADER_JSON
        .replace_all(text, |c: &Captures<'_>| {
            let value = &c[2];
            if is_marker(value)
                || value.starts_with("«redacted")
                || ENV_LOOKUP.is_match(value)
                || is_reference_value(value)
                || DSN_PLACEHOLDER.is_match(value)
            {
                c[0].to_owned()
            } else {
                format!("{}{}\"", &c[1], mask_json_string_value(value, mask))
            }
        })
        .into_owned();
    text = COOKIE_HEADER_JSON
        .replace_all(&text, |c: &Captures<'_>| {
            let value = &c[2];
            if cookie_value_is_credential(value, false) {
                format!("{}{}\"", &c[1], mask_json_string_value(value, mask))
            } else {
                c[0].to_owned()
            }
        })
        .into_owned();
    text
}

fn redact_assignments(text: &str, mask: &Masker) -> String {
    let mut text = text.to_owned();
    if text.contains('=') {
        text = redact_cookie_assignments(&text, mask);
        if !text.contains("://") {
            text = redact_spaced_cfg_assignments(&text, mask);
        }
        text = ENV_UPPER
            .replace_all(&text, |c: &Captures<'_>| assignment(c, true, mask))
            .into_owned();
        if !text.contains("://") {
            text = ENV_LOWER
                .replace_all(&text, |c: &Captures<'_>| assignment(c, true, mask))
                .into_owned();
            text = redact_dotted_assignments(&text, mask);
            text = redact_spaced_cfg_assignments(&text, mask);
        }
    }
    if text.contains(':') && text.contains('"') {
        text = redact_header_json_assignments(&text, mask);
        text = redact_json_assignments(&text, mask);
    }
    if text.contains(':') && text.contains('\'') {
        text = redact_python_repr_fields(&text);
    }
    if text.contains(':') && !text.contains("://") {
        text = redact_yaml_assignments(&text, mask);
    }
    text
}

// ---- Webapp sign-in link and Signal/E.164 phone passes ----

static WEBAPP_LINK_CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
    re(r"((?:hermes-session=|/webapp/launch#(?:[^\s#]*?&)?ticket=))([A-Za-z0-9_-]{20,})")
});
static SIGNAL_PHONE: LazyLock<Regex> = LazyLock::new(|| re(r"(\+[1-9][0-9]{6,14})"));

fn redact_webapp_links(text: &str) -> String {
    if !text.contains("hermes-session=") && !text.contains("/webapp/launch#") {
        return text.to_owned();
    }
    let source = text;
    WEBAPP_LINK_CREDENTIAL
        .replace_all(text, |c: &Captures<'_>| {
            let whole = c.get(0).expect("webapp link");
            let prefix = c.get(1).expect("prefix").as_str();
            if prefix == "hermes-session="
                && whole.start() > 0
                && let Some(previous) = source[..whole.start()].chars().next_back()
                && (previous.is_ascii_alphanumeric() || matches!(previous, '_' | '-'))
            {
                return whole.as_str().to_owned();
            }
            format!("{prefix}***")
        })
        .into_owned()
}

fn redact_phone_number(phone: &str) -> String {
    let chars: Vec<char> = phone.chars().collect();
    let keep = if chars.len() <= 8 { 2 } else { 4 };
    let head: String = chars.iter().take(keep).collect();
    let tail: String = chars[chars.len() - keep..].iter().collect();
    format!("{head}****{tail}")
}

fn redact_signal_phones(text: &str) -> String {
    if !text.contains('+') {
        return text.to_owned();
    }
    let source = text;
    SIGNAL_PHONE
        .replace_all(text, |c: &Captures<'_>| {
            let whole = c.get(0).expect("phone");
            if whole.start() > 0
                && let Some(previous) = source[..whole.start()].chars().next_back()
                && (previous.is_ascii_alphanumeric()
                    || previous.is_numeric()
                    || matches!(previous, '_' | '.'))
            {
                return whole.as_str().to_owned();
            }
            if let Some(next) = source[whole.end()..].chars().next()
                && (next.is_ascii_alphanumeric() || next.is_numeric())
            {
                return whole.as_str().to_owned();
            }
            redact_phone_number(whole.as_str())
        })
        .into_owned()
}

// ---- force-only NAME=user:pass ----

static BASIC_PAIR: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(^|[^A-Za-z0-9_.\-])([A-Za-z][A-Za-z0-9_.\-]{0,63})=(["']?)([A-Za-z0-9._~\-]{2,}):([^\s'"/:@]+)(["']?)"#,
    )
});
static BASIC_PAIR_NAME: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)auth|basic|cred|login|proxy|userpass|userinfo"));
static VERSION_TAG: LazyLock<Regex> = LazyLock::new(|| re(r"^[vV]?\d+(\.\d+)+"));
static WORD_TAG: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z]+(?:[.\-][a-z]+)*$"));
const HASH_ALGOS: [&str; 15] = [
    "md5",
    "sha1",
    "sha224",
    "sha256",
    "sha384",
    "sha512",
    "sha3-224",
    "sha3-256",
    "sha3-384",
    "sha3-512",
    "blake2b",
    "blake2s",
    "ripemd160",
    "crc32",
    "crc32c",
];

fn is_basic_pair_password(password: &str) -> bool {
    !(VERSION_TAG.is_match(password) || WORD_TAG.is_match(password))
        && password.chars().count() >= 8
        && password.chars().any(char::is_alphabetic)
}

fn redact_basic_pairs(text: &str) -> String {
    let bytes = text.as_bytes();
    BASIC_PAIR
        .replace_all(text, |c: &Captures<'_>| {
            let end = c.get(0).expect("match").end();
            let open = &c[3];
            let close = &c[6];
            // upstream: the closing quote repeats the opening one, and the pair ends at a delimiter
            let next = bytes.get(end).copied();
            let ends_cleanly = next.is_none_or(|b| {
                (b as char).is_whitespace() || b"; ,&|)]}\"'`".contains(&b) || b == b','
            });
            if open != close
                || !ends_cleanly
                || !BASIC_PAIR_NAME.is_match(&c[2])
                || !is_basic_pair_password(&c[5])
                || HASH_ALGOS.contains(&c[4].to_lowercase().as_str())
                || is_placeholder(&c[5])
            {
                return c[0].to_owned();
            }
            format!("{}{}={}{}:***{}", &c[1], &c[2], open, &c[4], close)
        })
        .into_owned()
}

// ---- keyword/value connection strings (redact_connstr.py) ----

static KV_PW: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?:^|[\s;\x22'])(?:password|pwd)[ \t]*=[ \t]*"));
static KV_GATE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)(?:password|pwd)\s*="));
const KV_KEYS: &str = r"host|server|data\s+source|address|addr|network\s+address|user\s*id|uid|user(?:name)?|database|dbname|hostaddr|initial\s+catalog|port";
static KV_COMPANION: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"(?i)(?:^|[\s;\x22'])(?:{KV_KEYS})[ \t]*=")));
static KV_SEMICOLON: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?i);[ \t]*(?:{KV_KEYS}|password|pwd|driver|encrypt|pooling|integrated\s+security|trusted_connection|trustservercertificate|sslmode|ssl\s+mode|timeout|connect(?:ion)?\s+timeout|application\s+name|search\s+path)[ \t]*="
    ))
});

fn closes_wrapper(line: &[char], index: usize) -> bool {
    index + 1 >= line.len() || " \t\r\n,;)]}>/.+&|".contains(line[index + 1])
}

fn kv_value_end(line: &[char], start: usize, semicolon: bool) -> usize {
    let n = line.len();
    if start >= n {
        return start;
    }
    let first = line[start];
    if semicolon {
        if first == '{' {
            let mut j = start + 1;
            while j < n {
                if line[j] == '}' {
                    if j + 1 < n && line[j + 1] == '}' {
                        j += 2;
                        continue;
                    }
                    return j + 1;
                }
                j += 1;
            }
            return n;
        }
        if first == '"' || first == '\'' {
            let mut j = start + 1;
            while j < n {
                if line[j] == first {
                    if j + 1 < n && line[j + 1] == first {
                        j += 2;
                        continue;
                    }
                    return j + 1;
                }
                j += 1;
            }
            return n;
        }
        let mut j = start;
        while j < n
            && !";\r\n".contains(line[j])
            && !(matches!(line[j], '"' | '\'') && closes_wrapper(line, j))
        {
            j += 1;
        }
        while j > start && matches!(line[j - 1], ' ' | '\t') {
            j -= 1;
        }
        return j;
    }
    if first == '"' || first == '\'' {
        let mut j = start + 1;
        while j < n {
            if line[j] == '\\' {
                j += 2;
                continue;
            }
            if line[j] == first {
                return j + 1;
            }
            j += 1;
        }
        return n;
    }
    let mut j = start;
    while j < n {
        if line[j] == '\\' {
            j += 2;
            continue;
        }
        if " \t\r\n".contains(line[j]) || (matches!(line[j], '"' | '\'') && closes_wrapper(line, j))
        {
            break;
        }
        j += 1;
    }
    j.min(n)
}

static FORMAT_SLOT_CANDIDATE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^\{\s*(?:[A-Za-z0-9_](?:[^;{}@$&#!]|![rsa])*)?\s*\}$"));

fn is_format_slot_value(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed == "{}" {
        return true;
    }
    let Some(captures) = FORMAT_SLOT_CANDIDATE.captures(trimmed) else {
        return false;
    };
    let body = captures.get(0).map_or("", |m| m.as_str());
    // Reject `!` conversions other than !r/!s/!a; the regex already allows only those.
    let inside = body.trim_matches(['{', '}']);
    let mut chars = inside.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '!' && !matches!(chars.next(), Some('r' | 's' | 'a')) {
            return false;
        }
    }
    true
}

fn redact_kv_line(line: &str, code_file: bool) -> String {
    if !KV_GATE.is_match(line) || !KV_COMPANION.is_match(line) {
        return line.to_owned();
    }
    let semicolon = KV_SEMICOLON.is_match(line);
    let chars: Vec<char> = line.chars().collect();
    // byte offset -> char index
    let char_index = |byte: usize| line[..byte].chars().count();
    let mut out = String::new();
    let mut pos = 0usize; // char index
    let mut scanned = 0usize;
    for m in KV_PW.find_iter(line) {
        let match_start = char_index(m.start());
        let match_end = char_index(m.end());
        if match_start < scanned {
            continue;
        }
        let value_start = match_end;
        let value_end = kv_value_end(&chars, value_start, semicolon);
        let value: String = chars[value_start..value_end].iter().collect();
        let eq = chars[match_start..match_end]
            .iter()
            .rposition(|c| *c == '=')
            .map_or(match_end - 1, |offset| match_start + offset);
        let spaced_after = matches!(chars[match_end - 1], ' ' | '\t');
        let spaced_before = eq > 0 && matches!(chars[eq - 1], ' ' | '\t');
        if value.is_empty() || (!semicolon && spaced_after && !spaced_before) {
            continue;
        }
        scanned = value_end;
        let first = value.chars().next().expect("non-empty");
        let last = value.chars().last().expect("non-empty");
        let bare = value.trim_matches(['"', '\'']);
        if code_file
            && (bare.starts_with('{') || bare.starts_with("${"))
            && bare.ends_with('}')
            && (!semicolon || bare.starts_with("${") || is_format_slot_value(bare))
            && !KV_PW.is_match(&value)
        {
            // Templates, not credentials: `Password={0}`, `Password=${DB_PASS}`, `{pw}`.
            continue;
        }
        let masked = if first == '{' && semicolon {
            "{***}".to_owned()
        } else if (first == '"' || first == '\'') && value.chars().count() > 1 && last == first {
            format!("{first}***{first}")
        } else {
            "***".to_owned()
        };
        out.extend(&chars[pos..value_start]);
        out.push_str(&masked);
        pos = value_end;
    }
    if out.is_empty() {
        return line.to_owned();
    }
    out.extend(&chars[pos..]);
    out
}

fn redact_kv_connection_strings(text: &str, code_file: bool) -> String {
    text.split_inclusive('\n')
        .map(|line| redact_kv_line(line, code_file))
        .collect()
}

// ---- private-key formats (PEM/partial, PGP, PuTTY, base64 PEM) ----

static PRIVATE_KEY_ARMOR: LazyLock<Regex> =
    LazyLock::new(|| re(r"-----(BEGIN|END)[A-Z ]*PRIVATE KEY-----"));
static PGP_PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?s)-----BEGIN PGP PRIVATE KEY BLOCK-----.*?-----END PGP PRIVATE KEY BLOCK-----")
});
static B64_PEM: LazyLock<Regex> = LazyLock::new(|| re(r"LS0tLS1CRUdJTi[A-Za-z0-9+/=]{60,}"));
static PUTTY_PRIVATE_LINES: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?m)(Private-Lines:[ \t]*[0-9]+[ \t]*(?P<eol>\r?\n|\\r\\n|\\n))(?:[ \t]*(?:[0-9]+(?:[|:]|\t)[ \t]*)?[A-Za-z0-9+/=]{16,}[ \t]*(?:\r?\n|\\r\\n|\\n)?)+",
    )
});
static PEM_TRAILER: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[ \t]*(?:[A-Za-z0-9+/]{1,15}={0,2}|==?)[ \t]*$"));

fn is_b64_pem_key(blob: &str) -> bool {
    // Decode enough of the base64 prefix to recognise `-----BEGIN ... PRIVATE KEY`.
    let table = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut decoded = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in blob.bytes() {
        if byte == b'=' {
            break;
        }
        let Some(value) = table(byte) else {
            return false;
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            decoded.push(((buffer >> bits) & 0xff) as u8);
            if decoded.len() >= 64 {
                break;
            }
        }
    }
    decoded.starts_with(b"-----BEGIN") && decoded.windows(11).any(|w| w == b"PRIVATE KEY")
}

fn redact_partial_private_keys(text: &str) -> String {
    let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    let mut drop = std::collections::HashSet::new();
    let body_line = |line: &str| -> bool {
        let trimmed = line.trim();
        if trimmed.len() < 16
            || !trimmed
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '='))
        {
            return false;
        }
        // A pure-hex line is a digest in docs, not key material.
        !trimmed.chars().all(|ch| ch.is_ascii_hexdigit())
    };
    for index in 0..lines.len() {
        let Some(armor) = PRIVATE_KEY_ARMOR.captures(&lines[index]) else {
            continue;
        };
        let forward = &armor[1] == "BEGIN";
        let step: i32 = if forward { 1 } else { -1 };
        let mut cursor = index as i32 + step;
        if !forward
            && cursor > 0
            && PEM_TRAILER.is_match(lines[cursor as usize].trim_end_matches('\r'))
            && body_line(lines[(cursor - 1) as usize].trim_end_matches('\r'))
        {
            drop.insert(cursor as usize);
            cursor -= 1;
        }
        while cursor >= 0
            && (cursor as usize) < lines.len()
            && !drop.contains(&(cursor as usize))
            && body_line(lines[cursor as usize].trim_end_matches('\r'))
        {
            drop.insert(cursor as usize);
            cursor += step;
        }
        if forward
            && cursor > index as i32 + 1
            && (cursor as usize) < lines.len()
            && PEM_TRAILER.is_match(lines[cursor as usize].trim_end_matches('\r'))
            && lines[cursor as usize].trim_end().ends_with('=')
        {
            drop.insert(cursor as usize);
        }
        if cursor != index as i32 + step {
            lines[index] = super::PRIVATE_KEY_MARKER.to_owned();
        }
    }
    if drop.is_empty() {
        return text.to_owned();
    }
    lines
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !drop.contains(index))
        .map(|(_, line)| line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn redact_private_keys(text: &str) -> String {
    let mut text = text.to_owned();
    if text.contains("-----BEGIN") && text.contains("-----END") {
        text = PRIVATE_KEY
            .replace_all(&text, super::PRIVATE_KEY_MARKER)
            .into_owned();
    }
    if text.contains("PRIVATE KEY-----") {
        text = redact_partial_private_keys(&text);
    }
    if text.contains("LS0tLS1CRUdJTi") {
        text = B64_PEM
            .replace_all(&text, |c: &Captures<'_>| {
                if is_b64_pem_key(c.get(0).map_or("", |m| m.as_str())) {
                    super::PRIVATE_KEY_MARKER.to_owned()
                } else {
                    c[0].to_owned()
                }
            })
            .into_owned();
    }
    if text.contains("END PGP PRIVATE KEY BLOCK") {
        text = PGP_PRIVATE_KEY
            .replace_all(&text, super::PRIVATE_KEY_MARKER)
            .into_owned();
    }
    if text.contains("Private-Lines:") {
        text = PUTTY_PRIVATE_LINES
            .replace_all(&text, |c: &Captures<'_>| {
                format!("{}{}{}", &c[1], super::PRIVATE_KEY_MARKER, &c["eol"])
            })
            .into_owned();
    }
    if text.contains("AGE-SECRET-KEY-1") {
        text = AGE_KEY
            .replace_all(&text, super::PRIVATE_KEY_MARKER)
            .into_owned();
    }
    text
}

// ---- Python mapping repr fields ----

const PYTHON_REPR_SECRET_KEYS: &[&str] = &[
    "access_token",
    "refresh_token",
    "id_token",
    "auth_token",
    "token",
    "api_key",
    "apikey",
    "client_secret",
    "secret",
    "password",
    "passwd",
    "private_key",
    "credential",
    "credentials",
    "authorization",
    "bearer",
    "secret_value",
    "raw_secret",
    "secret_input",
    "key_material",
];
const PYTHON_REPR_CREDENTIAL_SUFFIXES: &[&str] = &[
    "apikey",
    "api_key",
    "token",
    "secret",
    "password",
    "passwd",
    "credential",
    "credentials",
];
const KEY_SECRET_QUALIFIERS: &[&str] = &[
    "secret",
    "private",
    "signing",
    "encryption",
    "encrypt",
    "master",
    "hmac",
    "symmetric",
    "access",
];
static PYTHON_REPR_FIELD: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"'(?P<key>[A-Za-z_][A-Za-z0-9_]*)'(?P<sep>\s*:\s*)(?:(?P<single_prefix>[bB]?)'(?P<single_value>(?:\\.|[^'\\])+)'|(?P<double_prefix>[bB]?)"(?P<double_value>(?:\\.|[^"\\])+)")"#,
    )
});
static JSON_KEY_NAMES_FULL: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)^(?:api[ _.\-]?key|apikey|token|secret|passwd|password|credential|credentials|auth|authorization|private_?key|access_?key|client_?secret|bearer|session_?token|refresh_?token|id_?token|key_?material)$",
    )
});
static IDENTIFIER_PATH: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[A-Za-z_$][\w$]*(?:\.[A-Za-z_$][\w$]*)*$"));

fn key_name_words(key: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut previous_lower = false;
    for ch in key.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            previous_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && previous_lower && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        previous_lower = ch.is_ascii_lowercase();
        current.push(ch.to_ascii_lowercase());
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// Upstream `_is_python_repr_secret_key` / `is_secret_field_name`.
pub fn is_secret_field_name(key: &str) -> bool {
    let folded = key.to_lowercase();
    if PYTHON_REPR_SECRET_KEYS.contains(&folded.as_str()) {
        return true;
    }
    if key
        .chars()
        .filter(|ch| ch.is_alphabetic())
        .all(|ch| ch.is_uppercase())
        && !key.chars().any(|ch| ch.is_lowercase())
        && [
            "_API_KEY",
            "_TOKEN",
            "_SECRET",
            "_PASSWORD",
            "_PASSWD",
            "_CREDENTIAL",
            "_CREDENTIALS",
        ]
        .iter()
        .any(|suffix| key.ends_with(suffix))
    {
        return true;
    }
    if PYTHON_REPR_CREDENTIAL_SUFFIXES
        .iter()
        .any(|suffix| folded.ends_with(suffix))
    {
        return true;
    }
    let words = key_name_words(key);
    words.len() >= 2
        && words.last().is_some_and(|word| word == "key")
        && words[..words.len() - 1]
            .iter()
            .any(|word| KEY_SECRET_QUALIFIERS.contains(&word.as_str()))
}

fn redact_python_repr_fields(text: &str) -> String {
    PYTHON_REPR_FIELD
        .replace_all(text, |c: &Captures<'_>| {
            let key = &c["key"];
            if !is_secret_field_name(key) {
                return c[0].to_owned();
            }
            let (prefix, quote, value) = if let Some(value) = c.name("single_value") {
                (
                    c.name("single_prefix").map_or("", |m| m.as_str()),
                    '\'',
                    value.as_str(),
                )
            } else {
                (
                    c.name("double_prefix").map_or("", |m| m.as_str()),
                    '"',
                    c.name("double_value").map_or("", |m| m.as_str()),
                )
            };
            if ENV_LOOKUP.is_match(value)
                || value.contains("***")
                || value.starts_with("«redacted:")
            {
                return c[0].to_owned();
            }
            format!("'{key}'{}{prefix}{quote}***{quote}", &c["sep"])
        })
        .into_owned()
}

// ---- spaced key = value config assignments ----

fn looks_opaque_credential(value: &str) -> bool {
    let len = value.chars().count();
    if len >= 16 && value.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    if len >= 20
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./+=-".contains(c))
    {
        return true;
    }
    if len < 12 {
        return false;
    }
    let classes = [
        value.chars().any(|c| c.is_ascii_lowercase()),
        value.chars().any(|c| c.is_ascii_uppercase()),
        value.chars().any(|c| c.is_ascii_digit()),
    ];
    classes.iter().filter(|present| **present).count() >= 2
}

fn key_names_secret(name: &str, dotted: bool) -> bool {
    let lower = name.to_lowercase();
    let keyword = [
        "api key",
        "apikey",
        "api_key",
        "api.key",
        "api-key",
        "token",
        "secret",
        "passwd",
        "password",
        "credential",
        "auth",
    ];
    if !dotted {
        let seps: Vec<usize> = name
            .char_indices()
            .filter(|(_, ch)| *ch == '.' || *ch == ' ')
            .map(|(index, _)| index)
            .collect();
        if !seps.is_empty() {
            if seps.len() > 1 {
                return false;
            }
            let index = seps[0];
            let before: String = name[..index]
                .chars()
                .rev()
                .take(3)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            let after: String = name[index + 1..].chars().take(3).collect();
            if before.to_lowercase() != "api" || after.to_lowercase() != "key" {
                return false;
            }
        }
        return keyword.iter().any(|word| lower.contains(word));
    }
    let first_dot = name.find('.');
    let last_dot = name[..name.len().saturating_sub(1)].rfind('.');
    let after_first = first_dot.is_some_and(|dot| {
        dot > 0
            && keyword
                .iter()
                .any(|word| name[dot + 1..].to_lowercase().contains(word))
    });
    let before_last = last_dot.is_some_and(|dot| {
        dot > 0
            && keyword
                .iter()
                .any(|word| name[..dot].to_lowercase().contains(word))
    });
    after_first || before_last
}

fn is_code_expression(key: &str, value: &str) -> bool {
    let folded = value.to_lowercase();
    if value.contains(['(', '[', '{'])
        || value.ends_with(';')
        || matches!(
            folded.as_str(),
            "none" | "null" | "true" | "false" | "nil" | "undefined"
        )
    {
        return true;
    }
    let last_key: String = key
        .rsplit(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '-' || ch == '$'))
        .next()
        .unwrap_or(key)
        .to_lowercase();
    if folded == last_key {
        return true;
    }
    if !looks_opaque_credential(value) {
        return true;
    }
    IDENTIFIER_PATH.is_match(value)
        && (value.contains('.') || !value.chars().any(|ch| ch.is_ascii_digit()))
}

fn quoted_value_is_secret(key: &str, value: &str) -> bool {
    let name = key
        .rsplit(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '-'))
        .next()
        .unwrap_or(key)
        .replace('-', "_");
    if value.to_lowercase() == name.to_lowercase() {
        return false;
    }
    is_secret_field_name(&name)
        || (!value.chars().any(char::is_whitespace) && looks_opaque_credential(value))
}

fn redact_spaced_cfg_assignments(text: &str, mask: &Masker) -> String {
    if !text.contains(" =")
        && !text.contains("= ")
        && !text.contains("=\t")
        && !text.contains("\t=")
    {
        return text.to_owned();
    }
    let mut lines: Vec<String> = Vec::new();
    for raw_line in text.split_inclusive('\n') {
        let (line, ending) = if let Some(stripped) = raw_line.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = raw_line.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (raw_line, "")
        };
        lines.push(redact_spaced_line(line, mask) + ending);
    }
    lines.concat()
}

fn redact_spaced_line(line: &str, mask: &Masker) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut equals_positions = Vec::new();
    for (index, ch) in chars.iter().enumerate() {
        if *ch != '=' {
            continue;
        }
        let next = chars.get(index + 1).copied();
        if matches!(next, Some('=' | '>' | '~')) {
            continue;
        }
        let spaced_before = index > 0 && matches!(chars[index - 1], ' ' | '\t');
        let spaced_after = next.is_some_and(|ch| ch == ' ' || ch == '\t');
        if spaced_before || spaced_after {
            equals_positions.push(index);
        }
    }
    if equals_positions.is_empty() {
        return line.to_owned();
    }
    // Process the right-most assignment on the line so earlier spans stay valid.
    for eq in equals_positions.into_iter().rev() {
        let prefix: String = chars[..eq].iter().collect();
        let trimmed = prefix.trim_end_matches([' ', '\t']);
        if trimmed.is_empty() {
            continue;
        }
        let (_key_lead, name, dotted) = match find_spaced_key(trimmed) {
            Some(found) => found,
            None => continue,
        };
        if !key_names_secret(&name, dotted) {
            continue;
        }
        let value_start = {
            let mut index = eq + 1;
            while chars.get(index).is_some_and(|ch| *ch == ' ' || *ch == '\t') {
                index += 1;
            }
            index
        };
        let rest: String = chars[value_start..].iter().collect();
        let (value, quoted, value_end_in_rest) = if rest.starts_with('"') || rest.starts_with('\'')
        {
            let quote = rest.chars().next().expect("quote");
            let mut end = None;
            let inner: Vec<char> = rest.chars().collect();
            let mut index = 1usize;
            while index < inner.len() {
                if inner[index] == '\\' && index + 1 < inner.len() {
                    index += 2;
                    continue;
                }
                if inner[index] == quote {
                    end = Some(index);
                    break;
                }
                index += 1;
            }
            let Some(end) = end else {
                continue;
            };
            let tail: String = inner[end + 1..].iter().collect();
            let tail_trim = tail.trim_start_matches([' ', '\t']);
            let valid_tail = tail_trim.is_empty()
                || tail_trim.starts_with('#')
                || tail_trim.starts_with(';')
                || tail_trim.starts_with(',')
                || tail_trim.starts_with("//");
            if !valid_tail {
                continue;
            }
            let value: String = inner[1..end].iter().collect();
            (value, true, end + 1)
        } else {
            let token_len = rest
                .char_indices()
                .find(|(_, ch)| ch.is_whitespace() || *ch == '\'' || *ch == '"')
                .map_or(rest.len(), |(index, _)| index);
            let token = &rest[..token_len];
            if token.is_empty() {
                continue;
            }
            let tail = rest[token_len..].trim_start_matches([' ', '\t']);
            if !(tail.is_empty() || tail.starts_with('#') || tail.starts_with(';')) {
                continue;
            }
            (token.to_owned(), false, token_len)
        };
        let valid = if quoted {
            !value.is_empty() && quoted_value_is_secret(&name, &value)
        } else {
            !is_code_expression(&name, &value)
        } && should_redact(&name, &value, true);
        if !valid {
            continue;
        }
        let mut output: String = chars[..value_start].iter().collect();
        output.push_str(&mask(&value));
        let consumed_chars = value_end_in_rest;
        let tail_start = value_start + consumed_chars;
        output.extend(chars[tail_start.min(chars.len())..].iter());
        return output;
    }
    line.to_owned()
}

/// Return `(leading text including the key token, key name, is_dotted)` when *trimmed* ends with
/// a spaced-config key.
fn find_spaced_key(trimmed: &str) -> Option<(String, String, bool)> {
    // Anchored (line start, optional line-number gutter and `export`).
    let bytes = trimmed.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() && (bytes[index] == b' ' || bytes[index] == b'\t') {
        index += 1;
    }
    let gutter_start = index;
    let mut digits_end = index;
    while digits_end < bytes.len() && bytes[digits_end].is_ascii_digit() {
        digits_end += 1;
    }
    if digits_end > gutter_start
        && digits_end < bytes.len()
        && matches!(bytes[digits_end], b'|' | b':' | b'-' | b'\t')
    {
        index = digits_end + 1;
        while index < bytes.len() && (bytes[index] == b' ' || bytes[index] == b'\t') {
            index += 1;
        }
    }
    if trimmed[index..].starts_with("export") {
        let after = index + 6;
        if trimmed[after..].starts_with([' ', '\t']) {
            index = after;
            while index < bytes.len() && (bytes[index] == b' ' || bytes[index] == b'\t') {
                index += 1;
            }
        }
    }
    let candidate = &trimmed[index..];
    let candidate_lower = candidate.to_lowercase();
    let anchored_chars_ok = candidate
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ' '));
    let spaced_api_key = candidate_lower.contains("api key")
        && candidate_lower.matches(' ').count() == candidate_lower.matches("api key").count();
    if !candidate.is_empty() && anchored_chars_ok && (!candidate.contains(' ') || spaced_api_key) {
        let dotted = candidate.contains('.');
        return Some((trimmed.to_owned(), candidate.to_owned(), dotted));
    }
    // Dotted key after a boundary (`api db.password`): take the trailing dotted token.
    let token_start = trimmed
        .char_indices()
        .rev()
        .take_while(|(_, ch)| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        .last()
        .map_or(trimmed.len(), |(index, _)| index);
    let token = &trimmed[token_start..];
    if token.contains('.') && !token.starts_with('.') && !token.ends_with('.') {
        let lead = &trimmed[..token_start];
        if lead.is_empty()
            || lead.chars().last().is_some_and(|ch| {
                !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-' && ch != '.'
            })
        {
            return Some((trimmed.to_owned(), token.to_owned(), true));
        }
    }
    None
}

// ---- strict URL credentials and form bodies ----

pub(crate) const SENSITIVE_QUERY_PARAMS: &[&str] = &[
    "access_token",
    "refresh_token",
    "id_token",
    "token",
    "api_key",
    "apikey",
    "client_secret",
    "password",
    "auth",
    "jwt",
    "session",
    "secret",
    "key",
    "code",
    "signature",
    "x-amz-signature",
    "x-goog-signature",
    "sig",
    "usertoken",
];
static STRICT_URL_PARAM: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"([?#&;])([A-Za-z0-9_.~+%\-]+)=([^#&;\s"'<>]*(?:'[A-Za-z0-9_~+%\-][^#&;\s"'<>]*)*)"#)
});
static STRICT_URL_USERINFO: LazyLock<Regex> = LazyLock::new(|| re(r#"//[^/\s?#@"]+@"#));
static FORM_BODY: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^[A-Za-z_][A-Za-z0-9_.-]*=[^&\s]*(?:&[A-Za-z_][A-Za-z0-9_.-]*=[^&\s]*)+$")
});

pub(crate) fn percent_decode_once(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = (bytes[index + 1] as char).to_digit(16);
            let low = (bytes[index + 2] as char).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                out.push((high * 16 + low) as u8);
                index += 3;
                continue;
            }
        }
        if bytes[index] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[index]);
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_sensitive_url_param(name: &str) -> bool {
    let mut decoded = name.to_owned();
    for _ in 0..3 {
        let next = percent_decode_once(&decoded);
        if next == decoded {
            break;
        }
        decoded = next;
    }
    let folded = decoded.to_lowercase();
    if SENSITIVE_QUERY_PARAMS.contains(&folded.as_str()) {
        return true;
    }
    let normalized = decoded.replace('-', "_");
    if JSON_KEY_NAMES_FULL.is_match(&normalized) {
        return true;
    }
    let base = normalized
        .trim_end_matches("Value")
        .trim_end_matches("_value")
        .trim_end_matches("_VALUE");
    is_secret_field_name(base)
}

fn redact_strict_url_credentials(text: &str) -> String {
    let text = STRICT_URL_PARAM
        .replace_all(text, |c: &Captures<'_>| {
            if is_sensitive_url_param(&c[2]) {
                format!("{}{}=***", &c[1], &c[2])
            } else {
                c[0].to_owned()
            }
        })
        .into_owned();
    STRICT_URL_USERINFO
        .replace_all(&text, "//***:***@")
        .into_owned()
}

fn redact_form_body(text: &str) -> String {
    let trimmed = text.trim();
    if text.is_empty() || text.contains('\n') || !text.contains('&') || !FORM_BODY.is_match(trimmed)
    {
        return text.to_owned();
    }
    trimmed
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, _)) if SENSITIVE_QUERY_PARAMS.contains(&key.to_lowercase().as_str()) => {
                format!("{key}=***")
            }
            _ => pair.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Full redaction option surface (upstream `redact_sensitive_text` keyword arguments).
#[derive(Clone, Copy, Debug)]
pub struct RedactOptions {
    pub force: bool,
    pub code_file: bool,
    pub file_read: bool,
    pub secret_file: bool,
    pub redact_url_credentials: bool,
    pub keep_phone_numbers: bool,
    /// Profile redaction preference (`security.redact_secrets` / `HERMES_REDACT_SECRETS`).
    /// `force` bypasses this gate; registered vault/secret-source values are always scrubbed.
    pub redact_enabled: bool,
}

impl Default for RedactOptions {
    fn default() -> Self {
        Self {
            force: false,
            code_file: false,
            file_read: false,
            secret_file: false,
            redact_url_credentials: false,
            keep_phone_numbers: false,
            redact_enabled: true,
        }
    }
}

/// Redact credential-shaped text. `force` mirrors upstream's `force=True` (the safety-boundary
/// mode): it additionally masks scheme-less `//user:password@host` network paths.
pub fn redact_sensitive_text(text: &str, force: bool) -> String {
    redact_impl(text, force, false, false, false, false, false, true)
}

/// Redact with upstream's full option surface: `code_file` preserves source fixtures,
/// `file_read` uses non-reusable markers, `secret_file` re-enables assignment passes on a
/// classified secret-bearing source, and `redact_url_credentials` opts into strict URL masking.
#[allow(clippy::too_many_arguments)]
pub fn redact_sensitive_text_options(
    text: &str,
    force: bool,
    code_file: bool,
    file_read: bool,
    secret_file: bool,
    strict_url_credentials: bool,
) -> String {
    redact_impl(
        text,
        force,
        code_file,
        file_read,
        secret_file,
        strict_url_credentials,
        false,
        true,
    )
}

/// Redact with every upstream option, including the phone-number opt-out and the profile
/// `security.redact_secrets` preference gate (`force` still bypasses the gate).
pub fn redact_sensitive_text_full(text: &str, options: RedactOptions) -> String {
    redact_impl(
        text,
        options.force,
        options.code_file,
        options.file_read,
        options.secret_file,
        options.redact_url_credentials,
        options.keep_phone_numbers,
        options.redact_enabled,
    )
}

/// Redact file content returned to the agent (`file_read=True`): prefix-matched
/// credentials become a non-reusable sentinel and source/config assignments are
/// left alone unless the source is classified as secret-bearing.
pub fn redact_file_text(text: &str, secret_file: bool) -> String {
    redact_impl(text, false, false, true, secret_file, false, false, true)
}

pub(crate) fn redact_strict_urls(text: &str) -> String {
    redact_strict_url_credentials(text)
}

static ENV_DUMP_LINE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^((?:export[ \t]+)?)([A-Z][A-Z0-9_]*)=(\S.*)$"));

/// Redact execute_code stdout/stderr: `code_file=True` plus the ENV-assignment pass on
/// lines shaped like an env dump so opaque prefix-less credentials are masked while printed
/// source assignments keep their code-file behaviour (upstream `redact_code_output`).
pub fn redact_code_output(output: &str) -> String {
    let redacted = redact_impl(output, false, true, false, false, false, false, true);
    if redacted.is_empty() || !redacted.contains('=') {
        return redacted;
    }
    let reuse: Masker = Box::new(reusable_mask);
    let masker: &Masker = &reuse;
    let mut result = String::with_capacity(redacted.len());
    for segment in redacted.split_inclusive('\n') {
        let (line, newline) = segment
            .strip_suffix('\n')
            .map_or((segment, ""), |line| (line, "\n"));
        let rendered = if let Some(captures) = ENV_DUMP_LINE.captures(line) {
            let prefix = &captures[1];
            let key = &captures[2];
            let value = &captures[3];
            let quote = if value.chars().count() > 1
                && (value.starts_with('\'') || value.starts_with('"'))
                && value.ends_with(value.chars().next().unwrap_or('\0'))
            {
                value.chars().next().map(String::from).unwrap_or_default()
            } else {
                String::new()
            };
            let inner = if quote.is_empty() {
                value
            } else {
                &value[1..value.len() - quote.len()]
            };
            if should_redact(key, inner, true) {
                format!("{prefix}{key}={quote}{}{quote}", mask_token(inner))
            } else {
                ENV_UPPER
                    .replace_all(line, |c: &Captures<'_>| assignment(c, true, masker))
                    .into_owned()
            }
        } else {
            line.to_owned()
        };
        result.push_str(&rendered);
        result.push_str(newline);
    }
    result
}

static PYTEST_DIAGNOSTIC_LINE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(?P<prefix>[ \t]*E[ \t]{2,})(?P<body>.*)$"));
static PYTHON_EXCEPTION_LINE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^(?P<prefix>(?:[A-Za-z_]\w*\.)*[A-Za-z_]\w*(?:Error|Exception|Warning):[ \t]*)(?P<body>.*)$",
    )
});

/// Mask repr fields only on pytest/error lines in source-preserving output.
pub(crate) fn redact_python_diagnostic_repr_fields(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for segment in text.split_inclusive('\n') {
        let (line, ending) = if let Some(stripped) = segment.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = segment.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (segment, "")
        };
        let rendered = if let Some(captures) = PYTEST_DIAGNOSTIC_LINE
            .captures(line)
            .or_else(|| PYTHON_EXCEPTION_LINE.captures(line))
        {
            format!(
                "{}{}",
                &captures["prefix"],
                redact_python_repr_fields(&captures["body"])
            )
        } else {
            line.to_owned()
        };
        out.push_str(&rendered);
        out.push_str(ending);
    }
    out
}

static FLAG_PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"^(?:(?:[A-Z][A-Z_]*|[a-z]{1,8}|[a-z]{1,8}_[a-z]{1,8}|[a-z]{1,8}[A-Z][a-z]{1,8})[\]).,:;]*",
        r"|[-\[(<].*|[a-z][\w-]*=.*|\S*(?:xxx|XXX|\.\.\.))$"
    ))
});

fn is_flag_placeholder(value: &str, quoted: bool, has_equals: bool) -> bool {
    if quoted || has_equals {
        return false;
    }
    FLAG_PLACEHOLDER.is_match(value)
}

fn is_flag_path_reference(flag: &str, value: &str) -> bool {
    if password_key(flag)
        || !(value.starts_with('/')
            || value.starts_with('~')
            || value.starts_with("./")
            || value.starts_with("../"))
    {
        return false;
    }
    !value.split('/').any(is_opaque_path_segment)
}

fn is_opaque_path_segment(segment: &str) -> bool {
    segment.chars().count() >= 16
        && !segment.contains('.')
        && segment.chars().any(|ch| ch.is_ascii_lowercase())
        && segment.chars().any(|ch| ch.is_ascii_uppercase())
        && segment.chars().any(|ch| ch.is_ascii_digit())
}

fn redact_cli_flags(text: &str, masker: &Masker) -> String {
    if !text.contains('-') {
        return text.to_owned();
    }
    let source = text;
    let flag = |c: &Captures<'_>| {
        let raw_value = &c[4];
        let trimmed = raw_value.trim_matches(['"', '\'']);
        let flagged = &c[2];
        let separator = &c[3];
        let prefix = &c[1];
        // A single dash directly after a closer is source code (`(n)-token`), not a CLI flag.
        if !flagged.starts_with("--")
            && prefix
                .chars()
                .next_back()
                .is_some_and(|ch| matches!(ch, ')' | ']' | '}'))
        {
            return c[0].to_owned();
        }
        let has_equals = separator.contains('=');
        let quoted = raw_value.starts_with(['"', '\'']);
        if trimmed.is_empty()
            || trimmed.chars().all(|ch| ch.is_ascii_digit())
            || trimmed.starts_with(['$', '<', '{', '%'])
            || is_marker(trimmed)
            || is_flag_placeholder(trimmed, quoted, has_equals)
            || is_flag_path_reference(flagged, trimmed)
        {
            return c[0].to_owned();
        }
        if trimmed == "[REDACTED" {
            let end = c.get(4).expect("flag value").end();
            if source
                .get(end..)
                .is_some_and(|rest| rest.starts_with(" PRIVATE KEY]"))
            {
                return c[0].to_owned();
            }
        }
        if has_equals && quoted {
            let quote = raw_value.chars().next().unwrap_or('"');
            format!(
                "{}{}{}{quote}{}{quote}",
                &c[1],
                flagged,
                separator,
                masker(trimmed)
            )
        } else {
            format!("{}{}{}{}", &c[1], flagged, separator, masker(trimmed))
        }
    };
    let mut text = CLI_FLAG.replace_all(text, flag).into_owned();
    text = DOCKER_LOGIN_P
        .replace_all(&text, |c: &Captures<'_>| {
            let raw = &c[2];
            let trimmed = raw.trim_matches(['"', '\'']);
            if trimmed.is_empty()
                || trimmed.starts_with(['$', '<', '{', '%'])
                || is_marker(trimmed)
                || (raw
                    .chars()
                    .next()
                    .is_some_and(|ch| !matches!(ch, '"' | '\''))
                    && FLAG_PLACEHOLDER.is_match(trimmed))
            {
                c[0].to_owned()
            } else {
                format!("{}{}", &c[1], masker(trimmed))
            }
        })
        .into_owned();
    // Quoted argument-list items: `['cmd', '-token', 'x']` and
    // `["docker", "login", "-u", "me", "-p", "x"]` have no whitespace separator for the flag
    // matches above. Preserve the list syntax and mask only the value word.
    let mask_quoted = |c: &Captures<'_>| -> String {
        let Some(whole) = c.get(0) else {
            return String::new();
        };
        let Some(value_match) = c.name("value") else {
            return whole.as_str().to_owned();
        };
        let value = value_match.as_str();
        let flag = c.name("flag").map_or("", |matched| matched.as_str());
        if value.is_empty()
            || value.chars().all(|ch| ch.is_ascii_digit())
            || value.starts_with(['$', '<', '{', '%'])
            || is_marker(value)
            || is_flag_placeholder(value, false, false)
            || is_flag_path_reference(flag, value)
        {
            return whole.as_str().to_owned();
        }
        // A dict key (`{"api_key": "--api-key", ...}`) value mentioning a flag is not a value.
        if source[whole.end()..].trim_start().starts_with(':') {
            return whole.as_str().to_owned();
        }
        let start = value_match.start() - whole.start();
        let end = value_match.end() - whole.start();
        let whole_text = whole.as_str();
        format!(
            "{}{}{}",
            &whole_text[..start],
            masker(value),
            &whole_text[end..]
        )
    };
    for regex in [&*QUOTED_ARGV_DOUBLE, &*QUOTED_ARGV_SINGLE] {
        text = regex
            .replace_all(&text, |c: &Captures<'_>| mask_quoted(c))
            .into_owned();
    }
    for regex in [&*DOCKER_ARGV_DOUBLE, &*DOCKER_ARGV_SINGLE] {
        text = regex
            .replace_all(&text, |c: &Captures<'_>| {
                let Some(whole) = c.get(0) else {
                    return String::new();
                };
                let Some(value_match) = c.name("value") else {
                    return whole.as_str().to_owned();
                };
                let value = value_match.as_str();
                if value.is_empty() || is_marker(value) {
                    return whole.as_str().to_owned();
                }
                let start = value_match.start() - whole.start();
                let end = value_match.end() - whole.start();
                let whole_text = whole.as_str();
                format!(
                    "{}{}{}",
                    &whole_text[..start],
                    masker(value),
                    &whole_text[end..]
                )
            })
            .into_owned();
    }
    text
}

fn redact_standalone_bearer_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if line.to_ascii_lowercase().contains("authorization:") {
            out.push_str(line);
        } else {
            out.push_str(&BEARER.replace_all(line, |c: &Captures<'_>| {
                if is_marker(&c[2]) {
                    c[0].to_owned()
                } else {
                    format!("{}{}", &c[1], mask_token(&c[2]))
                }
            }));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn redact_impl(
    text: &str,
    force: bool,
    code_file: bool,
    file_read: bool,
    secret_file: bool,
    strict_url_credentials: bool,
    keep_phone_numbers: bool,
    redact_enabled: bool,
) -> String {
    if text.is_empty() {
        return String::new();
    }
    // Vault/secret-source exact values are a hard model-egress boundary; scrub them first so
    // shape passes cannot partially transform a registered opaque value before the exact match.
    let text = hermes_config::vault::redact_registered_values_for_active(text);
    if !force && !redact_enabled {
        return text;
    }
    let code_file = (code_file || file_read) && !secret_file;
    let file_mask = file_mask();
    let reusable: Masker = Box::new(reusable_mask);
    let masker: &Masker = if file_read { &file_mask } else { &reusable };
    let mut text = redact_private_keys(&text);
    text = provider_tokens::mask(&text).into_owned();
    if super::plugin_patterns::has_patterns()
        && let Some(redacted) = super::plugin_patterns::mask(&text, file_read)
    {
        text = redacted;
    }
    if text.contains('.') {
        text = redact_zhipu(&text, masker);
        text = redact_discord(&text, masker);
    }
    if secret_file {
        text = redact_credential_store(&text, masker);
    }
    if !code_file {
        text = redact_assignments(&text, masker);
    }
    text = redact_cli_flags(&text, masker);
    text = redact_labelled_fields(&text, masker);
    if force && text.contains('=') {
        text = redact_basic_pairs(&text);
    }
    text = redact_standalone_bearer_tokens(&text);
    text = redact_authorization(&text);
    if text.contains(':') {
        text = redact_headers(&text);
        text = redact_telegram(&text);
    }
    if text.contains("://") {
        text = redact_url_credentials(&text, code_file, file_read);
    }
    if force && text.contains("//") {
        text = NETWORK_PATH
            .replace_all(&text, |c: &Captures<'_>| {
                if is_placeholder(&c[4]) {
                    c[0].to_owned()
                } else {
                    format!("{}{}{}:***@", &c[1], &c[2], &c[3])
                }
            })
            .into_owned();
    }
    if AZURE_GATE.is_match(&text) {
        text = redact_azure_connection_keys(&text, masker);
    }
    if KV_GATE.is_match(&text) {
        text = redact_kv_connection_strings(&text, code_file);
    }
    if text.contains("eyJ") {
        text = JWT
            .replace_all(&text, |c: &Captures<'_>| mask_token(&c[0]))
            .into_owned();
    }
    text = redact_webapp_links(&text);
    if strict_url_credentials {
        text = redact_strict_url_credentials(&text);
    }
    if text.contains('&') && text.contains('=') {
        text = redact_form_body(&text);
    }
    if !keep_phone_numbers {
        text = redact_signal_phones(&text);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::{redact_file_text, redact_sensitive_text as redact};

    #[test]
    fn masks_credential_shapes_and_keeps_configuration() {
        assert_eq!(
            redact("curl https://u:hunter2secret@host/x", true),
            "curl https://u:***@host/x"
        );
        assert_eq!(redact("MY_API_KEY=abc123", true), "MY_API_KEY=***");
        assert_eq!(
            redact("mount //u:longpassword@srv/share", true),
            "mount //u:***@srv/share"
        );
        assert_eq!(
            redact("tool --password 'a b c'", true),
            "tool --password ***"
        );
        assert!(!redact("Authorization: Bearer abcdefghijkl", true).contains("abcdefghijkl"));
        assert_eq!(
            redact_file_text("Authorization: Bearer DemoOpaque1234567890", false),
            "Authorization: Bearer DemoOp...7890"
        );
        assert!(
            !redact("token: Bearer Opaque12345678901234567890", false)
                .contains("Opaque12345678901234567890")
        );
        assert_eq!(redact("KEYBOARD=us", true), "KEYBOARD=us");
        assert_eq!(
            redact("SSH_AUTH_SOCK=$HOME/agent.sock", true),
            "SSH_AUTH_SOCK=$HOME/agent.sock"
        );
        assert_eq!(
            redact("{\"api_key\": \"plainsecretvalue\"}", true),
            "{\"api_key\": \"***\"}"
        );
        assert_eq!(
            redact("psql postgres://u:Zq8xKd2m@h/db", true),
            "psql postgres://u:***@h/db"
        );
    }

    #[test]
    fn masks_the_remaining_upstream_shapes() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdefghijkl";
        assert!(!redact(&format!("t={jwt}"), true).contains("eyJzdWIi"));
        assert_eq!(
            redact("PROXY=alice:Hunter2Hunter2", true),
            "PROXY=alice:***"
        );
        assert_eq!(redact("IMAGE=redis:7-alpine", true), "IMAGE=redis:7-alpine");
        assert_eq!(
            redact("Server=db;User Id=app;Password=s3cr3t;Database=x", true),
            "Server=db;User Id=app;Password=***;Database=x"
        );
        assert_eq!(
            redact("psql \"host=db user=app password=s3cr3t dbname=x\"", true),
            "psql \"host=db user=app password=*** dbname=x\""
        );
        assert_eq!(
            redact("postgresql://db/app?user=a&password=Zq7xKd2m", true),
            "postgresql://db/app?user=a&password=***"
        );
        assert_eq!(
            redact(
                "https://hooks.slack.com/services/T0001/B0002/abcdefgh12345678",
                true
            ),
            "https://hooks.slack.com/services/T0001/B0002/***"
        );
        assert_eq!(
            redact(
                "git remote set-url o https://ghp1234567890@github.com/x/y",
                true
            ),
            "git remote set-url o https://***@github.com/x/y"
        );
        assert_eq!(
            redact("bot123456789:ABCdefGHIjklMNOpqrSTUvwxYZ012345678", true),
            "bot123456789:***"
        );
        assert_eq!(redact("x-api-key: opaquevalue123", true), "x-api-key: ***");
        assert_eq!(
            redact("Cookie: sid=abc123; theme=dark", true),
            "Cookie: ***"
        );
        // a password-only docs URL keeps its placeholder; other DB passwords mask
        assert_eq!(
            redact("redis://:<password>@h", true),
            "redis://:<password>@h"
        );
        assert_eq!(redact("redis://u:{pw}x@h", true), "redis://u:***@h");
    }
    #[test]
    fn masks_pgp_putty_partial_and_base64_private_keys() {
        use super::{redact_file_text, redact_sensitive_text_options as redact_with};
        let pgp = "-----BEGIN PGP PRIVATE KEY BLOCK-----\n\nlQOYBF4kMaterialAAAABBBBCCCCDDDD\n-----END PGP PRIVATE KEY BLOCK-----";
        let putty = "PuTTY-User-Key-File-3: ssh-rsa\nEncryption: none\nPrivate-Lines: 1\nAAAAB3NzaC1yc2ElQOYBF4kMaterialAAAABBBB\nPrivate-MAC: x\n";
        let putty_json =
            r#"{"ppk": "Private-Lines: 1\nAAAAIZq8xR2vT9pL4mN7kAAAA\nPrivate-MAC: x"}"#;
        let putty_gutter = "     3|Private-Lines: 1\r\n     4|AAAAIZq8xR2vT9pL4mN7kAAAA\r\n     5|Private-MAC: x\r\n";
        let age = "AGE-SECRET-KEY-1LQOYBF4KMATERIALAAAABBBBCCCCDDDD";
        let blob = "LS0tLS1CRUdJTiBSU0EgUFJJVkFURSBLRVktLS0tLQpNSUlFcEFJQkFBS0NBUUVBQUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo=";
        for material in [pgp, putty, putty_json, putty_gutter, age] {
            for out in [redact(material, true), redact_file_text(material, false)] {
                assert!(
                    out.contains(super::super::PRIVATE_KEY_MARKER),
                    "{material} -> {out}"
                );
            }
        }
        for body in [
            "lQOYBF4kMaterial",
            "AAAAB3NzaC1yc2ElQOYBF4kMaterial",
            "LQOYBF4KMATERIAL",
        ] {
            assert!(!redact(pgp, true).contains(body));
            assert!(!redact(putty, true).contains(body));
            assert!(!redact(age, true).contains(body));
            assert!(!redact(putty_json, true).contains("IZq8xR2vT9pL4mN7k"));
            assert!(!redact(putty_gutter, true).contains("IZq8xR2vT9pL4mN7k"));
        }
        assert!(!redact(&format!("\"client-key-data\": \"{blob}\""), true).contains(blob));
        assert!(!redact_file_text(blob, false).contains(blob));
        // Partial armor (`head` / `tail` of a key file) masks the body run.
        let partial_head = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA1234567890abcdefABCDEF123456\nabcdefGHIJ123456\n";
        let out = redact(partial_head, true);
        assert!(out.contains(super::super::PRIVATE_KEY_MARKER), "{out}");
        assert!(!out.contains("MIIEowIBAAKCAQEA"), "{out}");
        assert!(!out.contains("abcdefGHIJ123456"), "{out}");
        let partial_tail =
            "MIIEowIBAAKCAQEA1234567890abcdefABCDEF123456\n-----END RSA PRIVATE KEY-----\n";
        let out = redact(partial_tail, true);
        assert!(out.contains(super::super::PRIVATE_KEY_MARKER), "{out}");
        assert!(!out.contains("MIIEowIBAAKCAQEA"), "{out}");
        // Hex digests next to an armor line stay.
        let digest = "-----BEGIN PUBLIC KEY-----\n0123456789abcdef0123456789abcdef\n";
        assert!(redact(digest, true).contains("0123456789abcdef"));
        let _ = redact_with;
    }

    #[test]
    fn masks_python_repr_secret_fields_and_keeps_metadata() {
        use super::{is_secret_field_name, redact_sensitive_text_options};
        for key in [
            "BRAVE_API_KEY",
            "SERVICE_TOKEN",
            "DB_PASSWORD",
            "api_key",
            "access_token",
            "client_secret",
            "id_token",
            "private_key",
            "UserPassword",
            "sessionToken",
            "clientApiKey",
            "webhookSecret",
            "signing_key",
        ] {
            let secret = format!("opaque-{}-value-1234567890", key.to_lowercase());
            let text = format!("kwargs={{'env': {{'{key}': '{secret}'}}}}");
            let out = redact(&text, true);
            assert!(!out.contains(&secret), "{key}: {out}");
            assert!(out.contains("***"), "{key}: {out}");
            assert!(is_secret_field_name(key), "{key}");
        }
        for key in [
            "TOKEN_COUNT",
            "AUTH_METHOD",
            "PASSWORD_POLICY",
            "SECRET_NAME",
            "CREDENTIAL_TYPE",
            "tokenizer",
            "secretary",
            "password_policy",
            "token_count",
            "keyring",
        ] {
            let text = format!("{{'{key}': 'ordinary-value-1234567890'}}");
            assert_eq!(redact(&text, true), text, "{key}");
            assert!(!is_secret_field_name(key), "{key}");
        }
        assert_eq!(
            redact(
                "{'SERVICE_TOKEN': \"opaque-double-quoted-value-1234567890\"}",
                true
            ),
            "{'SERVICE_TOKEN': \"***\"}"
        );
        assert_eq!(
            redact(r#"{'API_KEY': "os.getenv('OPENAI_API_KEY')"}"#, true),
            r#"{'API_KEY': "os.getenv('OPENAI_API_KEY')"}"#
        );
        assert_eq!(
            redact("headers={'Authorization': 'Digest ***'}", true),
            "headers={'Authorization': 'Digest ***'}"
        );
        let fixture = "CONFIG = {'BRAVE_API_KEY': 'fixture-value-1234567890'}";
        assert_eq!(
            redact_sensitive_text_options(fixture, true, true, false, false, false),
            fixture
        );
        let text = "repr({'API_KEY': \"apostrophe-near-head-'1234567890\"})";
        assert!(redact(text, true).contains("'API_KEY': \"***\""));
    }

    #[test]
    fn masks_spaced_config_assignments_and_keeps_source_code() {
        for (text, secret) in [
            ("password = \"hunter2\"\n", "hunter2"),
            ("[database]\npassword = 'x9Kp2LmQ'\n", "x9Kp2LmQ"),
            (
                "[server]\ndb.password = \"S3cretVal\"  # prod\n",
                "S3cretVal",
            ),
            ("  5|password = \"abc123def456\"\r\n", "abc123def456"),
            (
                "secret = a1b2c3d4e5f6a7b8c9d0e1f2\n",
                "a1b2c3d4e5f6a7b8c9d0e1f2",
            ),
            (
                "[openai]\nAPI Key = 9f8e7d6c5b4a39281706f5e4d3c2b1a0\n",
                "9f8e7d6c5b4a39281706f5e4d3c2b1a0",
            ),
            (
                "service.API Key = a1b2c3d4e5f6a7b8c9d0e1f2\n",
                "a1b2c3d4e5f6a7b8c9d0e1f2",
            ),
            ("api db.password = \"hunter2\"\n", "hunter2"),
            ("db.password = Sup3rS3cret!\n", "Sup3rS3cret!"),
            ("password = \"An0therS3cret!\"\n", "An0therS3cret!"),
            ("export password = Th1rdS3cret!\n", "Th1rdS3cret!"),
            ("password = \"hunter 2 horse\"\n", "hunter"),
        ] {
            let out = redact(text, true);
            assert!(!out.contains(secret), "{text:?} -> {out}");
        }
        for line in [
            "password = getpass.getpass(\"Password: \")",
            "auth = HTTPBasicAuth(user, password)",
            "credentials = session.get_credentials()",
            "self.password = password",
            "this.secret = secret;",
            "  auth = None",
            "  password = \"\"",
            "  password = input()",
            "token = wintypes.HANDLE()",
            "auth_store = _load_auth_store()",
            "api.token = self._access_token",
            "password = os.environ",
            "password = os.environ[\"DB_PASSWORD\"]",
            "secret = null",
            "token = tokens[0]",
            "auth = a or b",
            "auth_type = \"oauth\"",
            "auth = \"header\"",
            "no_token_msg = \"no Codex OAuth token found (run: hermes model)\"",
            "password => value",
            "password =~ /re/",
            "password = \"prefix-\" + suffix",
            "secret = \"${SECRET}\"",
        ] {
            let text = format!("```python\n{line}\n```\n");
            assert_eq!(redact(&text, true), text, "{line}");
        }
        assert_eq!(
            redact("I have password = foo and other things", true),
            "I have password = foo and other things"
        );
        assert_eq!(
            redact("password == expected\nassert cfg.password == other\n", true),
            "password == expected\nassert cfg.password == other\n"
        );
    }

    #[test]
    fn strict_url_and_form_body_passes_follow_the_opt_in() {
        use super::redact_sensitive_text_options;
        for (text, secret, expected) in [
            (
                "https://x.test/#access_token=FRAG_SECRET&view=public",
                "FRAG_SECRET",
                "https://x.test/#access_token=***&view=public",
            ),
            (
                "/resume?token=REL_SECRET&view=public",
                "REL_SECRET",
                "/resume?token=***&view=public",
            ),
            (
                "https://x.test/cb?client%5Fsecret=ENC_SECRET&view=public",
                "ENC_SECRET",
                "https://x.test/cb?client%5Fsecret=***&view=public",
            ),
            (
                "https://x.test/cb?client%255Fsecret=DOUBLE_SECRET&view=public",
                "DOUBLE_SECRET",
                "https://x.test/cb?client%255Fsecret=***&view=public",
            ),
            (
                "/resume?token=SEMICOLON_SECRET;view=public",
                "SEMICOLON_SECRET",
                "/resume?token=***;view=public",
            ),
            (
                "//user:NET_SECRET@x.test/path",
                "NET_SECRET",
                "//***:***@x.test/path",
            ),
            (
                "https://Zq8vT3kP9wLm2xR7nB4cY6fH1dJ5sA0e:@llm-proxy.example/v1",
                "Zq8vT3kP9wLm2xR7nB4cY6fH1dJ5sA0e",
                "https://***:***@llm-proxy.example/v1",
            ),
        ] {
            assert_eq!(
                redact_sensitive_text_options(text, false, false, false, false, false),
                text
            );
            let out = redact_sensitive_text_options(text, true, false, false, false, true);
            assert!(!out.contains(secret), "{out}");
            assert_eq!(out, expected);
        }
        let public = "/metrics?token_count=17&session_id=public";
        assert_eq!(
            redact_sensitive_text_options(public, true, false, false, false, true),
            public
        );
        assert_eq!(
            redact("password=mysecret&username=bob&token=opaqueValue", true),
            "password=***&username=bob&token=***"
        );
        let sentence = "I have password=foo and other things";
        assert_eq!(redact(sentence, true), sentence);
        let multi = "first=1\nsecond=2";
        assert_eq!(redact(multi, true), multi);
    }

    #[test]
    fn credential_store_modes_mask_every_line_format_and_keep_aws_helper() {
        use super::redact_sensitive_text_options;
        let weak = "hunter2weak";
        let secret_file =
            |text: &str| redact_sensitive_text_options(text, true, false, true, true, false);
        let cases = [
            (
                "[default]\naws_access_key_id = AKIAIOSFODNN7EXAMPLE\naws_secret_access_key = hunter2weak\n",
                weak,
            ),
            (
                "machine api.example.com\n  login bob\n  password hunter2weak\n",
                weak,
            ),
            (
                "machine api.example.com login bob password hunter2weak\n",
                weak,
            ),
            ("db.example.com:5432:app:bob:hunter2weak\n", weak),
            ("//registry.npmjs.org/:_authToken=hunter2weak\n", weak),
            (
                "[pypi]\nusername = __token__\npassword = hunter2weak\n",
                weak,
            ),
            ("[pypi]\npassword: correct horse hunter2weak\n", weak),
            ("https://bob:hunter2weak@github.com\n", weak),
            ("machine h login bob password \"a b hunter2weak\"\n", weak),
            (
                "machine example.com login bob password open\\ sesame\n",
                "sesame",
            ),
            ("localhost:5432:a=b:bob:hunter2weak\n", weak),
        ];
        for (text, secret) in cases {
            let out = secret_file(text);
            assert!(!out.contains(secret), "{text:?} -> {out}");
        }
        for reference in ["${NPM_TOKEN}", "\"${NPM_TOKEN}\"", "${NPM_TOKEN?}"] {
            let text = format!("//registry.npmjs.org/:_authToken={reference}\n");
            assert!(secret_file(&text).contains(reference), "{text}");
        }
        let aws = format!(
            "[profile p]\ncredential_process = aws-vault export prod --format=json\naws_session_token = {weak}\n"
        );
        let out = secret_file(&aws);
        assert!(
            out.contains("credential_process = aws-vault export prod --format=json"),
            "{out}"
        );
        assert!(!out.contains(weak), "{out}");
        for text in [
            format!("credential_process={weak}\n"),
            format!("[ -f ~/.x ]\ncredential_process={weak}\n"),
        ] {
            assert!(!secret_file(&text).contains(weak), "{text}");
        }
        let opaque = "aB3dE5fG7hJ9kL1mN3pQ5rS7tU9";
        assert!(
            !redact_sensitive_text_options(
                &format!("ADS_API_TOKEN={opaque}\nMAX_TOKENS=100\n"),
                false,
                false,
                true,
                true,
                false
            )
            .contains(opaque)
        );
        let project = format!("ADS_API_TOKEN: {opaque}\n");
        assert_eq!(
            super::redact_file_text(&project, false),
            project,
            "a project config is source, not a secret-bearing file"
        );
    }

    #[test]
    fn masks_registered_vault_values_exactly() {
        let secret = "vault-opaque-value-9f8e7d6c5b4a";
        hermes_config::vault::register_secret_value_for("redact-test-scope", secret);
        // register under active/default scope via direct global scope too
        hermes_config::vault::register_secret_value(secret);
        let out = redact(&format!("tool output echoed {secret} raw"), true);
        assert!(!out.contains(secret), "{out}");
        assert!(out.contains("«redacted-vault-secret»"), "{out}");
        assert_eq!(redact("ordinary output", true), "ordinary output");
        hermes_config::vault::clear_all_secret_values();
    }
}
