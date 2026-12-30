//! Recurring in-session `/loop` wakeups.
//!
//! Bounded Rust port of `hermes_cli/loops.py` and `session_rules/automation.py::LoopState` at
//! upstream `403e21026342e4fb5856fee10926213e10b9e678`. State lives under `loop:<session_id>` in
//! `state_meta` (the same table as goals and heartbeats); clocks, stores and the `--until` judge
//! are injectable so tests never sleep or touch the network.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::clock::Clock;
use crate::goal::{
    AsyncGoalJudge, GoalJudge, GoalJudgeRequest, GoalVerdict, JUDGE_SYSTEM_PROMPT,
    parse_judge_response,
};
use crate::heartbeat::{
    HeartbeatManager, HeartbeatState, interval_seconds as heartbeat_interval_seconds,
};
use crate::state_meta::StateMetaStore;

pub const DEFAULT_MIN_INTERVAL_SECONDS: i64 = 30;
pub const DEFAULT_MAX_TICKS: usize = 100;
pub const DEFAULT_SELF_PACED_FLOOR_SECONDS: i64 = 60;
pub const DEFAULT_SELF_PACED_CEILING_SECONDS: i64 = 15 * 60;
pub const LOOP_COMPLETE_MARKER: &str = "LOOP_COMPLETE";

pub const WAKEUP_PROMPT_TEMPLATE: &str = "[/loop wakeup #{tick}{cadence}]\nRecurring task: {prompt}\n\nThis is an automatic wakeup from the /loop the user set. Perform the task now against the CURRENT state (re-check files, processes, or services fresh — do not assume anything from earlier iterations still holds). Report concisely what you found or did this iteration.\nIf the task is now complete, no longer applicable, or the thing you were watching has finished, say so and end your reply with LOOP_COMPLETE on its own line — that stops the loop.";

pub const WAKEUP_PROMPT_WITH_UNTIL_TEMPLATE: &str = "[/loop wakeup #{tick}{cadence}]\nRecurring task: {prompt}\n\nStop condition: {until}\n\nThis is an automatic wakeup from the /loop the user set. Perform the task now against the CURRENT state (re-check files, processes, or services fresh — do not assume anything from earlier iterations still holds). Report concisely what you found or did this iteration, and show concrete evidence of the stop condition's status.\nIf the stop condition is met, or the task is no longer applicable, say so and end your reply with LOOP_COMPLETE on its own line — that stops the loop.";

pub const LOOP_HELP: &str = "Usage: /loop [interval] <prompt> [--times N] [--forever] [--later] [--until <condition>]\n  /loop 5m check the deploy status      — first run now, then every 5m\n  /loop every 10m /recap                — loop a slash command\n  /loop keep fixing tests until green   — self-paced (backs off while output is unchanged)\n  /loop 2m poll CI --times 30           — stop after 30 runs (default cap: 100)\n  /loop 10m check CI --later --forever  — first run in 10m, no run limit\n  /loop 5m watch the queue --until queue is empty\n  /loop every 1.5h summarize the inbox  — 1.5h / 90min / 1d spellings work too\nControls: /loop status · /loop pause · /loop resume · /loop stop (or off)\nThe loop also stops itself when the agent replies with LOOP_COMPLETE.";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoopConfig {
    pub min_interval_seconds: i64,
    pub max_ticks: usize,
    pub self_paced_floor_seconds: i64,
    pub self_paced_ceiling_seconds: i64,
}

impl Default for LoopConfig {
    fn default() -> Self {
        Self {
            min_interval_seconds: DEFAULT_MIN_INTERVAL_SECONDS,
            max_ticks: DEFAULT_MAX_TICKS,
            self_paced_floor_seconds: DEFAULT_SELF_PACED_FLOOR_SECONDS,
            self_paced_ceiling_seconds: DEFAULT_SELF_PACED_CEILING_SECONDS,
        }
    }
}

impl LoopConfig {
    pub fn min_interval_seconds(&self) -> i64 {
        self.min_interval_seconds.max(5)
    }

    pub fn max_ticks_default(&self) -> usize {
        self.max_ticks
    }

    pub fn self_paced_floor_seconds(&self) -> i64 {
        self.self_paced_floor_seconds.max(10)
    }

    pub fn self_paced_ceiling_seconds(&self) -> i64 {
        let floor = self.self_paced_floor_seconds();
        self.self_paced_ceiling_seconds.max(floor)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct LoopState {
    pub prompt: String,
    pub status: String,
    pub mode: String,
    pub interval_seconds: f64,
    pub current_delay: f64,
    pub times: usize,
    pub until: String,
    pub max_ticks: usize,
    pub ticks_fired: usize,
    pub created_at: f64,
    pub last_fired_at: f64,
    pub next_due_at: f64,
    pub awaiting_response: bool,
    pub last_response_digest: String,
    pub paused_reason: Option<String>,
    pub last_stop_reason: Option<String>,
    pub route: BTreeMap<String, String>,
    pub queued_turn: String,
    pub quiet: bool,
}

impl Default for LoopState {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            status: "active".to_owned(),
            mode: "interval".to_owned(),
            interval_seconds: 0.0,
            current_delay: 0.0,
            times: 0,
            until: String::new(),
            max_ticks: DEFAULT_MAX_TICKS,
            ticks_fired: 0,
            created_at: 0.0,
            last_fired_at: 0.0,
            next_due_at: 0.0,
            awaiting_response: false,
            last_response_digest: String::new(),
            paused_reason: None,
            last_stop_reason: None,
            route: BTreeMap::new(),
            queued_turn: String::new(),
            quiet: false,
        }
    }
}

impl LoopState {
    pub fn from_json(raw: &str) -> Result<Self, String> {
        serde_json::from_str(raw).map_err(|error| error.to_string())
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_owned())
    }

    pub fn cadence_label(&self) -> String {
        if self.mode == "self_paced" {
            let live = if self.current_delay > 0.0 {
                format!(", currently {}", format_interval(self.current_delay))
            } else {
                String::new()
            };
            format!("self-paced{live}")
        } else {
            format!("every {}", format_interval(self.interval_seconds))
        }
    }

    pub fn remaining_label(&self, now: f64) -> String {
        if self.status != "active" {
            return String::new();
        }
        let remaining = self.next_due_at - now;
        if remaining <= 0.0 {
            "due now".to_owned()
        } else {
            format!("next in {}", format_interval(remaining))
        }
    }
}

pub fn loop_key(session_id: &str) -> String {
    format!("loop:{session_id}")
}

fn parse_state(raw: &str) -> Option<LoopState> {
    LoopState::from_json(raw).ok()
}

fn load_raw(store: &dyn StateMetaStore, session_id: &str) -> (Option<LoopState>, Option<String>) {
    if session_id.is_empty() {
        return (None, None);
    }
    let Ok(Some(raw)) = store.get(&loop_key(session_id)) else {
        return (None, None);
    };
    (parse_state(&raw), Some(raw))
}

/// Load the persisted loop for `session_id` (including `cleared` audit rows).
pub fn load_loop(store: &dyn StateMetaStore, session_id: &str) -> Option<LoopState> {
    load_raw(store, session_id).0
}

pub fn save_loop(store: &dyn StateMetaStore, session_id: &str, state: &LoopState) -> bool {
    !session_id.is_empty() && store.set(&loop_key(session_id), &state.to_json()).is_ok()
}

pub fn clear_loop(store: &dyn StateMetaStore, session_id: &str) {
    if let Some(mut state) = load_loop(store, session_id) {
        state.status = "cleared".to_owned();
        save_loop(store, session_id, &state);
    }
}

/// Every ACTIVE persisted loop (`loop:*` rows), ordered by key.
pub fn list_active_loops(store: &dyn StateMetaStore) -> Vec<(String, LoopState)> {
    let rows = store.list_prefix("loop:").unwrap_or_default();
    rows.into_iter()
        .filter_map(|(key, value)| {
            let session_id = key.strip_prefix("loop:")?;
            if session_id.is_empty() || value.is_empty() {
                return None;
            }
            let state = parse_state(&value)?;
            (state.status == "active").then_some((session_id.to_owned(), state))
        })
        .collect()
}

/// Upstream `store_has_active_loop`: an active row or an unparseable row (unknown => keep scan).
pub fn store_has_active_loop(store: &dyn StateMetaStore) -> Result<bool, String> {
    for (key, value) in store.list_prefix("loop:")? {
        let state = parse_state(&value);
        let active = match state {
            None => true,
            Some(state) => state.status == "active",
        };
        if active {
            let _ = key;
            return Ok(true);
        }
    }
    Ok(false)
}

/// Carry a loop across compression session rotation (copy to child, archive parent).
pub fn migrate_loop_to_session(
    store: &dyn StateMetaStore,
    old_session_id: &str,
    new_session_id: &str,
) -> bool {
    if old_session_id.is_empty() || new_session_id.is_empty() || old_session_id == new_session_id {
        return false;
    }
    let Some(state) = load_loop(store, old_session_id) else {
        return false;
    };
    if state.status == "cleared" || load_loop(store, new_session_id).is_some() {
        return false;
    }
    if !save_loop(store, new_session_id, &state) {
        return false;
    }
    clear_loop(store, old_session_id);
    true
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedLoopArgs {
    pub interval_seconds: Option<i64>,
    pub prompt: String,
    pub times: usize,
    pub until: String,
    pub error: Option<String>,
    pub forever: bool,
    pub later: bool,
}

fn interval_token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:(\d+)h)?(?:(\d+)m)?(?:(\d+)s)?$").expect("interval regex")
    })
}

fn loop_complete_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?im)^\s*LOOP_COMPLETE\s*[.!]?\s*$").expect("loop complete regex")
    })
}

/// Total seconds for `30s` / `5m` / `2h` / `1h30m` (and heartbeat's `1.5h` / `90min` / `1d`).
pub fn parse_interval_token(token: &str) -> Option<i64> {
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    let total = if let Some(captures) = interval_token_regex().captures(token) {
        if captures.get(1).is_none() && captures.get(2).is_none() && captures.get(3).is_none() {
            return None;
        }
        let part = |index: usize| -> i64 {
            captures
                .get(index)
                .and_then(|value| value.as_str().parse::<i64>().ok())
                .unwrap_or(0)
        };
        part(1) * 3600 + part(2) * 60 + part(3)
    } else if !token.chars().any(char::is_whitespace) {
        heartbeat_interval_seconds(token)?
    } else {
        return None;
    };
    (total > 0).then_some(total)
}

fn strip_flag(raw: &str, flag: &str) -> (bool, String) {
    let pattern = format!(r"(?i)(?:^|\s)--{}(?:\s|$)", regex::escape(flag));
    let Ok(regex) = Regex::new(&pattern) else {
        return (false, raw.to_owned());
    };
    let present = regex.is_match(raw);
    if !present {
        return (false, raw.to_owned());
    }
    let stripped = regex.replace_all(raw, " ").trim().to_owned();
    (true, stripped)
}

/// Parse `/loop [interval] <prompt> [--times N] [--until ...] [--forever] [--later]`.
pub fn parse_loop_args(text: &str) -> ParsedLoopArgs {
    let mut result = ParsedLoopArgs::default();
    let mut raw = text.trim().to_owned();
    if raw.is_empty() {
        result.error = Some("empty".to_owned());
        return result;
    }
    for flag in ["forever", "later"] {
        let (present, stripped) = strip_flag(&raw, flag);
        if flag == "forever" {
            result.forever = present;
        } else {
            result.later = present;
        }
        raw = stripped;
    }

    let times_regex = Regex::new(r"\s--times\s+(\S+)").expect("times regex");
    if let Some(captures) = times_regex.captures(&raw) {
        let token = captures.get(1).map(|m| m.as_str()).unwrap_or("");
        match token.parse::<i64>() {
            Ok(value) if value >= 1 => result.times = value as usize,
            _ => {
                result.error = Some(format!("--times expects a positive integer, got '{token}'"));
                return result;
            }
        }
        let whole = captures.get(0).expect("whole match");
        raw = format!("{}{}", &raw[..whole.start()], &raw[whole.end()..])
            .trim()
            .to_owned();
    }

    let until_regex = Regex::new(r"(?s)\s--until\s+(.+)$").expect("until regex");
    if let Some(captures) = until_regex.captures(&raw) {
        result.until = captures
            .get(1)
            .map(|m| m.as_str().trim().to_owned())
            .unwrap_or_default();
        let whole = captures.get(0).expect("whole match");
        raw = raw[..whole.start()].trim().to_owned();
    }

    let mut tokens = raw.splitn(2, char::is_whitespace);
    let mut first_token = tokens.next().unwrap_or("").trim().to_owned();
    let mut rest = tokens.next().unwrap_or("").trim().to_owned();
    if first_token.eq_ignore_ascii_case("every") && !rest.is_empty() {
        let mut after = rest.splitn(2, char::is_whitespace);
        first_token = after.next().unwrap_or("").trim().to_owned();
        rest = after.next().unwrap_or("").trim().to_owned();
    }
    if let Some(seconds) = parse_interval_token(&first_token) {
        result.interval_seconds = Some(seconds);
        result.prompt = rest.trim().to_owned();
    } else if first_token.is_empty() {
        result.prompt = rest;
    } else if rest.is_empty() {
        result.prompt = first_token;
    } else {
        result.prompt = format!("{first_token} {rest}");
    }
    if result.prompt.trim().is_empty() {
        result.error = Some("missing prompt (usage: /loop [interval] <prompt>)".to_owned());
        return result;
    }
    result.prompt = result.prompt.trim().to_owned();
    result
}

/// Render seconds as `1h30m` / `5m` / `30s`.
pub fn format_interval(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as i64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    let mut parts = Vec::new();
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if secs > 0 || parts.is_empty() {
        parts.push(format!("{secs}s"));
    }
    parts.join("")
}

/// True when the reply ends with the `LOOP_COMPLETE` marker on its own line.
pub fn response_signals_complete(response: &str) -> bool {
    !response.is_empty() && loop_complete_regex().is_match(response)
}

/// Whitespace-normalized digest with clock/date/duration tokens removed for self-paced backoff.
pub fn digest_response(response: &str) -> String {
    use sha2::{Digest, Sha256};
    let lowered = response.trim().to_ascii_lowercase();
    let time_re = Regex::new(r"\d{1,2}:\d{2}(:\d{2})?").expect("time regex");
    let date_re = Regex::new(r"\d{4}-\d{2}-\d{2}").expect("date regex");
    let duration_re =
        Regex::new(r"\b\d+(\.\d+)?\s*(s|sec|secs|seconds|m|min|mins|minutes|h|hr|hrs|hours)\b")
            .expect("duration regex");
    let whitespace_re = Regex::new(r"\s+").expect("whitespace regex");
    let text = time_re.replace_all(&lowered, "");
    let text = date_re.replace_all(&text, "");
    let text = duration_re.replace_all(&text, "");
    let text = whitespace_re.replace_all(&text, " ").trim().to_owned();
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LoopTickDecision {
    pub status: Option<String>,
    pub stopped: bool,
    pub reason: String,
    pub message: String,
}

impl LoopTickDecision {
    fn new(status: Option<&str>, stopped: bool, reason: &str, message: &str) -> Self {
        Self {
            status: status.map(str::to_owned),
            stopped,
            reason: reason.to_owned(),
            message: message.to_owned(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "status": self.status,
            "stopped": self.stopped,
            "reason": self.reason,
            "message": self.message,
        })
    }
}

fn ticks_label(count: usize) -> String {
    format!("{count} tick{}", if count == 1 { "" } else { "s" })
}

fn dash(reason: Option<&str>) -> String {
    reason
        .filter(|reason| !reason.trim().is_empty())
        .map(|reason| format!(" — {reason}"))
        .unwrap_or_default()
}

pub struct LoopManager {
    session_id: String,
    store: Arc<dyn StateMetaStore>,
    clock: Arc<dyn Clock>,
    config: LoopConfig,
    state: Option<LoopState>,
    raw: Option<String>,
}

impl LoopManager {
    pub fn new(
        session_id: impl Into<String>,
        store: Arc<dyn StateMetaStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self::with_config(session_id, store, clock, LoopConfig::default())
    }

    pub fn with_config(
        session_id: impl Into<String>,
        store: Arc<dyn StateMetaStore>,
        clock: Arc<dyn Clock>,
        config: LoopConfig,
    ) -> Self {
        let session_id = session_id.into();
        let (state, raw) = load_raw(&*store, &session_id);
        Self {
            session_id,
            store,
            clock,
            config,
            state,
            raw,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn config(&self) -> &LoopConfig {
        &self.config
    }

    pub fn state(&self) -> Option<&LoopState> {
        self.state.as_ref()
    }

    pub fn refresh(&mut self) {
        let (state, raw) = load_raw(&*self.store, &self.session_id);
        self.state = state;
        self.raw = raw;
    }

    pub fn is_active(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.status == "active")
    }

    pub fn has_loop(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| matches!(state.status.as_str(), "active" | "paused"))
    }

    pub fn owns_tick(&self, claim: &str) -> bool {
        !claim.is_empty()
            && self.state.as_ref().is_some_and(|state| {
                state.status == "active" && state.awaiting_response && state.queued_turn == claim
            })
    }

    fn save(&mut self) {
        if let Some(state) = &self.state {
            let raw = state.to_json();
            if save_loop(&*self.store, &self.session_id, state) {
                self.raw = Some(raw);
            }
        }
    }

    fn save_claimed(&mut self) -> bool {
        let Some(state) = &self.state else {
            return false;
        };
        let Some(raw) = &self.raw else {
            return false;
        };
        let current = self.store.get(&loop_key(&self.session_id)).ok().flatten();
        let new = state.to_json();
        if current.as_deref() != Some(raw.as_str()) {
            self.refresh();
            return false;
        }
        if self.store.set(&loop_key(&self.session_id), &new).is_ok() {
            self.raw = Some(new);
            true
        } else {
            false
        }
    }

    pub fn status_line(&self) -> String {
        let Some(state) = &self.state else {
            return "No loop set. Start one with /loop [interval] <prompt>.".to_owned();
        };
        if state.status == "cleared" {
            return "No loop set. Start one with /loop [interval] <prompt>.".to_owned();
        }
        let fired = ticks_label(state.ticks_fired);
        let caps = if state.times > 0 {
            vec![format!("{}/{} runs", state.ticks_fired, state.times)]
        } else if state.max_ticks > 0 {
            vec![format!("{}/{} budget", state.ticks_fired, state.max_ticks)]
        } else if state.ticks_fired > 0 {
            vec!["no limit".to_owned(), fired.clone()]
        } else {
            vec!["no limit".to_owned()]
        };
        let mut caps = caps;
        if !state.until.is_empty() {
            caps.push(format!("until: {}", state.until));
        }
        let meta = format!("{}, {}", state.cadence_label(), caps.join(", "));
        if state.status == "active" {
            let remaining = state.remaining_label(self.clock.now());
            let tail = if state.awaiting_response {
                ", wakeup running".to_owned()
            } else if remaining.is_empty() {
                String::new()
            } else {
                format!(", {remaining}")
            };
            return format!("↻ Loop (active, {meta}{tail}): {}", state.prompt);
        }
        if state.status == "paused" {
            return format!(
                "⏸ Loop (paused, {meta}{}): {}",
                dash(state.paused_reason.as_deref()),
                state.prompt
            );
        }
        if state.status == "done" {
            return format!(
                "✓ Loop finished ({fired}{}): {}",
                dash(state.last_stop_reason.as_deref()),
                state.prompt
            );
        }
        format!("Loop ({}, {meta}): {}", state.status, state.prompt)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set(
        &mut self,
        prompt: &str,
        interval_seconds: Option<i64>,
        times: usize,
        until: &str,
        route: Option<&BTreeMap<String, String>>,
        forever: bool,
        later: bool,
    ) -> Result<LoopState, String> {
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return Err("loop prompt is empty".to_owned());
        }
        let now = self.clock.now();
        let self_paced = interval_seconds.is_none();
        let interval = if self_paced {
            0.0
        } else {
            interval_seconds
                .unwrap_or_default()
                .max(self.config.min_interval_seconds()) as f64
        };
        let current_delay = if self_paced {
            self.config.self_paced_floor_seconds() as f64
        } else {
            interval
        };
        let mut state = LoopState {
            prompt: prompt.to_owned(),
            status: "active".to_owned(),
            mode: if self_paced {
                "self_paced".to_owned()
            } else {
                "interval".to_owned()
            },
            interval_seconds: interval,
            current_delay,
            times,
            until: until.trim().to_owned(),
            max_ticks: if forever {
                0
            } else {
                self.config.max_ticks_default()
            },
            created_at: now,
            next_due_at: now,
            route: route.cloned().unwrap_or_default(),
            quiet: forever && later,
            ..LoopState::default()
        };
        if later {
            state.next_due_at = now + state.current_delay;
        }
        self.state = Some(state);
        self.save();
        Ok(self.state.clone().expect("set above"))
    }

    pub fn pause(&mut self, reason: &str) -> Option<LoopState> {
        let state = self.state.as_mut()?;
        if !matches!(state.status.as_str(), "active" | "paused") {
            return None;
        }
        state.status = "paused".to_owned();
        state.paused_reason = Some(reason.to_owned());
        state.awaiting_response = false;
        state.queued_turn.clear();
        self.save();
        self.state.clone()
    }

    pub fn resume(&mut self) -> Option<LoopState> {
        let state = self.state.as_mut()?;
        if state.status == "cleared" {
            return None;
        }
        state.status = "active".to_owned();
        state.paused_reason = None;
        state.awaiting_response = false;
        state.queued_turn.clear();
        let delay = if state.current_delay > 0.0 {
            state.current_delay
        } else if state.interval_seconds > 0.0 {
            state.interval_seconds
        } else {
            self.config.self_paced_floor_seconds() as f64
        };
        state.next_due_at = self.clock.now() + delay.min(5.0);
        self.save();
        self.state.clone()
    }

    pub fn clear(&mut self) -> bool {
        let Some(state) = self.state.as_mut() else {
            return false;
        };
        if state.status == "cleared" {
            return false;
        }
        state.status = "cleared".to_owned();
        self.save();
        self.state = None;
        true
    }

    pub fn is_due(&self, now: Option<f64>) -> bool {
        let Some(state) = &self.state else {
            return false;
        };
        let now = now.unwrap_or_else(|| self.clock.now());
        // A freshly scheduled immediate loop (next_due_at == created_at) is due even if the
        // wall clock stepped backward between scheduling and the first tick.
        let first_immediate = state.ticks_fired == 0
            && state.last_fired_at == 0.0
            && state.next_due_at <= state.created_at;
        state.status == "active"
            && !state.awaiting_response
            && (first_immediate || now >= state.next_due_at)
    }

    pub fn fire_tick(&mut self) -> Option<String> {
        let now = self.clock.now();
        if !self.is_due(Some(now)) {
            return None;
        }
        let state = self.state.as_mut()?;
        state.ticks_fired = state.ticks_fired.saturating_add(1);
        state.last_fired_at = now;
        state.awaiting_response = true;
        state.queued_turn = uuid::Uuid::new_v4().simple().to_string();
        let delay = if state.current_delay > 0.0 {
            state.current_delay
        } else if state.interval_seconds > 0.0 {
            state.interval_seconds
        } else {
            self.config.self_paced_floor_seconds() as f64
        };
        state.next_due_at = state.last_fired_at + delay;
        if !self.save_claimed() {
            return None;
        }
        let state = self.state.as_ref()?;
        if state.prompt.trim_start().starts_with('/') {
            return Some(state.prompt.trim().to_owned());
        }
        let cadence = if state.mode == "interval" {
            format!(", {}", state.cadence_label())
        } else {
            ", self-paced".to_owned()
        };
        let template = if state.until.is_empty() {
            WAKEUP_PROMPT_TEMPLATE
        } else {
            WAKEUP_PROMPT_WITH_UNTIL_TEMPLATE
        };
        Some(
            template
                .replace("{tick}", &state.ticks_fired.to_string())
                .replace("{cadence}", &cadence)
                .replace("{prompt}", &state.prompt)
                .replace("{until}", &state.until),
        )
    }

    /// Roll back a fired tick whose injection failed (nothing ran).
    pub fn abandon_tick(&mut self) -> bool {
        let Some(state) = self.state.as_mut() else {
            return false;
        };
        if !state.awaiting_response {
            return false;
        }
        state.awaiting_response = false;
        state.queued_turn.clear();
        state.ticks_fired = state.ticks_fired.saturating_sub(1);
        self.save_claimed()
    }

    fn stop_tick(&mut self, status: &str, reason: &str, message: &str) -> LoopTickDecision {
        if let Some(state) = self.state.as_mut() {
            state.status = status.to_owned();
            if status == "done" {
                state.last_stop_reason = Some(reason.to_owned());
            } else {
                state.paused_reason = Some(reason.to_owned());
            }
        }
        if !self.save_claimed() {
            return self.claim_lost();
        }
        LoopTickDecision::new(Some(status), true, reason, message)
    }

    fn claim_lost(&self) -> LoopTickDecision {
        LoopTickDecision::new(
            self.state.as_ref().map(|state| state.status.as_str()),
            false,
            "tick claim lost",
            "",
        )
    }

    fn no_tick(&self) -> LoopTickDecision {
        LoopTickDecision::new(
            self.state.as_ref().map(|state| state.status.as_str()),
            false,
            "no tick in flight",
            "",
        )
    }

    fn begin_complete(&mut self) -> Result<(f64, usize, String), LoopTickDecision> {
        let has_state = self.state.is_some();
        let awaiting = self
            .state
            .as_ref()
            .is_some_and(|state| state.awaiting_response);
        if !has_state || !awaiting {
            return Err(self.no_tick());
        }
        let now = self.clock.now();
        let state = self.state.as_mut().expect("checked");
        state.awaiting_response = false;
        state.queued_turn.clear();
        let ticks = state.ticks_fired;
        let fired = ticks_label(ticks);
        Ok((now, ticks, fired))
    }

    fn after_until_verdict(
        &mut self,
        now: f64,
        fired: &str,
        verdict: GoalVerdict,
        reason: &str,
    ) -> Option<LoopTickDecision> {
        match verdict {
            GoalVerdict::Done => Some(self.stop_tick(
                "done",
                &format!("stop condition met: {reason}"),
                &format!("✓ Loop finished after {fired} — {reason}"),
            )),
            GoalVerdict::Blocked => {
                let why = format!("stop condition judged unachievable: {reason}");
                Some(self.stop_tick(
                    "paused",
                    &why,
                    &format!(
                        "⏸ Loop paused — {why}. /loop resume to keep going, /loop stop to end it."
                    ),
                ))
            }
            _ => {
                let _ = now;
                None
            }
        }
    }

    fn finish_tick(&mut self, now: f64, last_response: &str) -> LoopTickDecision {
        let Some(state) = self.state.as_ref() else {
            return self.no_tick();
        };
        let times = state.times;
        let ticks_fired = state.ticks_fired;
        let max_ticks = state.max_ticks;
        if times > 0 && ticks_fired >= times {
            return self.stop_tick(
                "done",
                &format!("completed the requested {times} runs"),
                &format!("✓ Loop finished — ran {times}/{times} times."),
            );
        }
        if max_ticks > 0 && ticks_fired >= max_ticks {
            return self.stop_tick(
                "paused",
                &format!("tick budget exhausted ({ticks_fired}/{max_ticks})"),
                &format!(
                    "⏸ Loop paused — {ticks_fired}/{max_ticks} ticks used (loops.max_ticks). /loop resume to keep going, /loop stop to end it."
                ),
            );
        }
        let self_paced = state.mode == "self_paced";
        if self_paced {
            let digest = digest_response(last_response);
            let floor = self.config.self_paced_floor_seconds() as f64;
            let ceiling = self.config.self_paced_ceiling_seconds() as f64;
            if let Some(state) = self.state.as_mut() {
                if !digest.is_empty() && digest == state.last_response_digest {
                    state.current_delay = (state.current_delay.max(floor) * 2.0).min(ceiling);
                } else {
                    state.current_delay = floor;
                }
                state.last_response_digest = digest;
            }
        } else if let Some(state) = self.state.as_mut() {
            state.current_delay = state.interval_seconds;
        }
        if let Some(state) = self.state.as_mut() {
            state.next_due_at = now + state.current_delay;
        }
        if !self.save_claimed() {
            return self.claim_lost();
        }
        LoopTickDecision::new(Some("active"), false, "loop continues", "")
    }

    pub fn complete_tick(
        &mut self,
        last_response: &str,
        judge: &dyn GoalJudge,
    ) -> LoopTickDecision {
        let (now, _ticks, fired) = match self.begin_complete() {
            Ok(value) => value,
            Err(decision) => return decision,
        };
        if response_signals_complete(last_response) {
            return self.stop_tick(
                "done",
                "agent signaled the task is complete",
                &format!("✓ Loop finished after {fired} — task complete."),
            );
        }
        let until = self
            .state
            .as_ref()
            .map(|state| state.until.clone())
            .unwrap_or_default();
        if !until.is_empty() && !last_response.trim().is_empty() {
            let request = GoalJudgeRequest {
                goal: &until,
                last_response,
                subgoals: &[],
                contract: None,
                background: &[],
                active_delegations: 0,
                now,
            };
            let (verdict, reason) = match judge.judge(&request) {
                Ok(raw) => {
                    let parsed = parse_judge_response(&raw);
                    (parsed.verdict, parsed.reason)
                }
                Err(error) => (
                    GoalVerdict::Continue,
                    format!("judge unavailable: {}", error.message),
                ),
            };
            if let Some(decision) = self.after_until_verdict(now, &fired, verdict, &reason) {
                return decision;
            }
        }
        self.finish_tick(now, last_response)
    }

    pub async fn complete_tick_async(
        &mut self,
        last_response: &str,
        judge: &dyn AsyncGoalJudge,
    ) -> LoopTickDecision {
        let (now, _ticks, fired) = match self.begin_complete() {
            Ok(value) => value,
            Err(decision) => return decision,
        };
        if response_signals_complete(last_response) {
            return self.stop_tick(
                "done",
                "agent signaled the task is complete",
                &format!("✓ Loop finished after {fired} — task complete."),
            );
        }
        let until = self
            .state
            .as_ref()
            .map(|state| state.until.clone())
            .unwrap_or_default();
        if !until.is_empty() && !last_response.trim().is_empty() {
            let prompt = GoalJudgeRequest {
                goal: &until,
                last_response,
                subgoals: &[],
                contract: None,
                background: &[],
                active_delegations: 0,
                now,
            }
            .user_prompt();
            let (verdict, reason) = match judge.judge_prompt(JUDGE_SYSTEM_PROMPT, &prompt).await {
                Ok(raw) => {
                    let parsed = parse_judge_response(&raw);
                    (parsed.verdict, parsed.reason)
                }
                Err(error) => (
                    GoalVerdict::Continue,
                    format!("judge unavailable: {}", error.message),
                ),
            };
            if let Some(decision) = self.after_until_verdict(now, &fired, verdict, &reason) {
                return decision;
            }
        }
        self.finish_tick(now, last_response)
    }

    pub fn migrate_to(&mut self, new_session_id: &str) -> bool {
        if !migrate_loop_to_session(&*self.store, &self.session_id, new_session_id) {
            return false;
        }
        self.state = None;
        self.raw = None;
        true
    }
}

/// Saved heartbeat rendered as the loop it is (`/heartbeat` rows retain their own `heartbeat:` row).
pub fn saved_heartbeat_line(state: &HeartbeatState, now: f64) -> String {
    let every = format!(
        "every {}, no limit",
        format_interval(state.interval_seconds as f64)
    );
    let fired = if state.fire_count > 0 {
        format!(", {}", ticks_label(state.fire_count as usize))
    } else {
        String::new()
    };
    if state.status == "active" {
        let anchor = if state.last_fired_at > 0.0 {
            state.last_fired_at
        } else {
            state.created_at
        };
        let next_in = ((anchor + state.interval_seconds as f64) - now).max(0.0);
        format!(
            "↻ Loop (active, {every}{fired}, next in {}): {}",
            format_interval(next_in),
            state.prompt
        )
    } else {
        format!(
            "⏸ Loop ({}, {every}{fired}): {}",
            state.status, state.prompt
        )
    }
}

pub fn heartbeat_control_output(heartbeat: &mut HeartbeatManager, word: &str) -> String {
    match word {
        "pause" => match heartbeat.pause() {
            Some(state) => format!(
                "⏸ Loop paused: {}\nUse /loop resume to continue.",
                state.prompt
            ),
            None => "No loop set.".to_owned(),
        },
        "resume" => match heartbeat.resume() {
            Some(state) => format!(
                "▶ Loop resumed (every {}): {}",
                format_interval(state.interval_seconds as f64),
                state.prompt
            ),
            None => "No loop to resume.".to_owned(),
        },
        "stop" | "clear" | "cancel" | "off" => {
            if heartbeat.clear() {
                "✓ Loop stopped.".to_owned()
            } else {
                "No active loop.".to_owned()
            }
        }
        _ => String::new(),
    }
}

fn heartbeat_control(
    mgr: &LoopManager,
    heartbeat: Option<&mut HeartbeatManager>,
    word: &str,
) -> Option<LoopCommandResult> {
    let heartbeat = heartbeat?;
    if !heartbeat.has_heartbeat() {
        return None;
    }
    if word.is_empty() || word == "status" {
        let mut lines = Vec::new();
        if mgr.has_loop() {
            lines.push(mgr.status_line());
        }
        if let Some(state) = heartbeat.state() {
            lines.push(saved_heartbeat_line(state, heartbeat.now()));
        }
        return Some(LoopCommandResult {
            output: lines.join("\n"),
            created: false,
            heartbeat: None,
        });
    }
    if !matches!(
        word,
        "pause" | "resume" | "stop" | "clear" | "cancel" | "off"
    ) {
        return None;
    }
    let revivable = word == "resume"
        && mgr.state().is_some()
        && mgr.state().is_some_and(|state| state.status != "cleared");
    if mgr.has_loop() || revivable {
        return None;
    }
    Some(LoopCommandResult {
        output: heartbeat_control_output(heartbeat, word),
        created: false,
        heartbeat: Some(word.to_owned()),
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoopCommandResult {
    pub output: String,
    pub created: bool,
    pub heartbeat: Option<String>,
}

/// Surface-agnostic `/loop <args>` handler.
pub fn dispatch_loop_command(
    mgr: &mut LoopManager,
    args: &str,
    route: Option<&BTreeMap<String, String>>,
    heartbeat: Option<&mut HeartbeatManager>,
) -> LoopCommandResult {
    let arg = args.trim();
    let word = arg.to_ascii_lowercase();
    match word.as_str() {
        "" | "status" => {
            if let Some(result) = heartbeat_control(mgr, heartbeat, word.as_str()) {
                return result;
            }
            return LoopCommandResult {
                output: mgr.status_line(),
                created: false,
                heartbeat: None,
            };
        }
        "pause" => {
            if let Some(result) = heartbeat_control(mgr, heartbeat, "pause") {
                return result;
            }
            return LoopCommandResult {
                output: match mgr.pause("user-paused") {
                    Some(state) => format!(
                        "⏸ Loop paused: {}\nUse /loop resume to continue.",
                        state.prompt
                    ),
                    None => "No loop set.".to_owned(),
                },
                created: false,
                heartbeat: None,
            };
        }
        "resume" => {
            if let Some(result) = heartbeat_control(mgr, heartbeat, "resume") {
                return result;
            }
            return LoopCommandResult {
                output: match mgr.resume() {
                    Some(state) => format!(
                        "▶ Loop resumed ({}): {}",
                        state.cadence_label(),
                        state.prompt
                    ),
                    None => "No loop to resume.".to_owned(),
                },
                created: false,
                heartbeat: None,
            };
        }
        "stop" | "clear" | "cancel" | "off" => {
            if let Some(result) = heartbeat_control(mgr, heartbeat, word.as_str()) {
                return result;
            }
            return LoopCommandResult {
                output: if mgr.clear() {
                    "✓ Loop stopped.".to_owned()
                } else {
                    "No active loop.".to_owned()
                },
                created: false,
                heartbeat: None,
            };
        }
        "help" | "--help" | "-h" => {
            return LoopCommandResult {
                output: LOOP_HELP.to_owned(),
                created: false,
                heartbeat: None,
            };
        }
        _ => {}
    }

    let parsed = parse_loop_args(arg);
    if let Some(error) = &parsed.error {
        return LoopCommandResult {
            output: if error == "empty" {
                "Usage: /loop [interval] <prompt> — see /loop help.".to_owned()
            } else {
                format!("/loop: {error}")
            },
            created: false,
            heartbeat: None,
        };
    }
    let replacing = mgr.has_loop();
    let state = match mgr.set(
        &parsed.prompt,
        parsed.interval_seconds,
        parsed.times,
        &parsed.until,
        route,
        parsed.forever,
        parsed.later,
    ) {
        Ok(state) => state,
        Err(error) => {
            return LoopCommandResult {
                output: format!("/loop: {error}"),
                created: false,
                heartbeat: None,
            };
        }
    };
    let mut lines = vec![format!(
        "↻ Loop set ({}): {}",
        state.cadence_label(),
        state.prompt
    )];
    if replacing {
        lines.push("(replaced the previous loop for this session)".to_owned());
    }
    if let Some(requested) = parsed.interval_seconds
        && requested < state.interval_seconds as i64
    {
        lines.push(format!(
            "(interval raised to the {} minimum — loops.min_interval_seconds)",
            format_interval(state.interval_seconds)
        ));
    }
    if state.mode == "self_paced" {
        lines.push(format!(
            "Self-paced: first check in {}; backs off up to {} while nothing changes.",
            format_interval(state.current_delay),
            format_interval(mgr.config().self_paced_ceiling_seconds() as f64)
        ));
    }
    if state.times > 0 {
        lines.push(format!(
            "Runs {} time{}, then stops.",
            state.times,
            if state.times == 1 { "" } else { "s" }
        ));
    }
    if !state.until.is_empty() {
        lines.push(format!("Stops when: {}", state.until));
    }
    if state.times == 0 && state.max_ticks > 0 {
        lines.push(format!(
            "Backstop budget: {} ticks (loops.max_ticks; 0 = unlimited).",
            state.max_ticks
        ));
    } else if state.times == 0 {
        lines.push("No run limit: runs until /loop stop.".to_owned());
    }
    let first = if state.next_due_at <= state.created_at {
        "fires now, then on the cadence above".to_owned()
    } else {
        format!(
            "in {}",
            format_interval(state.next_due_at - state.created_at)
        )
    };
    lines.push(format!(
        "First wakeup {first}. Controls: /loop status · pause · resume · stop."
    ));
    LoopCommandResult {
        output: lines.join("\n"),
        created: true,
        heartbeat: None,
    }
}
