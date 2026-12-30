//! Shared input/session helpers for the bounded cloud vendor SDK adapters
//! (Modal/Daytona/Vercel). No vendor SDK is linked: each adapter talks to an injectable
//! low-level client trait whose production implementation can wrap the Python/HTTP SDK, while
//! tests supply deterministic fake sessions/processes.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::shell_state::shell_quote;

/// Modal's legacy server path caps stdin at 2 MB; chunks stay under 2 MB and are flushed
/// individually (upstream `_STDIN_CHUNK_SIZE`).
pub const MODAL_STDIN_CHUNK_SIZE: usize = 1024 * 1024;

static STAGE_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Split a byte-exact UTF-8 payload into chunks no larger than `chunk_size` bytes. Chunk
/// boundaries may split a multi-byte code point; writing the chunks in order preserves bytes.
pub fn stdin_chunks(payload: &str, chunk_size: usize) -> Vec<Vec<u8>> {
    let chunk_size = chunk_size.max(1);
    let bytes = payload.as_bytes();
    if bytes.is_empty() {
        return Vec::new();
    }
    bytes
        .chunks(chunk_size)
        .map(|chunk| chunk.to_vec())
        .collect()
}

/// Unique sandbox path for staging payload-mode stdin (mirrors `_staged_stdin_path`).
pub fn staged_stdin_path(temp_dir: &str) -> String {
    let trimmed = temp_dir.trim_end_matches('/');
    let sequence = STAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let token = uuid::Uuid::new_v4().simple().to_string();
    format!(
        "{trimmed}/.hermes-stdin-{}-{sequence}-{}",
        std::process::id(),
        &token[..12]
    )
}

/// Prefix `command` so the shell reads stdin from the staged file and unlinks it before the
/// command runs (the shell then owns the payload). Matches `_redirect_stdin_from_file`.
pub fn redirect_stdin_from_file(command: &str, path: &str) -> String {
    let quoted = shell_quote(path);
    format!("exec 0< {quoted} || exit $?\nrm -f -- {quoted} || exit $?\n{command}")
}

/// `bash [-l] -c <cmd>` argv tail used by spawn-per-call backends.
pub fn bash_argv(command: &str, login: bool) -> Vec<String> {
    if login {
        vec![
            "bash".to_owned(),
            "-l".to_owned(),
            "-c".to_owned(),
            command.to_owned(),
        ]
    } else {
        vec!["bash".to_owned(), "-c".to_owned(), command.to_owned()]
    }
}

/// Prefix a POSIX shell script with `export K=<quoted>` lines for a command's env map.
/// Invalid shell names are skipped (the shell would reject them anyway).
pub fn export_env_prefix(command: &str, env: &[(String, String)]) -> String {
    if env.is_empty() {
        return command.to_owned();
    }
    let mut prefix = String::new();
    for (key, value) in env {
        let valid = {
            let mut chars = key.chars();
            matches!(chars.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
                && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        };
        if valid {
            prefix.push_str(&format!("export {}={}\n", key, shell_quote(value)));
        }
    }
    if prefix.is_empty() {
        command.to_owned()
    } else {
        format!("{prefix}{command}")
    }
}

/// Decode a command result that may be raw text: returns `(output, exit_code)` with the
/// upstream Vercel tolerance for missing/non-integer exit codes (defaults to 1).
pub fn decodable_result(output: Option<&str>, exit_code: Option<i64>) -> (String, i64) {
    (output.unwrap_or("").to_owned(), exit_code.unwrap_or(1))
}

/// Shell command string passed to Daytona/Vercel `process.exec`/`run_command`:
/// `bash -l -c '<quoted script>'` or `bash -c '<quoted script>'`.
pub fn quoted_bash_command(script: &str, login: bool) -> String {
    let flag = if login { "-l" } else { "" };
    let separator = if flag.is_empty() { "" } else { " " };
    format!("bash {flag}{separator}-c {}", shell_quote(script))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_are_byte_exact_and_bounded() {
        let payload = "aé中🙂".repeat(50_000);
        let chunks = stdin_chunks(&payload, 1024);
        assert!(chunks.iter().all(|chunk| chunk.len() <= 1024));
        let joined: Vec<u8> = chunks.iter().flatten().copied().collect();
        assert_eq!(joined, payload.as_bytes());
        assert!(stdin_chunks("", 1024).is_empty());
        assert_eq!(
            stdin_chunks("abc", 0),
            vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]
        );
    }

    #[test]
    fn staged_paths_are_unique_and_redirect_quotes_safely() {
        let first = staged_stdin_path("/tmp/");
        let second = staged_stdin_path("/tmp");
        assert_ne!(first, second);
        assert!(first.starts_with("/tmp/.hermes-stdin-"), "{first}");
        let script = redirect_stdin_from_file("echo hi", "/tmp/a b'c");
        assert!(
            script.starts_with("exec 0< '/tmp/a b'\\''c' || exit $?\nrm -f -- "),
            "{script}"
        );
        assert!(script.ends_with("echo hi"));
    }

    #[test]
    fn bash_argv_and_env_prefix_match_upstream_shapes() {
        assert_eq!(bash_argv("echo hi", false), vec!["bash", "-c", "echo hi"]);
        assert_eq!(
            bash_argv("echo hi", true),
            vec!["bash", "-l", "-c", "echo hi"]
        );
        let script = export_env_prefix(
            "echo hi",
            &[
                ("A".into(), "one two".into()),
                ("1BAD".into(), "skip".into()),
            ],
        );
        assert_eq!(script, "export A='one two'\necho hi");
        assert_eq!(
            quoted_bash_command("echo 'hi'", false),
            "bash -c 'echo '\\''hi'\\'''"
        );
        assert_eq!(quoted_bash_command("echo hi", true), "bash -l -c 'echo hi'");
        assert_eq!(decodable_result(None, None), (String::new(), 1));
        assert_eq!(
            decodable_result(Some("out"), Some(0)),
            ("out".to_owned(), 0)
        );
    }
}
