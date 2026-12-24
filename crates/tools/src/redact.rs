use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

mod provider_tokens;
mod text;

pub use text::{
    is_secret_field_name, redact_code_output, redact_file_text, redact_sensitive_text,
    redact_sensitive_text_options,
};

pub const PRIVATE_KEY_MARKER: &str = "[REDACTED PRIVATE KEY]";

const SECRET_FILE_BASENAMES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.development",
    ".env.production",
    ".env.test",
    ".env.staging",
    ".envrc",
    ".bashrc",
    ".bash_profile",
    ".bash_login",
    ".profile",
    ".zshrc",
    ".zprofile",
    ".zlogin",
    ".zshenv",
    ".netrc",
    "_netrc",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
];

/// Upstream `_is_secret_file_arg`: env files, shell rc files, credential-store
/// basenames, `.aws/credentials|config`, and `config.yaml` under a Hermes home.
pub fn is_secret_file_path(path: &str) -> bool {
    let normalized = path.trim_matches(['"', '\'']).replace('\\', "/");
    let parts: Vec<String> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let Some(basename) = parts.last() else {
        return false;
    };
    if SECRET_FILE_BASENAMES.contains(&basename.as_str()) {
        return true;
    }
    let length = parts.len();
    if length >= 2
        && parts[length - 2] == ".aws"
        && matches!(basename.as_str(), "credentials" | "config")
    {
        return true;
    }
    let config_copy = basename == "config.yaml"
        || basename.starts_with("config.yaml.good.")
        || basename.starts_with("config.yaml.corrupt.");
    if !config_copy {
        return false;
    }
    if parts[..length - 1].iter().any(|part| part == ".hermes") {
        return true;
    }
    for variable in ["HERMES_HOME", "HOME", "USERPROFILE"] {
        if let Ok(home) = std::env::var(variable) {
            let home = home.replace('\\', "/").trim_end_matches('/').to_owned();
            let home_lower = home.to_ascii_lowercase();
            if !home_lower.is_empty()
                && normalized
                    .to_ascii_lowercase()
                    .starts_with(&format!("{home_lower}/"))
            {
                let under_home = &normalized[home.len() + 1..];
                let depth = under_home
                    .split('/')
                    .filter(|part| !part.is_empty())
                    .count();
                if depth == 1 {
                    return true;
                }
                if parts.iter().any(|part| part == "hermes") {
                    return true;
                }
            }
        }
    }
    false
}

static KEY_DELIMITER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----(BEGIN|END)(?:[A-Z ]*PRIVATE KEY| PGP PRIVATE KEY BLOCK)-----")
        .expect("private key delimiter regex")
});

#[derive(Default)]
pub struct PrivateKeyBlocks {
    inside: bool,
}

pub enum KeyLine {
    Ordinary,
    Beginning,
    Covered,
}

impl PrivateKeyBlocks {
    /// Observe every original line so a page or search cannot expose the middle of a key.
    pub fn observe(&mut self, line: &str) -> KeyLine {
        let covered = self.inside;
        let mut began = false;
        if line.contains("PRIVATE KEY") {
            for delimiter in KEY_DELIMITER.captures_iter(line) {
                self.inside = &delimiter[1] == "BEGIN";
                began |= self.inside;
            }
        }
        if covered {
            KeyLine::Covered
        } else if began {
            KeyLine::Beginning
        } else {
            KeyLine::Ordinary
        }
    }
}

static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^[ \t]*(?:[<>][ \t]+)?",
        r"(?P<name>(?:Proxy-)?Authorization|(?:Set-)?Cookie|x-api-key|x-goog-api-key|",
        r"api-key|apikey|x-api-token|x-auth-token|x-access-token)[ \t]*:[ \t]*",
    ))
    .expect("HTTP header regex")
});
static COOKIE_PAIR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[!#$%&'*+\-.^_\x60|~0-9A-Za-z]+=").expect("cookie pair regex"));
static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\A(?:\$[A-Z_][A-Z0-9_]*|\$env:[A-Za-z_]\w*|\$\{(?:env:)?[A-Za-z_$][\w$]*(?:\.[A-Za-z_$][\w$]*)*\}|",
        r"\{[A-Za-z_][\w.]*\}|<[A-Za-z][\w.-]*>|%[A-Z_][A-Z0-9_]*%|%s)\z",
    ))
    .expect("credential reference regex")
});
static AUTH_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\A(\x60?[A-Za-z][\w.+-]*[ \t]+)?([^\s"']+)"#).expect("authorization value regex")
});

pub fn file_line(line: &str) -> Cow<'_, str> {
    let tokens = provider_tokens::mask(line);
    match http_header(&tokens) {
        Cow::Owned(header) => Cow::Owned(header),
        Cow::Borrowed(_) => tokens,
    }
}

/// Mask literal credentials on a raw HTTP header line.
fn http_header(line: &str) -> Cow<'_, str> {
    if !line.contains(':') {
        return Cow::Borrowed(line);
    }
    let Some(header) = HEADER.captures(line) else {
        return Cow::Borrowed(line);
    };
    let prefix = header.get(0).expect("whole header match").as_str();
    let name = header["name"].to_ascii_lowercase();
    let payload = &line[prefix.len()..];
    let value = payload.strip_suffix('\r').unwrap_or(payload);
    if value.is_empty() || REFERENCE.is_match(value.trim()) {
        return Cow::Borrowed(line);
    }
    let suffix = &payload[value.len()..];
    let replacement = match name.as_str() {
        "authorization" | "proxy-authorization" => redact_authorization(value),
        "cookie" | "set-cookie" if !COOKIE_PAIR.is_match(value) => None,
        _ => Some("***".to_owned()),
    };
    replacement.map_or(Cow::Borrowed(line), |replacement| {
        Cow::Owned(format!("{prefix}{replacement}{suffix}"))
    })
}

fn redact_authorization(value: &str) -> Option<String> {
    let captures = AUTH_VALUE.captures(value)?;
    let prefix = captures.get(1).map_or("", |scheme| scheme.as_str());
    let token = captures.get(2)?;
    let unpunctuated = token
        .as_str()
        .trim_end_matches(['`', ')', ']', ',', '.', ';', ':', '!', '?']);
    if REFERENCE.is_match(token.as_str())
        || matches!(
            unpunctuated.to_ascii_lowercase().as_str(),
            "bearer" | "basic" | "bot" | "token" | "digest" | "negotiate" | "ntlm" | "oauth"
        )
    {
        return None;
    }
    Some(format!(
        "{prefix}{}{}",
        mask_token(token.as_str()),
        &value[token.end()..]
    ))
}

fn mask_token(token: &str) -> String {
    let mut head = String::new();
    let mut tail = ['\0'; 4];
    let tail_slots = tail.len();
    let mut count = 0;
    for character in token.chars().filter(|character| {
        !character.is_control()
            && !matches!(
                character,
                '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}'
            )
    }) {
        if count < 6 {
            head.push(character);
        }
        tail[count % tail_slots] = character;
        count += 1;
    }
    if count == 0 {
        return String::new();
    }
    if count < 18 {
        return "***".to_owned();
    }
    head.push_str("...");
    head.extend((count..count + tail_slots).map(|index| tail[index % tail_slots]));
    head
}

/// Redact model-facing child summary/error strings and nested trace metadata in a
/// `delegate_task` result object. Mirrors upstream `redact_child_result` for the fields this
/// port returns: accounting/host-owned metadata is preserved, child-produced values are scrubbed
/// recursively (tool traces, targets, schema errors, nested batch results).
pub fn redact_sensitive_value(value: &mut serde_json::Value) {
    if let Some(results) = value
        .get_mut("results")
        .and_then(serde_json::Value::as_array_mut)
    {
        for entry in results {
            redact_child_entry(entry);
        }
    } else if value.get("summary").is_some() || value.get("error").is_some() {
        redact_child_entry(value);
    }
}

fn redact_child_entry(entry: &mut serde_json::Value) {
    let Some(object) = entry.as_object_mut() else {
        redact_child_value(entry);
        return;
    };
    let original_summary = object
        .get("summary")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    for (key, value) in object.iter_mut() {
        if matches!(
            key.as_str(),
            "task_index" | "model" | "group" | "_child_role" | "status" | "exit_reason" | "subagent_id"
        ) {
            continue;
        }
        if matches!(key.as_str(), "summary" | "error" | "schema_note") {
            if let Some(text) = value.as_str() {
                *value = serde_json::Value::String(redact_sensitive_text(text, false));
            }
        } else if matches!(key.as_str(), "schema_errors") {
            redact_child_value(value);
        } else if matches!(
            key.as_str(),
            "tool_trace" | "live_transcript" | "tokens" | "cost_usd" | "cost_status"
                | "schema_valid" | "schema_retries" | "truncated" | "api_calls"
                | "duration_seconds"
        ) {
            redact_child_value(value);
        } else {
            redact_child_value(value);
        }
    }
    let changed = original_summary.as_deref()
        != object
            .get("summary")
            .and_then(serde_json::Value::as_str);
    if changed && object.get("schema_valid") == Some(&serde_json::Value::Bool(true)) {
        object.insert("schema_valid".to_owned(), serde_json::Value::Bool(false));
        object.remove("schema_errors");
        object.remove("schema_note");
        object.insert(
            "schema_errors".to_owned(),
            serde_json::json!(["The redacted summary has not been validated against the original output_schema."]),
        );
        object.insert(
            "schema_note".to_owned(),
            serde_json::Value::String(
                "Secret redaction changed the delivered summary; do not treat it as validated output."
                    .to_owned(),
            ),
        );
    } else if changed {
        object.remove("schema_errors");
    }
}

fn redact_child_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => {
            *text = redact_sensitive_text(text, false);
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_child_value(item);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if is_secret_field_name(key) {
                    if let Some(text) = item.as_str() {
                        *item = serde_json::Value::String(redact_sensitive_text(
                            &serde_json::json!({ key: text }).to_string(),
                            false,
                        ));
                    } else {
                        redact_child_value(item);
                    }
                } else {
                    redact_child_value(item);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::http_header;

    #[test]
    fn masks_literal_headers_and_preserves_references_and_prose() {
        for (line, redacted) in [
            (
                "Authorization: Bearer DemoOpaque1234567890\r",
                "Authorization: Bearer DemoOp...7890\r",
            ),
            (
                "pRoXy-AuthoriZation: Basic short",
                "pRoXy-AuthoriZation: Basic ***",
            ),
            ("x-api-key: synthetic value", "x-api-key: ***"),
            ("Set-Cookie: sid=synthetic; Path=/", "Set-Cookie: ***"),
            (
                "Authorization: Bearer ${DEMO_KEY}",
                "Authorization: Bearer ${DEMO_KEY}",
            ),
            ("Authorization: Basic", "Authorization: Basic"),
            ("x-api-key: $DEMO_KEY", "x-api-key: $DEMO_KEY"),
            ("Cookie: browser feature", "Cookie: browser feature"),
        ] {
            assert_eq!(http_header(line), redacted);
        }
    }
}
