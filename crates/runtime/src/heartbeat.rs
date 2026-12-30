//! Session heartbeats — recurring re-entry prompts for the current session.
//!
//! Bounded port of `hermes_cli/heartbeat.py` at upstream
//! `403e21026342e4fb5856fee10926213e10b9e678`. State persists under `heartbeat:<session_id>`
//! with the same JSON shape; the clock and state store are injectable so tests never sleep.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::clock::Clock;
use crate::state_meta::StateMetaStore;

pub const MIN_INTERVAL_SECONDS: i64 = 60;
pub const HEARTBEAT_PROMPT_TEMPLATE: &str = "[Heartbeat — recurring instruction, fires every {interval}]\n{prompt}\n\nIf there is nothing meaningful to do or report for this instruction right now, reply briefly that nothing has changed and stop — do not invent work.";

/// Parse `10m` / `every 2h` / `every 90 minutes` (including decimals) into seconds.
pub fn interval_seconds(text: &str) -> Option<i64> {
    let text = text.trim();
    let text = text
        .strip_prefix("every")
        .or_else(|| text.strip_prefix("Every"))
        .or_else(|| text.strip_prefix("EVERY"))
        .unwrap_or(text)
        .trim();
    let split = text
        .find(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
        .unwrap_or(text.len());
    if split == 0 {
        return None;
    }
    let number = text[..split].parse::<f64>().ok()?;
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    let unit = text[split..].trim().to_ascii_lowercase();
    let multiplier = match unit.as_str() {
        "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
        "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
        "d" | "day" | "days" => 86400.0,
        _ => return None,
    };
    Some((number * multiplier) as i64)
}

/// `Some(seconds)` for a valid interval, `Some(-1)` when below `MIN_INTERVAL_SECONDS`, `None`
/// when the text is not an interval at all.
pub fn parse_interval(text: &str) -> Option<i64> {
    let seconds = interval_seconds(text)?;
    Some(if seconds < MIN_INTERVAL_SECONDS {
        -1
    } else {
        seconds
    })
}

pub fn format_interval(seconds: i64) -> String {
    let seconds = seconds.max(0);
    for (unit, suffix) in [(86400, "d"), (3600, "h"), (60, "m")] {
        if seconds % unit == 0 {
            return format!("{}{suffix}", seconds / unit);
        }
    }
    format!("{seconds}s")
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct HeartbeatState {
    pub prompt: String,
    pub interval_seconds: i64,
    pub status: String,
    pub created_at: f64,
    pub last_fired_at: f64,
    pub fire_count: u64,
}

impl Default for HeartbeatState {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            interval_seconds: 0,
            status: "active".to_owned(),
            created_at: 0.0,
            last_fired_at: 0.0,
            fire_count: 0,
        }
    }
}

impl HeartbeatState {
    pub fn from_json(raw: &str) -> Result<Self, String> {
        serde_json::from_str(raw).map_err(|error| error.to_string())
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_owned())
    }

    pub fn is_due(&self, now: f64) -> bool {
        if self.status != "active" || self.prompt.trim().is_empty() || self.interval_seconds <= 0 {
            return false;
        }
        let anchor = if self.last_fired_at > 0.0 {
            self.last_fired_at
        } else {
            self.created_at
        };
        now - anchor >= self.interval_seconds as f64
    }

    pub fn render_prompt(&self) -> String {
        HEARTBEAT_PROMPT_TEMPLATE
            .replace("{interval}", &format_interval(self.interval_seconds))
            .replace("{prompt}", &self.prompt)
    }
}

pub fn heartbeat_key(session_id: &str) -> String {
    format!("heartbeat:{session_id}")
}

pub fn load_heartbeat(store: &dyn StateMetaStore, session_id: &str) -> Option<HeartbeatState> {
    if session_id.is_empty() {
        return None;
    }
    let raw = store.get(&heartbeat_key(session_id)).ok()??;
    let state = HeartbeatState::from_json(&raw).ok()?;
    (state.status != "cleared").then_some(state)
}

pub fn save_heartbeat(
    store: &dyn StateMetaStore,
    session_id: &str,
    state: &HeartbeatState,
) -> bool {
    !session_id.is_empty()
        && store
            .set(&heartbeat_key(session_id), &state.to_json())
            .is_ok()
}

/// Carry a heartbeat across compression session rotation (copy to child, archive parent).
pub fn migrate_heartbeat_to_session(
    store: &dyn StateMetaStore,
    old_session_id: &str,
    new_session_id: &str,
) -> bool {
    if old_session_id.is_empty() || new_session_id.is_empty() || old_session_id == new_session_id {
        return false;
    }
    let Some(state) = load_heartbeat(store, old_session_id) else {
        return false;
    };
    if load_heartbeat(store, new_session_id).is_some() {
        return false;
    }
    if !save_heartbeat(store, new_session_id, &state) {
        return false;
    }
    let mut cleared = state;
    cleared.status = "cleared".to_owned();
    let _ = save_heartbeat(store, old_session_id, &cleared);
    true
}

pub const HEARTBEAT_HELP: &str = "Usage: /heartbeat every <interval> <prompt>\n  /heartbeat every 10m check the deploy\nControls: /heartbeat status · pause · resume · stop";

/// Surface-agnostic `/heartbeat <args>` handler. Mirrors the retired `/loop … --later --forever`
/// surface sidebar controls while keeping the durable `heartbeat:<session_id>` row/driver.
pub fn dispatch_heartbeat_command(mgr: &mut HeartbeatManager, args: &str) -> String {
    let trimmed = args.trim();
    let word = trimmed.to_ascii_lowercase();
    match word.as_str() {
        "" | "status" => return mgr.status_line(),
        "pause" => {
            return match mgr.pause() {
                Some(state) => format!(
                    "⏸ Heartbeat paused: {}\nUse /heartbeat resume to continue.",
                    state.prompt
                ),
                None => "No heartbeat set.".to_owned(),
            };
        }
        "resume" => {
            return match mgr.resume() {
                Some(state) => format!(
                    "▶ Heartbeat resumed (every {}): {}",
                    format_interval(state.interval_seconds),
                    state.prompt
                ),
                None => "No heartbeat to resume.".to_owned(),
            };
        }
        "stop" | "clear" | "cancel" | "off" => {
            return if mgr.clear() {
                "✓ Heartbeat stopped.".to_owned()
            } else {
                "No active heartbeat.".to_owned()
            };
        }
        "help" | "--help" | "-h" => return HEARTBEAT_HELP.to_owned(),
        _ => {}
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or("").trim().to_owned();
    let mut rest = parts.next().unwrap_or("").trim().to_owned();
    let interval_token = if first.eq_ignore_ascii_case("every") {
        let mut after = rest.splitn(2, char::is_whitespace);
        let token = after.next().unwrap_or("").trim().to_owned();
        rest = after.next().unwrap_or("").trim().to_owned();
        token
    } else {
        first
    };
    if interval_token.is_empty() || rest.is_empty() {
        return HEARTBEAT_HELP.to_owned();
    }
    let Some(seconds) = parse_interval(&interval_token) else {
        return format!(
            "/heartbeat: {interval_token:?} is not an interval (try 10m, 2h, every 90 minutes)"
        );
    };
    if seconds < 0 {
        return format!(
            "/heartbeat: interval must be at least {MIN_INTERVAL_SECONDS}s (try 10m, 2h, every 90 minutes)"
        );
    }
    match mgr.set(&rest, seconds) {
        Ok(state) => format!(
            "♥ Heartbeat set (every {}): {}\nUse /heartbeat status · pause · resume · stop.",
            format_interval(state.interval_seconds),
            state.prompt
        ),
        Err(error) => format!("/heartbeat: {error}"),
    }
}

/// Per-session heartbeat state + due-tick decisions. Drivers poll `due_prompt` while idle; a
/// non-None return is the user-role message to inject. The claim is persisted before the turn
/// runs so overlapping polls coalesce, and `abandon_fire` rolls back a failed injection.
pub struct HeartbeatManager {
    session_id: String,
    store: Arc<dyn StateMetaStore>,
    clock: Arc<dyn Clock>,
    state: Option<HeartbeatState>,
    last_claim: Option<(f64, u64)>,
}

impl HeartbeatManager {
    pub fn new(
        session_id: impl Into<String>,
        store: Arc<dyn StateMetaStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let session_id = session_id.into();
        let state = load_heartbeat(&*store, &session_id);
        Self {
            session_id,
            store,
            clock,
            state,
            last_claim: None,
        }
    }

    pub fn now(&self) -> f64 {
        self.clock.now()
    }

    pub fn refresh(&mut self) {
        self.state = load_heartbeat(&*self.store, &self.session_id);
    }

    pub fn state(&self) -> Option<&HeartbeatState> {
        self.state.as_ref()
    }

    pub fn has_heartbeat(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| matches!(state.status.as_str(), "active" | "paused"))
    }

    pub fn is_active(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.status == "active")
    }

    pub fn status_line(&self) -> String {
        let Some(state) = &self.state else {
            return "No heartbeat. Set one with /heartbeat every <interval> <prompt>.".to_owned();
        };
        let every = format_interval(state.interval_seconds);
        let fired = if state.fire_count > 0 {
            format!(", fired {}×", state.fire_count)
        } else {
            String::new()
        };
        if state.status == "active" {
            let anchor = if state.last_fired_at > 0.0 {
                state.last_fired_at
            } else {
                state.created_at
            };
            let next_in =
                ((anchor + state.interval_seconds as f64 - self.clock.now()).max(0.0)) as i64;
            return format!(
                "♥ Heartbeat (every {every}, next in ~{next_in}s{fired}): {}",
                state.prompt
            );
        }
        let icon = if state.status == "paused" { "⏸ " } else { "" };
        format!(
            "{icon}Heartbeat ({}, every {every}{fired}): {}",
            state.status, state.prompt
        )
    }

    pub fn set(&mut self, prompt: &str, interval_seconds: i64) -> Result<HeartbeatState, String> {
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return Err("heartbeat prompt is empty".to_owned());
        }
        if interval_seconds < MIN_INTERVAL_SECONDS {
            return Err(format!("interval must be at least {MIN_INTERVAL_SECONDS}s"));
        }
        let now = self.clock.now();
        self.state = Some(HeartbeatState {
            prompt: prompt.to_owned(),
            interval_seconds,
            status: "active".to_owned(),
            created_at: now,
            last_fired_at: 0.0,
            fire_count: 0,
        });
        save_heartbeat(
            &*self.store,
            &self.session_id,
            self.state.as_ref().expect("set"),
        );
        Ok(self.state.clone().expect("set"))
    }

    fn set_status(&mut self, status: &str, reanchor: bool) -> Option<HeartbeatState> {
        let now = self.clock.now();
        let state = self.state.as_mut()?;
        state.status = status.to_owned();
        if reanchor {
            state.last_fired_at = now;
        }
        save_heartbeat(&*self.store, &self.session_id, state);
        self.state.clone()
    }

    pub fn pause(&mut self) -> Option<HeartbeatState> {
        self.set_status("paused", false)
    }

    pub fn resume(&mut self) -> Option<HeartbeatState> {
        // Re-anchor so resuming doesn't instantly fire a stale tick.
        self.set_status("active", true)
    }

    pub fn clear(&mut self) -> bool {
        let cleared = self.set_status("cleared", false).is_some();
        self.state = None;
        cleared
    }

    pub fn due_prompt(&mut self, now: Option<f64>) -> Option<String> {
        let now = now.unwrap_or_else(|| self.clock.now());
        let snapshot = self.state.clone()?;
        if !snapshot.is_due(now) {
            return None;
        }
        // Compare-and-set on the stored row: another manager may have stopped/replaced it.
        let key = heartbeat_key(&self.session_id);
        let Some(raw) = self.store.get(&key).ok().flatten() else {
            self.state = load_heartbeat(&*self.store, &self.session_id);
            return None;
        };
        let Some(stored) = HeartbeatState::from_json(&raw).ok() else {
            self.state = load_heartbeat(&*self.store, &self.session_id);
            return None;
        };
        if stored.status != "active"
            || (stored.last_fired_at, stored.fire_count)
                != (snapshot.last_fired_at, snapshot.fire_count)
        {
            self.state = Some(stored);
            return None;
        }
        let mut next = snapshot.clone();
        next.last_fired_at = now;
        next.fire_count = next.fire_count.saturating_add(1);
        match self.store.replace(&key, Some(&raw), &next.to_json()) {
            Ok(true) => {
                self.last_claim = Some((snapshot.last_fired_at, snapshot.fire_count));
                self.state = Some(next);
                Some(self.state.as_ref()?.render_prompt())
            }
            Ok(false) | Err(_) => {
                self.state = load_heartbeat(&*self.store, &self.session_id);
                None
            }
        }
    }

    /// Rewind the fire recorded by the last `due_prompt` whose turn never started.
    pub fn abandon_fire(&mut self) -> bool {
        let Some(claim) = self.last_claim.take() else {
            return false;
        };
        let Some(state) = self.state.as_ref() else {
            return false;
        };
        let key = heartbeat_key(&self.session_id);
        let Some(raw) = self.store.get(&key).ok().flatten() else {
            return false;
        };
        let Some(current) = HeartbeatState::from_json(&raw).ok() else {
            return false;
        };
        if current.status != "active"
            || (current.last_fired_at, current.fire_count)
                != (state.last_fired_at, state.fire_count)
        {
            return false;
        }
        let mut restored = state.clone();
        restored.last_fired_at = claim.0;
        restored.fire_count = claim.1;
        match self.store.replace(&key, Some(&raw), &restored.to_json()) {
            Ok(true) => {
                self.state = Some(restored);
                true
            }
            Ok(false) | Err(_) => false,
        }
    }

    pub fn migrate_to(&mut self, new_session_id: &str) -> bool {
        if new_session_id.trim().is_empty() || new_session_id == self.session_id {
            return false;
        }
        let Some(state) = self.state.clone() else {
            return false;
        };
        if load_heartbeat(&*self.store, new_session_id).is_some() {
            return false;
        }
        if !save_heartbeat(&*self.store, new_session_id, &state) {
            return false;
        }
        let mut cleared = state;
        cleared.status = "cleared".to_owned();
        let _ = save_heartbeat(&*self.store, &self.session_id, &cleared);
        self.state = None;
        true
    }
}
