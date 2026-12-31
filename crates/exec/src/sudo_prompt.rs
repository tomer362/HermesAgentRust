//! Interactive sudo password resolution, per-scope cache and failure edges (upstream
//! `terminal_backends/sudo.py` password cache/prompt/failure helpers).
//!
//! Hosts inject a [`SudoPrompt`] (the interactive CLI glue or a deterministic test double);
//! configured `SUDO_PASSWORD` always wins, then the scoped cache, then the prompt. Typed
//! passwords are cached in memory only, registered for exact-value redaction, and dropped when
//! sudo rejects them so the next call can prompt again. Secrets never enter command text/argv.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use regex::Regex;

use crate::sudo_askpass::count_real_sudo_invocations;

/// Upstream's default interactive prompt timeout.
pub const SUDO_PROMPT_TIMEOUT_SECONDS: u64 = 45;

/// Failure substrings that mean sudo could not prompt for a password (headless context).
pub const SUDO_HEADLESS_FAILURES: [&str; 3] = [
    "sudo: a password is required",
    "sudo: no tty present",
    "sudo: a terminal is required",
];

/// How an interactive password prompt ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SudoPromptOutcome {
    Provided(String),
    Skipped,
    Timeout,
    Cancelled,
    Error(String),
}

impl SudoPromptOutcome {
    /// The password when one was provided (empty values count as skipped).
    pub fn password(self) -> Option<String> {
        match self {
            Self::Provided(value) if !value.is_empty() => Some(value),
            _ => None,
        }
    }
}

/// Injectable interactive sudo password prompt seam.
pub trait SudoPrompt: Send + Sync {
    fn prompt(&self, command: &str, timeout_seconds: u64) -> SudoPromptOutcome;
}

/// In-memory interactive sudo password cache scoped per session/callback owner.
#[derive(Default)]
pub struct SudoPasswordCache {
    entries: Mutex<BTreeMap<String, String>>,
}

impl SudoPasswordCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cached non-empty password for `scope`.
    pub fn get(&self, scope: &str) -> Option<String> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(scope)
            .filter(|value| !value.is_empty())
            .cloned()
    }

    /// Store a password for `scope` (`""` drops the entry).
    pub fn set(&self, scope: &str, password: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if password.is_empty() {
            entries.remove(scope);
        } else {
            entries.insert(scope.to_owned(), password.to_owned());
        }
    }

    /// Drop one scope's cached password.
    pub fn clear(&self, scope: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(scope);
    }

    /// Clear every cached password (tests / process teardown).
    pub fn reset(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

/// Resolve a sudo password in upstream order: configured `SUDO_PASSWORD` (never cached), the
/// scoped cache, then the injectable interactive prompt (successful passwords are cached).
/// `Ok(None)` means no password is available and the command runs unmodified (sudo then prints
/// its own failure). A prompt error/cancel/timeout/skip is represented as `None`.
pub fn resolve_sudo_password(
    configured: Option<&str>,
    cache: &SudoPasswordCache,
    scope: &str,
    prompt: Option<&dyn SudoPrompt>,
    command: &str,
    timeout_seconds: u64,
) -> Option<String> {
    if let Some(password) = configured.filter(|value| !value.is_empty()) {
        return Some(password.to_owned());
    }
    if let Some(cached) = cache.get(scope) {
        return Some(cached);
    }
    let prompt = prompt?;
    let outcome = prompt.prompt(command, timeout_seconds);
    let password = outcome.password()?;
    cache.set(scope, &password);
    Some(password)
}

/// Redaction scope key matching `hermes_config::vault`'s profile scope (canonical path string,
/// preferring the active root when one is bound).
pub fn redaction_scope_for_profile(profile: &Path) -> String {
    let root = hermes_config::credentials::active_root().unwrap_or_else(|| profile.to_path_buf());
    root.canonicalize()
        .unwrap_or(root)
        .to_string_lossy()
        .into_owned()
}

/// Register a typed/configured sudo password for exact-value redaction in its profile scope
/// before the password reaches command stdin.
pub fn register_sudo_password_for_redaction(profile: &Path, password: &str) {
    if password.is_empty() {
        return;
    }
    let scope = redaction_scope_for_profile(profile);
    hermes_config::vault::register_secret_source_value_for(&scope, "SUDO_PASSWORD", password);
}

/// sudo / sudo-rs wrong-password diagnostics, matched at line start (a log line quoting an old
/// rejection carries a timestamp first; sudo's own prompt may precede the message on the same
/// line without a newline).
pub fn wrong_password_failure(output: &str) -> bool {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?im)^[ \t]*(?:\[sudo[^\]\n]*\][^\n]*?:[ \t]*)?(?:sudo(?:-rs)?:[ \t]*(?:(?:maximum[ \t]+)?\d+[ \t]+)?(?:incorrect (?:password|authentication) attempts?|authentication failed)|(?:sudo(?:-rs)?:[ \t]*)?(?:sorry|authentication failed), try again)",
        )
        .expect("sudo wrong-password regex")
    });
    PATTERN.is_match(output)
}

/// Whether `output` contains a headless sudo failure message.
pub fn headless_sudo_failure(output: &str) -> bool {
    SUDO_HEADLESS_FAILURES
        .iter()
        .any(|failure| output.contains(failure))
}

/// Append upstream's `SUDO_PASSWORD` tip when sudo failed in a context where nobody can answer
/// a prompt (gateway session or a context without an interactive user).
pub fn append_sudo_headless_tip(
    output: &str,
    gateway_session: bool,
    no_user: bool,
    home_display: &str,
) -> String {
    if !(gateway_session || no_user) || !headless_sudo_failure(output) {
        return output.to_owned();
    }
    if no_user {
        format!(
            "{output}\n\n💡 Tip: This session cannot prompt for a sudo password. Add SUDO_PASSWORD to {home_display}/.env on the agent machine, or run the command without sudo."
        )
    } else {
        format!(
            "{output}\n\n💡 Tip: To enable sudo over messaging, add SUDO_PASSWORD to {home_display}/.env on the agent machine."
        )
    }
}

/// Drop a cached (typed, never env-configured) sudo password after sudo rejects it. Returns
/// whether an entry was cleared.
pub fn invalidate_cached_sudo_on_auth_failure(
    command: &str,
    output: &str,
    configured_env: bool,
    cache: &SudoPasswordCache,
    scope: &str,
) -> bool {
    if configured_env
        || !wrong_password_failure(output)
        || count_real_sudo_invocations(command) == 0
        || cache.get(scope).is_none()
    {
        return false;
    }
    cache.clear(scope);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakePrompt {
        outcome: SudoPromptOutcome,
        calls: Mutex<Vec<(String, u64)>>,
    }

    impl FakePrompt {
        fn new(outcome: SudoPromptOutcome) -> Self {
            Self {
                outcome,
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl SudoPrompt for FakePrompt {
        fn prompt(&self, command: &str, timeout_seconds: u64) -> SudoPromptOutcome {
            self.calls
                .lock()
                .unwrap()
                .push((command.to_owned(), timeout_seconds));
            self.outcome.clone()
        }
    }

    #[test]
    fn resolve_prefers_configured_then_cache_then_prompt_and_caches_success() {
        let cache = SudoPasswordCache::new();
        let prompt = FakePrompt::new(SudoPromptOutcome::Provided("typed-pw".to_owned()));
        assert_eq!(
            resolve_sudo_password(
                Some("env-pw"),
                &cache,
                "session:s1",
                Some(&prompt),
                "sudo id",
                45
            )
            .as_deref(),
            Some("env-pw")
        );
        assert!(prompt.calls.lock().unwrap().is_empty());
        assert_eq!(cache.get("session:s1"), None);

        assert_eq!(
            resolve_sudo_password(None, &cache, "session:s1", Some(&prompt), "sudo id", 45)
                .as_deref(),
            Some("typed-pw")
        );
        assert_eq!(
            prompt.calls.lock().unwrap().as_slice(),
            [("sudo id".to_owned(), 45)]
        );
        assert_eq!(cache.get("session:s1").as_deref(), Some("typed-pw"));
        // Reuse cached password with no second prompt.
        assert_eq!(
            resolve_sudo_password(None, &cache, "session:s1", Some(&prompt), "sudo ls", 45)
                .as_deref(),
            Some("typed-pw")
        );
        assert_eq!(prompt.calls.lock().unwrap().len(), 1);
        // Another scope prompts independently.
        let other = FakePrompt::new(SudoPromptOutcome::Skipped);
        assert_eq!(
            resolve_sudo_password(None, &cache, "session:s2", Some(&other), "sudo ls", 45),
            None
        );
        assert_eq!(cache.get("session:s2"), None);
        cache.set("session:s1", "");
        assert_eq!(cache.get("session:s1"), None);
        cache.reset();
    }

    #[test]
    fn prompt_non_provided_outcomes_are_skips_and_empty_password_ignored() {
        let cache = SudoPasswordCache::new();
        for outcome in [
            SudoPromptOutcome::Skipped,
            SudoPromptOutcome::Timeout,
            SudoPromptOutcome::Cancelled,
            SudoPromptOutcome::Error("prompt failed".to_owned()),
            SudoPromptOutcome::Provided(String::new()),
        ] {
            let prompt = FakePrompt::new(outcome);
            assert_eq!(
                resolve_sudo_password(None, &cache, "scope", Some(&prompt), "sudo id", 45),
                None
            );
            assert_eq!(cache.get("scope"), None);
        }
    }

    #[test]
    fn wrong_password_detection_matches_sudo_and_sudo_rs_shapes_only_at_line_start() {
        for rejection in [
            "sudo: 3 incorrect password attempts",
            "sudo: 1 incorrect password attempt",
            "sudo-rs: Authentication failed, try again.",
            "[sudo] password for alice: Sorry, try again.",
            "sudo: maximum 3 incorrect authentication attempts",
        ] {
            assert!(wrong_password_failure(rejection), "{rejection}");
        }
        assert!(!wrong_password_failure("sudo: a password is required"));
        assert!(!wrong_password_failure(
            "Dec  1 10:00:00 host sudo[42]: sudo: 1 incorrect password attempt"
        ));
        assert!(!wrong_password_failure(
            "echo sudo: 1 incorrect password attempt"
        ));
        assert!(!wrong_password_failure(""));
    }

    #[test]
    fn auth_failure_invalidates_only_cached_passwords_for_real_sudo() {
        let cache = SudoPasswordCache::new();
        cache.set("s", "wrong-pw");
        assert!(!invalidate_cached_sudo_on_auth_failure(
            "echo sudo",
            "sudo: 1 incorrect password attempt",
            false,
            &cache,
            "s"
        ));
        assert_eq!(cache.get("s").as_deref(), Some("wrong-pw"));
        assert!(!invalidate_cached_sudo_on_auth_failure(
            "sudo id",
            "sudo: 1 incorrect password attempt",
            true,
            &cache,
            "s"
        ));
        assert_eq!(cache.get("s").as_deref(), Some("wrong-pw"));
        assert!(invalidate_cached_sudo_on_auth_failure(
            "sudo id",
            "prefix\n  [sudo] password for alice: Sorry, try again.",
            false,
            &cache,
            "s"
        ));
        assert_eq!(cache.get("s"), None);
        assert!(!invalidate_cached_sudo_on_auth_failure(
            "sudo id",
            "sudo: 1 incorrect password attempt",
            false,
            &cache,
            "s"
        ));
    }

    #[test]
    fn headless_tips_only_apply_to_headless_contexts_and_failure_messages() {
        let output = "sudo: a password is required";
        assert_eq!(
            append_sudo_headless_tip(output, false, false, "/home/u/.hermes"),
            output
        );
        assert_eq!(
            append_sudo_headless_tip("ok", true, false, "/home/u/.hermes"),
            "ok"
        );
        let gateway = append_sudo_headless_tip(output, true, false, "/home/u/.hermes");
        assert!(gateway.contains("sudo over messaging"), "{gateway}");
        assert!(gateway.contains("SUDO_PASSWORD"));
        let no_user = append_sudo_headless_tip(output, false, true, "/home/u/.hermes");
        assert!(
            no_user.contains("cannot prompt for a sudo password"),
            "{no_user}"
        );
        assert!(no_user.contains("/home/u/.hermes/.env"));
    }

    #[test]
    fn typed_password_registers_for_profile_scoped_exact_redaction() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        register_sudo_password_for_redaction(&profile, "hunter2-sudo");
        let scope = redaction_scope_for_profile(&profile);
        let values = hermes_config::vault::secret_source_values_for(&scope);
        assert!(
            values.iter().any(|value| value == "hunter2-sudo"),
            "{values:?}"
        );
        hermes_config::vault::clear_secret_values_for(&scope);
    }
}
