//! URL-mode MCP elicitation helpers: safe URL validation, an injectable browser-open seam and a
//! bounded `notifications/elicitation/complete` completion tracker.
//!
//! URL mode (MCP 2025-11-25) asks the user to complete a sensitive out-of-band flow in a browser.
//! The client must never open a URL without explicit user consent, must show the full URL, and
//! must only accept URLs that are safe to hand to a browser. Server completion notifications are
//! correlated by `elicitationId`; unknown or repeated ids are ignored and waits are bounded.

use std::collections::{HashMap, VecDeque};
use std::io::IsTerminal;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;

use super::client::McpError;

/// Maximum accepted URL length for a URL-mode elicitation request.
pub const MAX_ELICITATION_URL_CHARS: usize = 2048;
/// Maximum queued/expected URL elicitation ids per session.
pub const MAX_PENDING_URL_ELICITATIONS: usize = 32;
/// Completed ids remembered so repeated notifications are ignored idempotently.
const MAX_COMPLETED_URL_ELICITATIONS: usize = 64;

/// Context passed to a browser opener: the validated URL plus the server-provided message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UrlElicitationOpenRequest {
    pub server_name: String,
    pub message: String,
    pub url: String,
    pub host: String,
    pub elicitation_id: String,
}

/// Injectable browser-open seam. Implementations that return `Ok(true)` must have shown the full
/// URL and obtained explicit user consent (`presents_consent`). Returning `Ok(false)` means the
/// user declined; `Err` means the browser/consent surface failed and the client declines
/// fail-closed.
pub trait BrowserOpener: Send + Sync {
    fn open(&self, request: &UrlElicitationOpenRequest) -> Result<bool, String>;

    /// Whether this opener itself presents the URL and gathers user consent.
    fn presents_consent(&self) -> bool {
        false
    }

    /// Whether a browser can actually be opened on this host.
    fn available(&self) -> bool {
        true
    }
}

/// Closure-backed browser opener for tests and host UIs. The closure is expected to show the URL
/// and obtain explicit consent before returning `Ok(true)`.
pub struct FnBrowserOpener<F>(pub F)
where
    F: Fn(&UrlElicitationOpenRequest) -> Result<bool, String> + Send + Sync;

impl<F> BrowserOpener for FnBrowserOpener<F>
where
    F: Fn(&UrlElicitationOpenRequest) -> Result<bool, String> + Send + Sync,
{
    fn open(&self, request: &UrlElicitationOpenRequest) -> Result<bool, String> {
        (self.0)(request)
    }

    fn presents_consent(&self) -> bool {
        true
    }
}

/// System browser opener (`open` on macOS, `xdg-open` elsewhere, `cmd /C start` on Windows).
///
/// It never runs a shell, passes the validated URL as a separate argument, and is only available
/// in an interactive non-SSH TTY with `HERMES_MCP_NO_BROWSER` unset. It does not present consent
/// itself; the session elicitation handler requires an approval surface before calling it.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemBrowserOpener;

impl SystemBrowserOpener {
    pub fn can_open() -> bool {
        if std::env::var_os("HERMES_MCP_NO_BROWSER").is_some() {
            return false;
        }
        if std::env::var_os("SSH_CLIENT").is_some() || std::env::var_os("SSH_TTY").is_some() {
            return false;
        }
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
    }
}

impl BrowserOpener for SystemBrowserOpener {
    fn open(&self, request: &UrlElicitationOpenRequest) -> Result<bool, String> {
        if !Self::can_open() {
            return Err("no interactive browser is available".to_owned());
        }
        validate_elicitation_url(&request.url).map_err(|error| error.to_string())?;
        let mut command = if cfg!(target_os = "macos") {
            let mut command = std::process::Command::new("open");
            command.arg(&request.url);
            command
        } else if cfg!(target_os = "windows") {
            let mut command = std::process::Command::new("cmd");
            command.args(["/C", "start", "", &request.url]);
            command
        } else {
            let mut command = std::process::Command::new("xdg-open");
            command.arg(&request.url);
            command
        };
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|error| format!("failed to launch browser: {error}"))?;
        Ok(true)
    }

    fn available(&self) -> bool {
        Self::can_open()
    }
}

/// Validate a URL-mode elicitation URL. Only absolute `http`/`https` URLs with a host and no
/// credentials/control characters are accepted; failures fail closed.
pub fn validate_elicitation_url(raw: &str) -> Result<String, McpError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(McpError::Protocol(
            "URL-mode elicitation URL is empty".to_owned(),
        ));
    }
    if trimmed.chars().count() > MAX_ELICITATION_URL_CHARS {
        return Err(McpError::Protocol(format!(
            "URL-mode elicitation URL exceeds {MAX_ELICITATION_URL_CHARS} chars"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(McpError::Protocol(
            "URL-mode elicitation URL contains control characters".to_owned(),
        ));
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| McpError::Protocol("URL-mode elicitation URL is invalid".to_owned()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(McpError::Protocol(format!(
            "URL-mode elicitation URL scheme must be http or https, got '{}'",
            parsed.scheme()
        )));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(McpError::Protocol(
            "URL-mode elicitation URL has no host".to_owned(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(McpError::Protocol(
            "URL-mode elicitation URL must not include credentials".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Host portion of a validated URL, used to highlight the target domain in consent prompts.
pub fn elicitation_url_host(url: &str) -> Result<String, McpError> {
    let validated = validate_elicitation_url(url)?;
    reqwest::Url::parse(&validated)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .filter(|host| !host.is_empty())
        .ok_or_else(|| McpError::Protocol("URL-mode elicitation URL has no host".to_owned()))
}

/// Outcome of waiting for `notifications/elicitation/complete`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlCompletionOutcome {
    Completed,
    TimedOut,
    Unknown,
}

#[derive(Default)]
struct TrackerState {
    pending: HashMap<String, watch::Sender<bool>>,
    completed: VecDeque<String>,
}

/// Bounded tracker correlating URL elicitations with `notifications/elicitation/complete`.
#[derive(Default)]
pub struct UrlElicitationTracker {
    state: Mutex<TrackerState>,
}

impl UrlElicitationTracker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> MutexGuard<'_, TrackerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn valid_id(elicitation_id: &str) -> bool {
        let id = elicitation_id.trim();
        !id.is_empty() && id.chars().count() <= 256 && !id.chars().any(char::is_control)
    }

    /// Register a URL elicitation awaiting completion. Returns `false` when the id is invalid,
    /// already pending/completed, or the bounded pending table is full.
    pub fn expect(&self, elicitation_id: &str) -> bool {
        let id = elicitation_id.trim();
        if !Self::valid_id(id) {
            return false;
        }
        let mut state = self.lock();
        if state.pending.contains_key(id) || state.completed.iter().any(|done| done == id) {
            return false;
        }
        if state.pending.len() >= MAX_PENDING_URL_ELICITATIONS {
            return false;
        }
        let (sender, _) = watch::channel(false);
        state.pending.insert(id.to_owned(), sender);
        true
    }

    /// Mark an expected URL elicitation complete. Unknown or already-completed ids are ignored.
    pub fn complete(&self, elicitation_id: &str) -> bool {
        let id = elicitation_id.trim();
        if !Self::valid_id(id) {
            return false;
        }
        let mut state = self.lock();
        let Some(sender) = state.pending.remove(id) else {
            return false;
        };
        let _ = sender.send(true);
        state.completed.push_back(id.to_owned());
        while state.completed.len() > MAX_COMPLETED_URL_ELICITATIONS {
            state.completed.pop_front();
        }
        true
    }

    /// Drop a pending id (for example after a bounded wait times out). Returns whether it existed.
    pub fn expire(&self, elicitation_id: &str) -> bool {
        let id = elicitation_id.trim();
        let mut state = self.lock();
        state.pending.remove(id).is_some()
    }

    pub fn is_pending(&self, elicitation_id: &str) -> bool {
        self.lock().pending.contains_key(elicitation_id.trim())
    }

    pub fn is_completed(&self, elicitation_id: &str) -> bool {
        let id = elicitation_id.trim();
        self.lock().completed.iter().any(|done| done == id)
    }

    pub fn pending_count(&self) -> usize {
        self.lock().pending.len()
    }

    /// Bounded, cancellation-free wait loop for one completion notification. No polling sleeps:
    /// each wait wakes on the notification or the timeout. On timeout the pending entry is
    /// expired so a never-completing server cannot leak state.
    pub async fn wait_for_completion(
        &self,
        elicitation_id: &str,
        timeout: Duration,
    ) -> UrlCompletionOutcome {
        let id = elicitation_id.trim();
        if !Self::valid_id(id) {
            return UrlCompletionOutcome::Unknown;
        }
        let mut receiver = {
            let retry = {
                let state = self.lock();
                if state.completed.iter().any(|done| done == id) {
                    return UrlCompletionOutcome::Completed;
                }
                state.pending.get(id).map(|sender| sender.subscribe())
            };
            match retry {
                Some(receiver) => receiver,
                None => return UrlCompletionOutcome::Unknown,
            }
        };
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if *receiver.borrow() {
                return UrlCompletionOutcome::Completed;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                self.expire(id);
                return UrlCompletionOutcome::TimedOut;
            }
            match tokio::time::timeout(remaining, receiver.changed()).await {
                Ok(Ok(())) => continue,
                Ok(Err(_)) => {
                    let state = self.lock();
                    return if state.completed.iter().any(|done| done == id) {
                        UrlCompletionOutcome::Completed
                    } else {
                        UrlCompletionOutcome::TimedOut
                    };
                }
                Err(_) => {
                    self.expire(id);
                    return UrlCompletionOutcome::TimedOut;
                }
            }
        }
    }
}

/// Parse the `elicitationId` from a `notifications/elicitation/complete` params payload.
pub fn completion_notification_id(params: &Value) -> Option<String> {
    let id = params
        .get("elicitationId")
        .or_else(|| params.get("elicitation_id"))
        .and_then(Value::as_str)?
        .trim();
    if id.is_empty() || id.chars().count() > 256 || id.chars().any(char::is_control) {
        return None;
    }
    Some(id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn url_validation_rejects_unsafe_shapes_and_accepts_http_urls() {
        assert_eq!(
            validate_elicitation_url(" https://mcp.example.test/connect?state=abc ").unwrap(),
            "https://mcp.example.test/connect?state=abc"
        );
        assert_eq!(
            elicitation_url_host("https://mcp.example.test/connect").unwrap(),
            "mcp.example.test"
        );
        assert!(validate_elicitation_url("http://127.0.0.1:8080/auth").is_ok());
        for bad in [
            "",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,hi",
            "https://user:pass@example.test/",
            "https://example.test/\nnext",
            "not a url",
        ] {
            assert!(validate_elicitation_url(bad).is_err(), "{bad:?} accepted");
        }
        let long = format!("https://example.test/{}", "a".repeat(2048));
        assert!(validate_elicitation_url(&long).is_err());
        assert_eq!(
            completion_notification_id(&json!({"elicitationId": " e1 "})),
            Some("e1".to_owned())
        );
        assert_eq!(
            completion_notification_id(&json!({"elicitation_id": ""})),
            None
        );
        assert_eq!(completion_notification_id(&json!({})), None);
    }

    #[test]
    fn browser_opener_closure_is_the_consent_seam() {
        let opened = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&opened);
        let opener = FnBrowserOpener(move |request| {
            seen.lock().unwrap().push(request.url.clone());
            Ok(true)
        });
        assert!(opener.presents_consent());
        assert!(opener.available());
        let request = UrlElicitationOpenRequest {
            server_name: "srv".to_owned(),
            message: "Authorize".to_owned(),
            url: "https://example.test/auth".to_owned(),
            host: "example.test".to_owned(),
            elicitation_id: "e1".to_owned(),
        };
        assert_eq!(opener.open(&request), Ok(true));
        assert_eq!(
            opened.lock().unwrap().as_slice(),
            ["https://example.test/auth"]
        );
        assert!(!SystemBrowserOpener.presents_consent());
    }

    #[tokio::test]
    async fn completion_tracker_is_bounded_idempotent_and_waitable() {
        let tracker = UrlElicitationTracker::new();
        assert!(!tracker.expect(""));
        assert!(tracker.expect("e1"));
        assert!(!tracker.expect("e1"));
        assert!(tracker.is_pending("e1"));
        assert!(!tracker.complete("unknown"));
        let wait = {
            let tracker = Arc::clone(&tracker);
            tokio::spawn(async move {
                tracker
                    .wait_for_completion("e1", Duration::from_secs(2))
                    .await
            })
        };
        assert!(tracker.complete("e1"));
        assert_eq!(wait.await.unwrap(), UrlCompletionOutcome::Completed);
        assert!(
            !tracker.complete("e1"),
            "already-completed id must be ignored"
        );
        assert!(tracker.is_completed("e1"));
        assert_eq!(
            tracker
                .wait_for_completion("e1", Duration::from_secs(1))
                .await,
            UrlCompletionOutcome::Completed
        );
        assert_eq!(
            tracker
                .wait_for_completion("missing", Duration::from_secs(1))
                .await,
            UrlCompletionOutcome::Unknown
        );

        assert!(tracker.expect("e2"));
        assert_eq!(
            tracker.wait_for_completion("e2", Duration::ZERO).await,
            UrlCompletionOutcome::TimedOut
        );
        assert!(!tracker.is_pending("e2"), "timed-out id must be expired");

        for index in 0..MAX_PENDING_URL_ELICITATIONS {
            assert!(tracker.expect(&format!("cap-{index}")));
        }
        assert!(!tracker.expect("overflow"));
    }
}
