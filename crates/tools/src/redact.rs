use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

mod approval;
mod control_split;
mod debug;
mod egress;
mod plugin_patterns;
mod provider_tokens;
mod references;
mod structured;
mod text;

pub use approval::{redact_approval_display, sanitize_command_for_display};
pub use debug::redact_debug_support_text;
pub use egress::{
    REDACTION_UNAVAILABLE, command_reads_secret_file, is_env_dump_command, redact_derived_text,
    redact_for_egress, redact_log_urls, redact_terminal_output,
};
pub use plugin_patterns::{
    PluginPatternFallbackMatcher, register_redaction_patterns, reset_plugin_redaction_patterns,
    set_plugin_redaction_fallback, unregister_redaction_patterns,
};
pub use structured::{redact_structured, redact_structured_with};
pub use text::{
    RedactOptions, is_secret_field_name, redact_code_output, redact_file_text,
    redact_sensitive_text, redact_sensitive_text_full, redact_sensitive_text_options,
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

/// Storage-boundary redactor for persisted assistant reasoning mirrors, gated by the
/// profile's `security.redact_secrets` / `HERMES_REDACT_SECRETS` preference. Uses the same
/// upstream `redact_sensitive_text` defaults (force off, vault values always scrubbed).
pub fn reasoning_redactor_for_profile(
    root: &Path,
) -> hermes_runtime::reliability::ReasoningRedactor {
    let policy = hermes_config::redaction::RedactionPolicy::for_profile_cached(root);
    std::sync::Arc::new(move |text: &str| {
        redact_sensitive_text_full(
            text,
            RedactOptions {
                redact_enabled: policy.redact_secrets,
                ..RedactOptions::default()
            },
        )
    })
}

/// Upstream `_is_secret_file_arg`: env files, shell rc files, credential-store
/// basenames, `.aws/credentials|config`, and `config.yaml` under a Hermes home.
pub fn is_secret_file_path(path: &str) -> bool {
    let mut normalized = path.trim_matches(['"', '\'']).replace('\\', "/");
    let mut hermes_home = false;
    for prefix in ["$HERMES_HOME/", "${HERMES_HOME}/"] {
        if let Some(rest) = normalized.strip_prefix(prefix) {
            normalized = rest.to_owned();
            hermes_home = true;
            break;
        }
    }
    for prefix in ["$HOME/", "${HOME}/"] {
        if let Some(rest) = normalized.strip_prefix(prefix) {
            normalized = rest.to_owned();
            break;
        }
    }
    if normalized.contains('$') {
        return false;
    }
    let parts: Vec<String> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .map(|part| part.to_ascii_lowercase().replace('ſ', "s"))
        .collect();
    let Some(basename) = parts.last() else {
        return false;
    };
    if SECRET_FILE_BASENAMES.contains(&basename.as_str()) {
        return true;
    }
    let length = parts.len();
    if length >= 2
        && matches!(parts[length - 2].as_str(), ".aws")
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
    if hermes_home || parts[..length - 1].iter().any(|part| part == ".hermes") {
        return true;
    }
    if let Some(active) = hermes_config::credentials::active_root() {
        let root = active
            .canonicalize()
            .unwrap_or_else(|_| active.clone())
            .to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_ascii_lowercase();
        let target = normalized.to_ascii_lowercase();
        if !root.is_empty() && (target == root || target.starts_with(&format!("{root}/"))) {
            return true;
        }
        // Named profile homes sit under `<root>/profiles/<name>`.
        let hermes_root = if active
            .parent()
            .and_then(|parent| parent.file_name())
            .is_some_and(|name| name == "profiles")
        {
            active
                .parent()
                .and_then(|parent| parent.parent())
                .map(|root| root.to_path_buf())
        } else {
            Some(active.clone())
        };
        if let Some(hermes_root) = hermes_root {
            let root_lower = hermes_root
                .canonicalize()
                .unwrap_or(hermes_root)
                .to_string_lossy()
                .replace('\\', "/")
                .trim_end_matches('/')
                .to_ascii_lowercase();
            if !root_lower.is_empty()
                && (target == root_lower || target.starts_with(&format!("{root_lower}/")))
            {
                return true;
            }
        }
    }
    for variable in ["HERMES_HOME", "HOME", "USERPROFILE"] {
        if let Ok(home) = std::env::var(variable) {
            let home = home.replace('\\', "/").trim_end_matches('/').to_owned();
            let home_lower = home.to_ascii_lowercase();
            let target = normalized.to_ascii_lowercase();
            if !home_lower.is_empty() && target.starts_with(&format!("{home_lower}/")) {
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

const BLOCKED_PROJECT_ENV_BASENAMES: [&str; 7] = [
    ".env",
    ".env.local",
    ".env.development",
    ".env.production",
    ".env.test",
    ".env.staging",
    ".envrc",
];

const READ_DENIED_EXACT_FILES: [&str; 22] = [
    "auth.json",
    "auth.json.corrupt",
    "auth.lock",
    ".anthropic_oauth.json",
    ".env",
    ".op.env",
    "webhook_subscriptions.json",
    "auth/google_oauth.json",
    "google_token.json",
    "google_client_secret.json",
    "google_oauth_pending.json",
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
    "cache/bws_cache.json",
    "cache/bws_cache.enc.json",
    "cache/op_cache.json",
    "runtime/photon-sidecar.json",
    "state.db",
    "sessions",
    "browser-profile",
];

const READ_DENIED_DIRS: [&str; 14] = [
    "mcp-tokens",
    "vault",
    "browser-profile",
    "webapp",
    "pairing",
    "platforms/pairing",
    "whatsapp/session",
    "platforms/whatsapp/session",
    "matrix/store",
    "platforms/matrix/store",
    "backend_migration",
    "sessions",
    "state.db",
    "skills/.hub",
];

fn fold_name(name: &str) -> String {
    name.to_lowercase().replace('ſ', "s")
}

fn is_project_env_basename(name: &str) -> bool {
    let folded = fold_name(name);
    BLOCKED_PROJECT_ENV_BASENAMES.contains(&folded.as_str())
}

/// Upstream `get_read_block_error` project-env refusal (shared by read_file and media denial).
pub fn project_env_refusal(raw: &str) -> Option<String> {
    let normalized = raw.trim_matches(['"', '\'']).replace('\\', "/");
    let name = normalized.rsplit('/').next().unwrap_or("");
    if !is_project_env_basename(name) {
        return None;
    }
    Some(format!(
        "Access denied: {raw} is a secret-bearing environment file and cannot be read to prevent credential leakage. If you need to check the file structure, read .env.example instead. (Defense-in-depth — not a security boundary; the terminal tool can still bypass.)"
    ))
}

fn hermes_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut add = |path: PathBuf| {
        let resolved = path.canonicalize().unwrap_or(path);
        if !roots.contains(&resolved) {
            roots.push(resolved);
        }
    };
    if let Some(active) = hermes_config::credentials::active_root() {
        add(active.clone());
        if active
            .parent()
            .and_then(|parent| parent.file_name())
            .is_some_and(|name| name == "profiles")
            && let Some(root) = active.parent().and_then(|parent| parent.parent())
        {
            add(root.to_path_buf());
        }
    }
    if let Ok(home) = std::env::var("HERMES_HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            add(PathBuf::from(trimmed));
        }
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            add(PathBuf::from(trimmed).join(".hermes"));
        }
    }
    roots
}

fn denied_relative(relative: &str) -> Option<&'static str> {
    let lower = relative.replace('\\', "/").to_lowercase();
    let lower = lower.trim_start_matches('/');
    if READ_DENIED_EXACT_FILES.contains(&lower) {
        return Some("credential");
    }
    for (dir, kind) in READ_DENIED_DIRS.iter().map(|dir| {
        (
            *dir,
            if *dir == "skills/.hub" {
                "hub"
            } else if *dir == "vault" {
                "vault"
            } else if *dir == "webapp" {
                "webapp"
            } else if *dir == "browser-profile" {
                "browser"
            } else if *dir == "mcp-tokens" {
                "tokens"
            } else {
                "credential"
            },
        )
    }) {
        if lower == dir || lower.starts_with(&format!("{dir}/")) {
            return Some(kind);
        }
    }
    None
}

fn read_block_message(raw: &str, kind: &str) -> String {
    let suffix =
        " (Defense-in-depth — not a security boundary; the terminal tool can still bypass.)";
    let reason = match kind {
        "vault" => {
            "is inside the Hermes credential vault (encrypted secrets + local key) and cannot be read directly (browser_vault resolves them server-side)."
        }
        "webapp" => {
            "is a Hermes Webapp sign-in file (the browser credential or its sign-in records) and cannot be read directly."
        }
        "browser" => {
            "is inside the Hermes real-profile browser snapshot (copied cookies/logins) and cannot be read directly."
        }
        "tokens" => "is a Hermes MCP token file and cannot be read directly.",
        "hub" => {
            "is an internal Hermes cache file and cannot be read directly to prevent prompt injection. Use the skills_list or skill_view tools instead."
        }
        _ => {
            "is a Hermes credential store and cannot be read directly. Provider tools consume these credentials through internal channels."
        }
    };
    format!("Access denied: {raw} {reason}{suffix}")
}

/// Upstream `agent.file_safety.get_read_block_error`: refuse project `.env*` files anywhere
/// and Hermes credential stores/vault/webapp/browser-profile/MCP token paths under the active
/// Hermes home/root/profile homes.
pub fn read_block_error(raw: &str, path: &Path) -> Option<String> {
    if let Some(error) = project_env_refusal(raw) {
        return Some(error);
    }
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if let Some(name) = resolved.file_name().and_then(|name| name.to_str())
        && is_project_env_basename(name)
    {
        return Some(format!(
            "Access denied: {raw} is a secret-bearing environment file and cannot be read to prevent credential leakage. If you need to check the file structure, read .env.example instead. (Defense-in-depth — not a security boundary; the terminal tool can still bypass.)"
        ));
    }
    let roots = hermes_roots();
    for root in &roots {
        if let Ok(relative) = resolved.strip_prefix(root) {
            let relative = relative.to_string_lossy();
            if let Some(kind) = denied_relative(&relative) {
                return Some(read_block_message(raw, kind));
            }
        }
        // Also accept non-canonical paths (missing target leaf) lexically under the root.
        if let Ok(relative) = path.strip_prefix(root) {
            let relative = relative.to_string_lossy();
            if let Some(kind) = denied_relative(&relative) {
                return Some(read_block_message(raw, kind));
            }
        }
    }
    // Any path that names a `.hermes` home or a `profiles/<name>` home: check the suffix after it.
    let text = resolved.to_string_lossy().replace('\\', "/");
    if let Some(marker) = text.to_lowercase().rfind("/.hermes/") {
        let rest = &text[marker + "/.hermes/".len()..];
        let rest = rest
            .strip_prefix("profiles/")
            .and_then(|after| after.split_once('/').map(|(_, rest)| rest))
            .unwrap_or(rest);
        if let Some(kind) = denied_relative(rest) {
            return Some(read_block_message(raw, kind));
        }
    }
    None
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
static AUTH_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\A(\x60?[A-Za-z][\w.+-]*[ \t]+)?(\$\([^)\r\n]*\)|[^\s"']+)"#)
        .expect("authorization value regex")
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
    if value.is_empty() || references::is_reference_value(value.trim()) {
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
    if references::is_reference_value(token.as_str())
        || (token.as_str().starts_with("$(") && references::reference_at(value, token.start()))
        || references::reference_at(value, token.start())
        || matches!(
            unpunctuated.to_ascii_lowercase().as_str(),
            "bearer" | "basic" | "bot" | "token" | "digest" | "negotiate" | "ntlm" | "oauth"
        )
    {
        return None;
    }
    let masked = if token.as_str().starts_with("$(") {
        "***".to_owned()
    } else {
        mask_token(token.as_str())
    };
    Some(format!("{prefix}{masked}{}", &value[token.end()..]))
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
            "task_index"
                | "model"
                | "group"
                | "_child_role"
                | "status"
                | "exit_reason"
                | "subagent_id"
        ) {
            continue;
        }
        if matches!(key.as_str(), "summary" | "error" | "schema_note") {
            if let Some(text) = value.as_str() {
                *value = serde_json::Value::String(redact_sensitive_text(text, false));
            }
        } else {
            redact_child_value(value);
        }
    }
    let changed =
        original_summary.as_deref() != object.get("summary").and_then(serde_json::Value::as_str);
    if changed && object.get("schema_valid") == Some(&serde_json::Value::Bool(true)) {
        object.insert("schema_valid".to_owned(), serde_json::Value::Bool(false));
        object.remove("schema_errors");
        object.remove("schema_note");
        object.insert(
            "schema_errors".to_owned(),
            serde_json::json!([
                "The redacted summary has not been validated against the original output_schema."
            ]),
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

    #[test]
    fn reasoning_redactor_gates_on_profile_preference() {
        let dir = tempfile::tempdir().unwrap();
        let secret = format!("ghp_{}", "A".repeat(36));
        let redactor = super::reasoning_redactor_for_profile(dir.path());
        let text = format!("token {secret} here");
        let redacted = redactor(&text);
        assert!(!redacted.contains(&secret), "{redacted}");
        std::fs::write(
            dir.path().join("config.yaml"),
            "security:\n  redact_secrets: false\n",
        )
        .unwrap();
        let off = super::reasoning_redactor_for_profile(dir.path());
        assert_eq!(off(&text), text);
    }
}
