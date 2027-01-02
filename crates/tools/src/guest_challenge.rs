//! Nous free-tier browser challenge state and presentation seam (`hermes_cli/anon_challenge.py`).
//!
//! The account service can answer `POST /api/anonymous/token` with **428**
//! `challenge_required`. This module owns the pure browser-challenge parsing, per-profile pending
//! state (what `free_tier.status` shows and host presentation hints update), and injectable
//! clock/sleeper/presenter seams. The polling loop itself lives in [`crate::guest_identity`]
//! because it reuses that module's anonymous request headers and transport.
//!
//! Only the `browser-v1` primitive is implemented: open the same-origin portal URL and poll
//! `/api/anonymous/challenge/status` until it clears. The portal page runs any in-browser proof
//! of work; a `pow_` response remains the separate refusal (see `ANON_POW_REQUIRED`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub const BROWSER_CAPABILITY: &str = "browser-v1";
pub const CHALLENGE_EVENT: &str = "free_tier.challenge";
pub const CHALLENGE_WAIT_SECONDS: f64 = 120.0;
const POLL_MIN_SECONDS: f64 = 1.0;
const POLL_MAX_SECONDS: f64 = 5.0;
const EXPIRES_MIN_SECONDS: f64 = 30.0;
const EXPIRES_MAX_SECONDS: f64 = 900.0;
const EXPIRES_DEFAULT_SECONDS: f64 = 600.0;
const MESSAGE_MAX_CHARS: usize = 300;
const GIVE_UP_COOLDOWN_SECONDS: f64 = 30.0;
pub const CHALLENGE_COPY: &str =
    "Nous needs to run a quick check before starting your free session.";

/// One parsed `browser-v1` challenge. `attempt` bumps only when a foreground caller starts a new
/// wait for the same ticket, letting it reopen a window the user closed.
#[derive(Clone, Debug, PartialEq)]
pub struct BrowserChallenge {
    pub url: String,
    pub required: bool,
    pub expires_in: f64,
    pub interval: f64,
    pub message: String,
    pub attempt: u32,
}

impl BrowserChallenge {
    pub fn as_payload(&self) -> Value {
        json!({
            "type": "browser",
            "url": self.url,
            "required": self.required,
            "expires_in": self.expires_in.round() as i64,
            "message": self.message,
            "attempt": self.attempt,
        })
    }
}

/// Which client surface is working the challenge (`anon_challenge.client_surface`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChallengeSurface {
    Cli,
    Gateway,
    Desktop,
}

impl ChallengeSurface {
    pub fn from_env() -> Self {
        if std::env::var("HERMES_DESKTOP")
            .ok()
            .is_some_and(|value| matches!(value.trim(), "1" | "true" | "yes"))
        {
            Self::Desktop
        } else {
            Self::Cli
        }
    }
}

/// Callback that puts a challenge URL in front of something that can load it. The default
/// renderer/terminal bridge is supplied by the host; tests inject a recorder.
pub trait ChallengePresenter: Send + Sync {
    fn present(&self, _challenge: &BrowserChallenge) {}
}

/// No presentation surface: the challenge only shows up in pending state.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoChallengePresenter;

impl ChallengePresenter for NoChallengePresenter {}

/// Terminal fallback: print the URL without opening a system browser. (Opening the system
/// browser is a host/application decision; the port's desktop bridge receives the payload
/// through [`pending_challenge`] instead.)
#[derive(Clone, Copy, Debug, Default)]
pub struct TerminalChallengePresenter;

impl ChallengePresenter for TerminalChallengePresenter {
    fn present(&self, challenge: &BrowserChallenge) {
        eprintln!(
            "\n{}\n  Open: {}\n  (Open that link in any browser; this continues on its own.)\n",
            challenge.message, challenge.url
        );
    }
}

type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;
type Sleeper = Arc<dyn Fn(f64) + Send + Sync>;

/// Monotonic seconds since process start, the default challenge clock.
pub fn monotonic_now() -> f64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_secs_f64()
}

fn monotonic_clock() -> f64 {
    monotonic_now()
}

fn real_sleep(seconds: f64) {
    if seconds.is_finite() && seconds > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(seconds));
    }
}

/// Injectable challenge runtime seams. The default waits with a monotonic clock and real sleep.
#[derive(Clone)]
pub struct ChallengeOptions {
    pub surface: ChallengeSurface,
    pub background: bool,
    pub clock: Clock,
    pub sleeper: Sleeper,
    pub presenter: Arc<dyn ChallengePresenter>,
    pub gave_up_cooldown: f64,
}

impl Default for ChallengeOptions {
    fn default() -> Self {
        Self {
            surface: ChallengeSurface::Cli,
            background: false,
            clock: Arc::new(monotonic_clock),
            sleeper: Arc::new(real_sleep),
            presenter: Arc::new(TerminalChallengePresenter),
            gave_up_cooldown: GIVE_UP_COOLDOWN_SECONDS,
        }
    }
}

impl ChallengeOptions {
    /// Preserve the port's pre-challenge behavior: a 428 returns its refusal immediately.
    pub fn no_wait() -> Self {
        Self {
            surface: ChallengeSurface::Gateway,
            presenter: Arc::new(NoChallengePresenter),
            ..Self::default()
        }
    }

    /// Production interactive flow: terminal presentation and a real bounded wait.
    pub fn interactive() -> Self {
        Self {
            surface: ChallengeSurface::from_env(),
            ..Self::default()
        }
    }

    pub fn with_surface(mut self, surface: ChallengeSurface) -> Self {
        self.surface = surface;
        self
    }

    pub fn with_background(mut self, background: bool) -> Self {
        self.background = background;
        self
    }

    pub fn with_clock(mut self, clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    pub fn with_sleeper(mut self, sleeper: impl Fn(f64) + Send + Sync + 'static) -> Self {
        self.sleeper = Arc::new(sleeper);
        self
    }

    pub fn with_presenter(mut self, presenter: Arc<dyn ChallengePresenter>) -> Self {
        self.presenter = presenter;
        self
    }

    pub fn with_gave_up_cooldown(mut self, cooldown: f64) -> Self {
        self.gave_up_cooldown = cooldown.max(0.0);
        self
    }

    pub fn now(&self) -> f64 {
        (self.clock)()
    }

    pub fn sleep(&self, seconds: f64) {
        (self.sleeper)(seconds);
    }
}

#[derive(Default)]
struct ProfileChallenge {
    pending: Option<BrowserChallenge>,
    deadline: f64,
    outcome: Option<String>,
    gave_up_until: f64,
}

static STATES: LazyLock<Mutex<HashMap<PathBuf, ProfileChallenge>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn key(profile: &Path) -> PathBuf {
    std::fs::canonicalize(profile).unwrap_or_else(|_| profile.to_path_buf())
}

fn with_record<T>(profile: &Path, action: impl FnOnce(&mut ProfileChallenge) -> T) -> T {
    let mut states = STATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    action(states.entry(key(profile)).or_default())
}

fn live(record: &mut ProfileChallenge, now: f64) -> Option<BrowserChallenge> {
    if record
        .pending
        .as_ref()
        .is_some_and(|_| record.deadline <= now)
    {
        record.pending = None;
        record.outcome = None;
    }
    record.pending.clone()
}

/// The challenge this profile is waiting on, for `free_tier.status` (a client that connected
/// after the event fired still learns it has a window to open). `None` once cleared, expired, or
/// after the host reported a terminal outcome.
pub fn pending_challenge(profile: &Path, now: f64) -> Option<Value> {
    with_record(profile, |record| {
        let challenge = live(record, now)?;
        if !matches!(record.outcome.as_deref(), None | Some("timeout" | "error")) {
            return None;
        }
        let mut payload = challenge.as_payload();
        if let Some(object) = payload.as_object_mut() {
            object.insert(
                "expires_in".to_owned(),
                json!((record.deadline - now).ceil().max(0.0) as i64),
            );
        }
        Some(payload)
    })
}

pub fn clear_pending(profile: &Path) {
    with_record(profile, |record| {
        record.pending = None;
        record.outcome = None;
    });
}

/// Record *challenge* as the profile's pending one. A replay of the same ticket keeps the
/// original deadline/attempt/host outcome; `new_attempt` bumps the attempt and clears the
/// outcome so a foreground caller can reopen a window the user closed.
pub fn record_challenge(
    profile: &Path,
    challenge: &BrowserChallenge,
    new_attempt: bool,
    now: f64,
) -> BrowserChallenge {
    with_record(profile, |record| {
        let previous = live(record, now);
        let deadline = now + challenge.expires_in;
        if previous
            .as_ref()
            .is_none_or(|previous| previous.url != challenge.url)
        {
            let mut fresh = challenge.clone();
            fresh.attempt = 0;
            record.pending = Some(fresh.clone());
            record.deadline = deadline;
            record.outcome = None;
            return fresh;
        }
        let previous = previous.expect("checked above");
        let attempt = if new_attempt {
            previous.attempt + 1
        } else {
            previous.attempt
        };
        let mut next = challenge.clone();
        next.attempt = attempt;
        record.pending = Some(next.clone());
        record.deadline = deadline.min(record.deadline);
        if new_attempt {
            record.outcome = None;
        }
        next
    })
}

/// A presentation hint from the host: wakes a waiter to re-mint, never grants clearance locally.
pub fn record_host_outcome(
    profile: &Path,
    url: &str,
    attempt: u32,
    outcome: &str,
    now: f64,
) -> bool {
    with_record(profile, |record| {
        let Some(challenge) = live(record, now) else {
            return false;
        };
        if (challenge.url.as_str(), challenge.attempt) != (url, attempt) {
            return false;
        }
        record.outcome = Some(outcome.to_owned());
        true
    })
}

pub fn host_outcome(profile: &Path, challenge: &BrowserChallenge, now: f64) -> Option<String> {
    with_record(profile, |record| {
        let pending = record.pending.as_ref()?;
        if (pending.url.as_str(), pending.attempt) != (challenge.url.as_str(), challenge.attempt) {
            return None;
        }
        let _ = live(record, now);
        record.outcome.clone()
    })
}

pub fn give_up(profile: &Path, now: f64, cooldown: f64) {
    with_record(profile, |record| {
        record.gave_up_until = now + cooldown.max(0.0);
    });
}

pub fn gave_up_recently(profile: &Path, now: f64) -> bool {
    with_record(profile, |record| now < record.gave_up_until)
}

/// Drop all in-process challenge state (tests / embedders).
pub fn reset_for_tests() {
    STATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

fn same_origin(url: &str, portal_base_url: &str) -> bool {
    let Ok(target) = reqwest::Url::parse(url) else {
        return false;
    };
    let Ok(portal) = reqwest::Url::parse(portal_base_url) else {
        return false;
    };
    if !matches!(target.scheme(), "http" | "https")
        || target.scheme() != portal.scheme()
        || !target.username().is_empty()
        || target.password().is_some()
        || !portal.username().is_empty()
        || portal.password().is_some()
    {
        return false;
    }
    let Some(target_host) = target.host_str() else {
        return false;
    };
    let Some(portal_host) = portal.host_str() else {
        return false;
    };
    target_host.eq_ignore_ascii_case(portal_host)
        && target.port_or_known_default() == portal.port_or_known_default()
}

/// User-facing copy the service sent, if it is plausibly that: a short single paragraph of
/// printable text (control characters cannot reach a terminal or renderer).
pub fn server_message(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    let cleaned: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || collapsed.chars().count() > MESSAGE_MAX_CHARS {
        None
    } else {
        Some(collapsed)
    }
}

fn number(value: Option<&Value>, default: f64) -> f64 {
    match value {
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .unwrap_or(default),
        _ => default,
    }
}

/// The first challenge in `payload["challenges"]` this client can run, or `None`. The URL must
/// stay on the portal origin the exchange itself went to.
pub fn parse_browser_challenge(payload: &Value, portal_base_url: &str) -> Option<BrowserChallenge> {
    let entries = payload.get("challenges")?.as_array()?;
    let message =
        server_message(payload.get("message")).unwrap_or_else(|| CHALLENGE_COPY.to_owned());
    for entry in entries {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        if entry.get("type").and_then(Value::as_str) != Some("browser") {
            continue;
        }
        let Some(url) = entry.get("url").and_then(Value::as_str) else {
            continue;
        };
        if url.is_empty() || url.chars().any(char::is_control) || !same_origin(url, portal_base_url)
        {
            continue;
        }
        let expires_in = number(entry.get("expires_in"), EXPIRES_DEFAULT_SECONDS)
            .clamp(EXPIRES_MIN_SECONDS, EXPIRES_MAX_SECONDS);
        let interval = number(entry.get("interval"), 2.0).clamp(POLL_MIN_SECONDS, POLL_MAX_SECONDS);
        return Some(BrowserChallenge {
            url: url.to_owned(),
            required: entry.get("required") != Some(&Value::Bool(false)),
            expires_in,
            interval,
            message: message.clone(),
            attempt: 0,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_same_origin_browser_challenge_and_clamps_values() {
        let payload = json!({
            "message": "  check \u{0007} this  ",
            "challenges": [
                {"type": "other", "url": "https://portal.example/x"},
                {"type": "browser", "url": "https://evil.example/x"},
                {"type": "browser", "url": "https://portal.example/check?code=1", "expires_in": 1, "interval": 99},
            ],
        });
        let challenge = parse_browser_challenge(&payload, "https://portal.example").unwrap();
        assert_eq!(challenge.url, "https://portal.example/check?code=1");
        assert!(challenge.required);
        assert_eq!(challenge.expires_in, 30.0);
        assert_eq!(challenge.interval, 5.0);
        assert_eq!(challenge.message, "check this");
        assert_eq!(challenge.attempt, 0);
        assert_eq!(challenge.as_payload()["expires_in"], json!(30));
        assert!(parse_browser_challenge(&payload, "https://other.example").is_none());
        let optional = parse_browser_challenge(
            &json!({"challenges": [{"type": "browser", "url": "http://portal.example:8080/x", "required": false, "expires_in": 5000, "interval": 0}]}),
            "http://portal.example:8080",
        )
        .unwrap();
        assert!(!optional.required);
        assert_eq!(optional.expires_in, 900.0);
        assert_eq!(optional.interval, 1.0);
    }

    #[test]
    fn pending_state_tracks_attempts_outcomes_and_cooldown() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path();
        reset_for_tests();
        let challenge = BrowserChallenge {
            url: "https://portal.example/check".to_owned(),
            required: true,
            expires_in: 600.0,
            interval: 2.0,
            message: CHALLENGE_COPY.to_owned(),
            attempt: 0,
        };
        let first = record_challenge(profile, &challenge, false, 100.0);
        assert_eq!(first.attempt, 0);
        let pending = pending_challenge(profile, 110.0).unwrap();
        assert_eq!(pending["attempt"], 0);
        assert_eq!(pending["expires_in"], 590);
        let second = record_challenge(profile, &challenge, true, 120.0);
        assert_eq!(second.attempt, 1);
        assert_eq!(
            pending_challenge(profile, 120.0).unwrap()["expires_in"],
            580
        );
        assert!(!record_host_outcome(
            profile,
            &challenge.url,
            0,
            "closed",
            120.0
        ));
        assert!(record_host_outcome(
            profile,
            &challenge.url,
            1,
            "closed",
            120.0
        ));
        assert_eq!(
            host_outcome(profile, &second, 120.0).as_deref(),
            Some("closed")
        );
        assert!(pending_challenge(profile, 120.0).is_none());
        // A new foreground attempt reopens the window; a replay does not.
        let replay = record_challenge(profile, &challenge, false, 130.0);
        assert_eq!(replay.attempt, 1);
        assert_eq!(
            host_outcome(profile, &replay, 130.0).as_deref(),
            Some("closed")
        );
        let reopened = record_challenge(profile, &challenge, true, 140.0);
        assert_eq!(reopened.attempt, 2);
        assert_eq!(host_outcome(profile, &reopened, 140.0), None);
        give_up(profile, 140.0, 30.0);
        assert!(gave_up_recently(profile, 150.0));
        assert!(!gave_up_recently(profile, 171.0));
        assert!(pending_challenge(profile, 900.0).is_none());
        clear_pending(profile);
        assert!(pending_challenge(profile, 141.0).is_none());
    }
}
