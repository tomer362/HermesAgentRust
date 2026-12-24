//! Model/remote-egress redaction helpers (`agent/redact.py`): terminal-output command policy,
//! strict archival log URLs, derived-summary scrubbing and the fail-closed egress scrub.

use std::sync::LazyLock;

use regex::Regex;

use super::text::{self, RedactOptions};

pub const REDACTION_UNAVAILABLE: &str = "[redaction-unavailable]";

const ENV_DUMP_COMMANDS: [&str; 5] = ["env", "printenv", "set", "export", "declare"];

const FILE_READ_COMMANDS: [&str; 17] = [
    "cat",
    "head",
    "tail",
    "type",
    "bat",
    "less",
    "more",
    "nl",
    "zcat",
    "tac",
    "view",
    "batcat",
    "grep",
    "awk",
    "sed",
    "get-content",
    "gc",
];

const PATTERN_FIRST_COMMANDS: [&str; 3] = ["grep", "awk", "sed"];

static PS_COLON_PARAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-[A-Za-z]+:(.+)").expect("PowerShell colon parameter regex"));
static BEARER_RESIDUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(Bearer[ \t]+)(\[[^\]]+\]|[A-Za-z0-9._~+/-]{20,}=*)")
        .expect("bearer residue regex")
});

/// Quote-aware pipeline/sequence splitting (`redact_command_segments.py`): split only on
/// unquoted `| ; &` so an `awk '{print $1; print $2}'` program or quoted `grep 'foo|bar'`
/// pattern stays one segment. Backslash is not an escape (Windows `C:\Users\...`).
fn command_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut buffer = String::new();
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        if let Some(active) = quote {
            buffer.push(ch);
            if ch == active {
                quote = None;
            }
            continue;
        }
        if matches!(ch, '\'' | '"') {
            quote = Some(ch);
            buffer.push(ch);
            continue;
        }
        if matches!(ch, '|' | ';' | '&') {
            let segment = buffer.trim();
            if !segment.is_empty() {
                segments.push(segment.to_owned());
            }
            buffer.clear();
            continue;
        }
        buffer.push(ch);
    }
    let segment = buffer.trim();
    if !segment.is_empty() {
        segments.push(segment.to_owned());
    }
    segments
}

/// Upstream `is_env_dump_command`: true if any pipeline/sequence segment starts with an
/// env-dump command token. Unrecognized commands fall back to the code-file path.
pub fn is_env_dump_command(command: Option<&str>) -> bool {
    let Some(command) = command else {
        return false;
    };
    for segment in command_segments(command) {
        let token = segment
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .trim_matches(['\'', '"']);
        if ENV_DUMP_COMMANDS.contains(&token) {
            return true;
        }
    }
    false
}

/// Upstream `_command_reads_secret_file`: true if a file-reading command to stdout names a
/// secret-bearing file (`.env`, shell rc, credential store, Hermes `config.yaml`).
pub fn command_reads_secret_file(command: Option<&str>) -> bool {
    let Some(command) = command else {
        return false;
    };
    for segment in command_segments(command) {
        let tokens: Vec<&str> = segment.split_whitespace().collect();
        let Some(first) = tokens.first() else {
            continue;
        };
        let reader = first
            .rsplit('/')
            .next()
            .unwrap_or(first)
            .to_ascii_lowercase();
        if !FILE_READ_COMMANDS.contains(&reader.as_str()) {
            continue;
        }
        let pattern_first = PATTERN_FIRST_COMMANDS.contains(&reader.as_str());
        let mut positional = Vec::new();
        for token in &tokens[1..] {
            if !token.starts_with('-') {
                positional.push((*token).to_owned());
                continue;
            }
            if !pattern_first
                && let Some(captures) = PS_COLON_PARAM.captures(token)
                && let Some(value) = captures.get(1)
            {
                positional.push(value.as_str().to_owned());
            }
        }
        if pattern_first && !positional.is_empty() {
            positional.remove(0);
        }
        if positional
            .iter()
            .any(|argument| crate::redact::is_secret_file_path(argument))
        {
            return true;
        }
    }
    false
}

/// Strict egress-boundary redaction of URL credentials for log-bound text (`redact_log_urls`).
pub fn redact_log_urls(text: &str) -> String {
    if text.is_empty() || !text.contains("://") {
        return text.to_owned();
    }
    text::redact_strict_urls(text)
}

/// Strictly scrub model-visible text derived from stored conversation data: summaries and
/// search metadata can re-enter unrelated prompts, so force redaction and URL credentials.
pub fn redact_derived_text(text: &str) -> String {
    text::redact_sensitive_text_full(
        text,
        RedactOptions {
            force: true,
            redact_url_credentials: true,
            ..RedactOptions::default()
        },
    )
}

/// Single redaction policy for ALL terminal-output surfaces: the ENV/YAML-assignment pass runs
/// only when `command` is an env dump or reads a secret-bearing file; otherwise `code_file=True`
/// avoids false positives on source/config dumps. Diagnostic exception lines still get the
/// Python-repr pass.
pub fn redact_terminal_output(output: &str, command: Option<&str>, force: bool) -> String {
    if output.is_empty() {
        return String::new();
    }
    let secret_file = command_reads_secret_file(command);
    let code_file = !(secret_file || is_env_dump_command(command));
    let redacted = text::redact_sensitive_text_full(
        output,
        RedactOptions {
            force,
            code_file,
            secret_file,
            ..RedactOptions::default()
        },
    );
    if code_file && redacted.contains(':') && redacted.contains('\'') {
        return text::redact_python_diagnostic_repr_fields(&redacted);
    }
    redacted
}

/// Upstream `_BEARER_RESIDUE_RE` sweep: an opaque `Bearer <token>` with no vendor prefix.
fn sweep_bearer_residue(text: &str) -> String {
    if !text.to_ascii_lowercase().contains("earer") {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut position = 0usize;
    for found in BEARER_RESIDUE.find_iter(text) {
        if found.start() > 0 {
            let previous = text[..found.start()].chars().next_back();
            if previous.is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
                continue;
            }
        }
        out.push_str(&text[position..found.start()]);
        out.push_str("Bearer [redacted]");
        position = found.end();
    }
    if position == 0 {
        return text.to_owned();
    }
    out.push_str(&text[position..]);
    out
}

/// The one scrub for text leaving the process for a remote reader (chat platforms, A2A peers,
/// telemetry): `redact_sensitive_text(force=True)` plus a bearer sweep. Fails CLOSED: if the
/// redactor panics, the raw text is never returned. `urls=True` also masks credential-named
/// query params and URL userinfo; `keep_phone_numbers` skips only the E.164 pass.
pub fn redact_for_egress(text: &str, urls: bool, keep_phone_numbers: bool) -> String {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        text::redact_sensitive_text_full(
            text,
            RedactOptions {
                force: true,
                redact_url_credentials: urls,
                keep_phone_numbers,
                ..RedactOptions::default()
            },
        )
    }));
    let Ok(text) = outcome else {
        return REDACTION_UNAVAILABLE.to_owned();
    };
    sweep_bearer_residue(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_dump_and_secret_file_command_classifiers() {
        for command in [
            "printenv",
            "env",
            "env | grep API",
            "set",
            "export",
            "declare -x",
            "cat /tmp/x && printenv",
        ] {
            assert!(is_env_dump_command(Some(command)), "{command}");
        }
        for command in ["python app.py", "cat config.py", "printf 'TOKEN=x'", ""] {
            assert!(!is_env_dump_command(Some(command)), "{command}");
        }
        assert!(!is_env_dump_command(None));

        for command in [
            "cat .env",
            "cat .env.local",
            "cat .env.production",
            "cat .envrc",
            "head .env",
            "tail .env",
            "type .env",
            "nl .env",
            "bat .env",
            "cat -n .env",
            "cat -A .env",
            "cat ~/.hermes/.env",
            "cat /home/user/project/.env",
            "cat ./config/.env.local",
            "cat .env | grep KEY",
            "echo '---' && cat .env",
            "cat C:\\Users\\test\\.env",
            "cat \".env\"",
            "cat '.env'",
            "cat .ENV",
            "cat ~/.hermes/config.yaml",
            "head ~/.hermes/profiles/work/config.yaml",
            "tail ~/.bashrc",
            "grep TOKEN ~/.zshrc",
            "awk -F= '/TOKEN/ {print $2}' ~/.profile",
            "sed -n '1,20p' ~/.zprofile",
            "cat \"$HERMES_HOME/config.yaml\"",
            "cat \"${HERMES_HOME}/config.yaml\"",
            "cat $HOME/.hermes/config.yaml",
            "awk '{print $1; print $2}' ~/.bashrc",
            "grep 'foo|bar' ~/.hermes/config.yaml",
            "Get-Content -Path ~\\_netrc",
            "Get-Content -Path:~\\_netrc",
            "Get-Content -LiteralPath:'C:\\Users\\bob\\_netrc'",
            "gc ~\\_netrc",
        ] {
            assert!(command_reads_secret_file(Some(command)), "{command}");
        }
        for command in [
            "cat .env.example",
            "cat .env.sample",
            "cat .env.template",
            "cat .env.dist",
            "cat config.py",
            "cat README.md",
            "cat .envrc.bak",
            "python app.py",
            "echo .env",
            "",
            "cat config.yaml",
            "cat /project/config.yaml",
            "cat ~/.hermes/config.example.yaml",
            "cat ~/.hermes/config.template.yaml",
            "cat ~/.bashrc.example",
            "cat \"$OTHER/config.yaml\"",
            "grep TOKEN app.py",
            "grep .bashrc app.py",
            "grep -n .env src/settings.py",
            "awk '/TOKEN/' settings.yaml",
            "sed -n '1,20p' template.yaml",
        ] {
            assert!(!command_reads_secret_file(Some(command)), "{command}");
        }
        assert!(!command_reads_secret_file(None));
    }

    #[test]
    fn terminal_output_follows_command_policy_and_diagnostics() {
        let out = "MISTRAL_API_KEY=abc123opaqueSecretValue\nDEBUG=true\n";
        let red = redact_terminal_output(out, Some("cat .env"), false);
        assert!(!red.contains("abc123opaqueSecretValue"), "{red}");
        assert!(red.contains("DEBUG=true"), "{red}");
        let template = "MISTRAL_API_KEY=placeholder_value_here";
        assert_eq!(
            redact_terminal_output(template, Some("cat .env.example"), false),
            template
        );
        assert_eq!(
            redact_terminal_output(template, Some("cat .env"), false),
            "MISTRAL_API_KEY=***"
        );
        let secret = "opaque-brave-value-1234567890";
        let line = format!("E       kwargs={{'env': {{'BRAVE_API_KEY': '{secret}'}}}}");
        let red = redact_terminal_output(&line, Some("uv run pytest"), true);
        assert!(!red.contains(secret), "{red}");
        assert!(red.contains("'BRAVE_API_KEY': '***'"), "{red}");
        let source = "CONFIG = {'BRAVE_API_KEY': 'fixture-value-1234567890'}";
        assert_eq!(
            redact_terminal_output(source, Some("cat config.py"), true),
            source
        );
        let out = "SERVICE_TOKEN=3JcQ1UzX9vQ2mL7pR4tY8wA1sD5fG6hJ2kSbn7Q0";
        assert_eq!(
            redact_terminal_output(out, Some("cat config.yaml"), false),
            out
        );
        assert!(!redact_terminal_output(out, Some("cat .env"), false).contains("3JcQ1UzX9vQ2"));
    }

    #[test]
    fn egress_sweeps_opaque_bearer_and_preserves_prose() {
        let out = redact_for_egress(
            "curl -H 'Authorization: Bearer opaque0123456789abcdef' https://x.example",
            false,
            false,
        );
        assert!(!out.contains("opaque0123456789abcdef"), "{out}");
        assert!(out.contains("https://x.example"), "{out}");
        let prose = "I'm the bearer of bad news: the deploy failed";
        assert_eq!(redact_for_egress(prose, false, false), prose);
        let token = "Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9";
        let out = redact_for_egress(token, false, false);
        assert!(
            !out.contains("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9"),
            "{out}"
        );
        let residue = redact_for_egress("x Bearer [redacted-jwt] y", false, false);
        assert_eq!(residue, "x Bearer [redacted] y");
    }

    #[test]
    fn derived_text_forces_url_credentials_and_phone_numbers() {
        let short = "ab-cd-ef-gh-ij-kl";
        let out = redact_derived_text(&format!("x-api-key: $(printf {short})"));
        assert!(!out.contains(short), "{out}");
        let out = redact_derived_text("call +4915123456789 now");
        assert!(!out.contains("4915123456789"), "{out}");
        let out = redact_derived_text("/resume?token=REL_SECRET&view=public");
        assert!(!out.contains("REL_SECRET"), "{out}");
        assert!(out.contains("view=public"), "{out}");
    }
}
