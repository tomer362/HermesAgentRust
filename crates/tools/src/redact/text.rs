//! Free-text credential redaction for display boundaries (upstream
//! `agent/redact.py::redact_sensitive_text(force=True)`): private-key blocks, vendor-prefixed
//! tokens, ENV / JSON / CLI-flag assignments with upstream's keyword and opaque-value gates,
//! bearer headers, database and URL userinfo passwords.
//!
//! Ported passes: private-key blocks, vendor prefixes, ENV / JSON / CLI-flag assignments,
//! Authorization / secret-header / cookie headers, Telegram, Zhipu and Discord tokens, database
//! URL, DB query-password, webhook and bare-token URL credentials, userinfo passwords,
//! keyword/value connection strings (ADO.NET / ODBC / libpq), JWTs and the force-only
//! `NAME=user:pass` and `//user:pass@host` shapes.
//!
//! Not ported (no caller needs them for command-text display): the vault and secret-source
//! registries, the YAML / spaced-config / dotted-config / Python-repr / credential-store /
//! labelled-field / cookie-assignment assignment passes, PGP / PuTTY / base64-PEM key formats,
//! control-character-split token masking, the Webapp sign-in link and Signal phone passes, the
//! `redact_url_credentials` strict URL pass and form-body pass, `file_read` / `code_file` /
//! `secret_file` modes, Telegram's escape-spelling boundaries, Azure `AccountKey` keys, and the
//! `$(secret-reader ...)` / Helm-template reference forms in `is_reference_value`.

use std::sync::LazyLock;

use regex::{Captures, Regex};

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
static CLI_FLAG: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)(^|[^\w\-)}}\]])((?:--|-){FLAG_NAMES})(\s*=|\s+)("(?:\\.|[^"\\]){{1,512}}"|'[^']{{1,512}}'|\S+)"#
    ))
});
static DOCKER_LOGIN_P: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"\b((?:docker|podman|nerdctl)\s+login\b[^\n;|&]*?\s-p\s*)("(?:\\.|[^"\\]){1,512}"|'[^']{1,512}'|\S+)"#,
    )
});
static BEARER: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b(bearer\s+)([A-Za-z0-9._~+/=\-]{8,})"));
static JSON_FIELD: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)("[A-Za-z0-9_\-]*(?:api_?key|token|secret|password|passwd|credential|authorization|private_?key|access_?key)[A-Za-z0-9_\-]*")\s*:\s*"([^"]+)""#,
    )
});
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

fn is_marker(value: &str) -> bool {
    value == "***" || value.starts_with("«redacted") || value.starts_with("[REDACTED")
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

fn has_secret_keyword(key: &str) -> bool {
    let lower = key.to_lowercase();
    password_key(key)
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
fn strong_key(key: &str) -> bool {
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
    })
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
    if ENV_LOOKUP.is_match(value) || is_marker(value) {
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
    password || strong_key(key) || looks_opaque(value)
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
static TELEGRAM: LazyLock<Regex> =
    LazyLock::new(|| re(r"(^|[^A-Za-z_\d])(bot)?(\d{8,}):([-A-Za-z0-9_]{30,})"));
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
static HEADER_INLINE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)({SECRET_HEADERS}[ \t]*:[ \t]*)([^\s"';&|<>()`\\]+)"#
    ))
});
static HEADER_QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)((?:^|[ \t])(?:-H[ \t]*|-H=|--header[ \t]+|--header=)["'])({SECRET_HEADERS}:[ \t]*)([^"'\r\n]+)(["'])"#
    ))
});
static COOKIE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?im)(^[ \t]*(?:[<>][ \t]+)?(?:Set-)?Cookie:[ \t]*)([!#$%&'*+\-.^_`|~0-9A-Za-z]+=[^\r\n]*)",
    )
});
static COOKIE_QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)((?:^|[ \t])(?:-H[ \t]*|-H=|--header[ \t]+|--header=)["'](?:Set-)?Cookie:[ \t]*)([!#$%&'*+\-.^_`|~0-9A-Za-z]+=[^"'\r\n]*)(["'])"#,
    )
});
static COOKIE_INLINE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)(\b(?:Set-)?Cookie:[ \t]*)([!#$%&'*+\-.^_`|~0-9A-Za-z]+=(?:"[^"\r\n]*"|[^\s;\\"'`]*)(?:;[ \t]*[!#$%&'*+\-.^_`|~0-9A-Za-z]+=(?:"[^"\r\n]*"|[^\s;\\"'`]*))*)"#,
    )
});
static AUTH_HEADER: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)((?:Proxy-)?Authorization:\s*)(`?[A-Za-z][\w.+-]*\s+)?([^\s"']+)"#));
static REFERENCE_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^(?:\\?\$\{[A-Za-z_][\w.:$-]*\}|\$[A-Z_][A-Z0-9_]*|\$env:[A-Za-z_]\w*|\{[A-Za-z_][\w.]*\}|%(?:\([A-Za-z_]\w*\))?s|%[A-Z_][A-Z0-9_]*%|(?:\$env|process\.env|import\.meta\.env)\.[A-Za-z_]\w*|\{\{[^{}]*\}\}|<[A-Za-z][\w.-]*>)[`)\]},;]*$",
    )
});
static MASKED_VALUE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(?:\*{3}|«redacted(?::[^»\s]*|-secret)»|\[REDACTED\])(?:\s|$)"));

/// Upstream `is_reference_value` (variable references and placeholders, not credentials).
fn is_reference_value(value: &str) -> bool {
    REFERENCE_VALUE.is_match(value.trim().trim_matches(['"', '\'']))
}

fn header_line(captures: &Captures<'_>) -> String {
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
    let mut text = HEADER_LINE.replace_all(text, header_line).into_owned();
    text = HEADER_QUOTED
        .replace_all(&text, |c: &Captures<'_>| {
            if is_reference_value(&c[3]) {
                c[0].to_owned()
            } else {
                format!("{}{}***{}", &c[1], &c[2], &c[4])
            }
        })
        .into_owned();
    text = HEADER_INLINE
        .replace_all(&text, |c: &Captures<'_>| {
            if is_reference_value(&c[2]) || MASKED_VALUE.is_match(&c[2]) {
                c[0].to_owned()
            } else {
                format!("{}***", &c[1])
            }
        })
        .into_owned();
    text = COOKIE_LINE.replace_all(&text, header_line).into_owned();
    text = COOKIE_QUOTED
        .replace_all(&text, |c: &Captures<'_>| format!("{}***{}", &c[1], &c[3]))
        .into_owned();
    COOKIE_INLINE
        .replace_all(&text, |c: &Captures<'_>| format!("{}***", &c[1]))
        .into_owned()
}

fn redact_authorization(text: &str) -> String {
    if !text.to_lowercase().contains("uthorization") {
        return text.to_owned();
    }
    AUTH_HEADER
        .replace_all(text, |c: &Captures<'_>| {
            let value = &c[3];
            // A scheme word with no token after it is not a credential.
            if c.get(2).is_none() && AUTH_SCHEMES.contains(&value.to_lowercase().as_str()) {
                return c[0].to_owned();
            }
            if is_reference_value(value) {
                return c[0].to_owned();
            }
            format!(
                "{}{}{}",
                &c[1],
                c.get(2).map_or("", |m| m.as_str()),
                mask_token(value)
            )
        })
        .into_owned()
}

fn redact_telegram(text: &str) -> String {
    TELEGRAM
        .replace_all(text, |c: &Captures<'_>| {
            format!(
                "{}{}{}:***",
                &c[1],
                c.get(2).map_or("", |m| m.as_str()),
                &c[3]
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

/// Upstream `_redact_url_credentials` (`code_file=False`): DB connection-string passwords,
/// DB URL query passwords, incoming-webhook secrets, bare-token and `user:pass` userinfo.
fn redact_url_credentials(text: &str, file_read: bool) -> String {
    let mut text = DB_CONNSTR
        .replace_all(text, |c: &Captures<'_>| {
            // Password-only docs URLs (`redis://:<password>@`) keep their placeholder.
            if c[1].ends_with("://:") && DSN_PLACEHOLDER.is_match(&c[2]) {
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

static YAML_ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?im)^([ \t]*(?:[0-9]+(?:[|:\-]|\t)[ \t]*)?",
        r"[A-Za-z0-9_.\-]*(?:api[ _.\-]?key|token|secret|passwd|password|credential|auth)[A-Za-z0-9_.\-]*+)",
        r"(:[ \t]+)",
        r#"("(?:\\.|[^"\\\r\n])*"|'(?:''|[^'\r\n])*'|['"][^\r\n]*|[^\s&]+)"#,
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

static NPM_AUTH: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?m)(:_(?:authToken|auth|password)[ \t]*=[ \t]*)(?:"?\$\{\w+\??\}"?[ \t\r]*$)?(\S(?:[^\r\n]*\S)?)"#,
    )
});
static INI_ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?im)^([ \t]*(?:[0-9]+(?:[|:\-]|\t)[ \t]*)?[A-Za-z0-9_.\-]*(?:api[ _.\-]?key|token|secret|passwd|password|credential|auth)[A-Za-z0-9_.\-]*+)[ \t]*[=:][ \t]*(\S(?:[^\r\n]*\S)?)",
    )
});
static PGPASS_LINE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?m)^([ \t]*(?:[0-9]+(?:[|:\-]|\t)[ \t]*)?(?:[^:\s=#]*:){2}(?:[^:\s]*:){2})(\S[^\r\n]*)")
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
            if value.starts_with("${") || value.starts_with("«redacted") || value == "***" {
                return c[0].to_owned();
            }
            format!("{}{}", &c[1], mask(value.trim_matches(['"', '\''])))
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

fn redact_kv_line(line: &str) -> String {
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

fn redact_kv_connection_strings(text: &str) -> String {
    text.split_inclusive('\n').map(redact_kv_line).collect()
}

/// Redact credential-shaped text. `force` mirrors upstream's `force=True` (the safety-boundary
/// mode): it additionally masks scheme-less `//user:password@host` network paths.
pub fn redact_sensitive_text(text: &str, force: bool) -> String {
    redact_impl(text, force, false, false, false)
}

/// Redact file content returned to the agent (`file_read=True`): prefix-matched
/// credentials become a non-reusable sentinel and source/config assignments are
/// left alone unless the source is classified as secret-bearing.
pub fn redact_file_text(text: &str, secret_file: bool) -> String {
    redact_impl(text, false, false, true, secret_file)
}

fn redact_impl(
    text: &str,
    force: bool,
    code_file: bool,
    file_read: bool,
    secret_file: bool,
) -> String {
    if text.is_empty() {
        return String::new();
    }
    let code_file = (code_file || file_read) && !secret_file;
    let file_mask = file_mask();
    let reusable: Masker = Box::new(reusable_mask);
    let masker: &Masker = if file_read { &file_mask } else { &reusable };
    let mut text = PRIVATE_KEY
        .replace_all(text, super::PRIVATE_KEY_MARKER)
        .into_owned();
    text = AGE_KEY
        .replace_all(&text, super::PRIVATE_KEY_MARKER)
        .into_owned();
    text = super::provider_tokens::mask(&text).into_owned();
    if secret_file {
        text = redact_credential_store(&text, masker);
    }
    if !code_file {
        if text.contains('=') {
            text = ENV_UPPER
                .replace_all(&text, |c: &Captures<'_>| assignment(c, true, masker))
                .into_owned();
            if !text.contains("://") {
                text = ENV_LOWER
                    .replace_all(&text, |c: &Captures<'_>| assignment(c, true, masker))
                    .into_owned();
            }
        }
        if text.contains(':') && !text.contains("://") {
            text = redact_yaml_assignments(&text, masker);
        }
    }
    if text.contains('-') {
        let flag = |c: &Captures<'_>| {
            let value = &c[4];
            if is_marker(value.trim_matches(['"', '\''])) {
                return c[0].to_owned();
            }
            format!(
                "{}{}{}{}",
                &c[1],
                &c[2],
                &c[3],
                masker(value.trim_matches(['"', '\'']))
            )
        };
        text = CLI_FLAG.replace_all(&text, flag).into_owned();
        text = DOCKER_LOGIN_P
            .replace_all(&text, |c: &Captures<'_>| {
                format!("{}{}", &c[1], masker(&c[2]))
            })
            .into_owned();
    }
    text = BEARER
        .replace_all(&text, |c: &Captures<'_>| {
            if is_marker(&c[2]) {
                c[0].to_owned()
            } else {
                format!("{}{}", &c[1], mask_token(&c[2]))
            }
        })
        .into_owned();
    if !code_file && text.contains(':') && text.contains('"') {
        text = JSON_FIELD
            .replace_all(&text, |c: &Captures<'_>| {
                if should_redact(&c[1], &c[2], false)
                    || (has_secret_keyword(&c[1].replace('"', ""))
                        && !is_marker(&c[2])
                        && !is_placeholder(&c[2]))
                {
                    format!("{}: \"{}\"", &c[1], masker(&c[2]))
                } else {
                    c[0].to_owned()
                }
            })
            .into_owned();
    }
    if force && text.contains('=') {
        text = redact_basic_pairs(&text);
    }
    text = redact_authorization(&text);
    if text.contains(':') {
        text = redact_headers(&text);
        text = redact_telegram(&text);
    }
    if text.contains("://") {
        text = redact_url_credentials(&text, file_read);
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
    if KV_GATE.is_match(&text) {
        text = redact_kv_connection_strings(&text);
    }
    if text.contains("eyJ") {
        text = JWT
            .replace_all(&text, |c: &Captures<'_>| mask_token(&c[0]))
            .into_owned();
    }
    if text.contains('.') {
        text = redact_zhipu(&text, masker);
        text = redact_discord(&text, masker);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::redact_sensitive_text as redact;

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
}
