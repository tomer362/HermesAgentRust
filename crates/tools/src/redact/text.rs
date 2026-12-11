//! Free-text credential redaction for display boundaries (upstream
//! `agent/redact.py::redact_sensitive_text(force=True)`): private-key blocks, vendor-prefixed
//! tokens, ENV / JSON / CLI-flag assignments with upstream's keyword and opaque-value gates,
//! bearer headers, database and URL userinfo passwords.
//!
//! Not ported: the vault/secret-source registries, the YAML / spaced-config / Python-repr /
//! credential-store / cookie / labelled-field passes, `file_read` sentinels and the
//! `redact_url_credentials` opt-in; those serve other surfaces, not command-text display.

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

fn assignment(captures: &Captures<'_>, check_keyword: bool) -> String {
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
    format!("{key}={quote}{}{quote}", mask_token(value))
}

/// Redact credential-shaped text. `force` mirrors upstream's `force=True` (the safety-boundary
/// mode): it additionally masks scheme-less `//user:password@host` network paths.
pub fn redact_sensitive_text(text: &str, force: bool) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut text = PRIVATE_KEY
        .replace_all(text, super::PRIVATE_KEY_MARKER)
        .into_owned();
    text = AGE_KEY
        .replace_all(&text, super::PRIVATE_KEY_MARKER)
        .into_owned();
    text = super::provider_tokens::mask(&text).into_owned();
    if text.contains('=') {
        text = ENV_UPPER
            .replace_all(&text, |c: &Captures<'_>| assignment(c, true))
            .into_owned();
        if !text.contains("://") {
            text = ENV_LOWER
                .replace_all(&text, |c: &Captures<'_>| assignment(c, true))
                .into_owned();
        }
    }
    if text.contains('-') {
        let flag = |c: &Captures<'_>| {
            let value = &c[4];
            if is_marker(value.trim_matches(['"', '\''])) {
                return c[0].to_owned();
            }
            format!("{}{}{}***", &c[1], &c[2], &c[3])
        };
        text = CLI_FLAG.replace_all(&text, flag).into_owned();
        text = DOCKER_LOGIN_P
            .replace_all(&text, |c: &Captures<'_>| format!("{}***", &c[1]))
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
    if text.contains(':') && text.contains('"') {
        text = JSON_FIELD
            .replace_all(&text, |c: &Captures<'_>| {
                if should_redact(&c[1], &c[2], false)
                    || (has_secret_keyword(&c[1].replace('"', ""))
                        && !is_marker(&c[2])
                        && !is_placeholder(&c[2]))
                {
                    format!("{}: \"{}\"", &c[1], mask_token(&c[2]))
                } else {
                    c[0].to_owned()
                }
            })
            .into_owned();
    }
    if text.contains("://") {
        text = DB_CONNSTR
            .replace_all(&text, |c: &Captures<'_>| {
                if is_placeholder(&c[2]) {
                    c[0].to_owned()
                } else {
                    format!("{}***{}", &c[1], &c[3])
                }
            })
            .into_owned();
    }
    if text.contains('@') {
        text = USERINFO
            .replace_all(&text, |c: &Captures<'_>| match c[2].split_once(':') {
                Some((user, password)) if !password.is_empty() && !is_placeholder(password) => {
                    format!("{}{user}:***@", &c[1])
                }
                _ => c[0].to_owned(),
            })
            .into_owned();
        if force {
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
}
