//! Matrix opt-in offline catch-up replay, ported from upstream
//! `plugins/platforms/matrix/adapter_catch_up.py`.
//!
//! With `platforms.matrix.extra.catch_up_window_seconds` set (clamped to 0..86400), an inbound
//! adapter checkpoints its `/sync` `next_batch` token to
//! `<profile>/platforms/matrix/store/sync_token.json` before dispatching each batch and resumes
//! from the saved cursor on the next start. Events older than the window, older than the saved
//! checkpoint, in rooms the bot just joined, or over the per-room/overall replay caps stay
//! ignored. Rate-limited catch-up syncs keep the cursor; other failures fall back to a tokenless
//! initial sync.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub const MAX_CATCH_UP_WINDOW_SECONDS: u64 = 86_400;
const STARTUP_GRACE_SECONDS: f64 = 5.0;
const PER_ROOM_CAP: usize = 20;
const TOTAL_CAP: usize = 100;
const CHECKPOINT_FILE: &str = "sync_token.json";

/// Parse `catch_up_window_seconds` (0..86400; invalid values disable catch-up).
pub fn resolve_catch_up_window(extra: &std::collections::BTreeMap<String, Value>) -> u64 {
    let raw = extra.get("catch_up_window_seconds");
    let seconds = match raw {
        Some(Value::Number(number)) => number.as_i64().unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    };
    seconds.clamp(0, MAX_CATCH_UP_WINDOW_SECONDS as i64) as u64
}

/// Directory holding the per-profile Matrix sync checkpoint (upstream `platforms/matrix/store`).
pub fn store_dir(profile: &Path) -> PathBuf {
    profile.join("platforms").join("matrix").join("store")
}

/// Path of the persisted `/sync` cursor.
pub fn checkpoint_path(profile: &Path) -> PathBuf {
    store_dir(profile).join(CHECKPOINT_FILE)
}

/// Load `(next_batch, saved_at)` for *user_id*; absent/corrupt/foreign checkpoints are ignored.
pub fn load_since(profile: &Path, user_id: &str) -> Option<(String, f64)> {
    let text = fs::read_to_string(checkpoint_path(profile)).ok()?;
    let text = text.trim_start_matches('\u{feff}');
    let data: Value = serde_json::from_str(text).ok()?;
    let object = data.as_object()?;
    if object.get("user_id").and_then(Value::as_str) != Some(user_id) {
        return None;
    }
    let token = object
        .get("next_batch")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())?
        .to_owned();
    let saved_at = object
        .get("saved_at")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())?;
    Some((token, saved_at))
}

/// Persist the `/sync` cursor atomically (temp file + rename); failures leave no temp file behind.
pub fn save_checkpoint(
    profile: &Path,
    user_id: &str,
    token: &str,
    saved_at: f64,
) -> io::Result<()> {
    if token.is_empty() || user_id.is_empty() {
        return Ok(());
    }
    let directory = store_dir(profile);
    fs::create_dir_all(&directory)?;
    let path = directory.join(CHECKPOINT_FILE);
    let temporary = directory.join(format!("{CHECKPOINT_FILE}.tmp"));
    let body = json!({"user_id": user_id, "next_batch": token, "saved_at": saved_at});
    let bytes = serde_json::to_vec(&body)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let write_result = (|| -> io::Result<()> {
        fs::write(&temporary, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&temporary, &path)
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write_result
}

/// Remove a stale checkpoint when catch-up is disabled (best-effort; missing is fine).
pub fn remove_checkpoint(profile: &Path) -> io::Result<()> {
    let path = checkpoint_path(profile);
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn joined_since_checkpoint(event: &Value, user_id: &str, saved_at: f64) -> bool {
    let type_matches = event.get("type").and_then(Value::as_str) == Some("m.room.member");
    if !type_matches {
        return false;
    }
    let state_key_matches = event
        .get("state_key")
        .and_then(Value::as_str)
        .map(|key| key.trim().to_lowercase())
        == Some(user_id.trim().to_lowercase());
    if !state_key_matches {
        return false;
    }
    if event
        .get("content")
        .and_then(|content| content.get("membership"))
        .and_then(Value::as_str)
        != Some("join")
    {
        return false;
    }
    let previous = event
        .pointer("/unsigned/prev_content/membership")
        .and_then(Value::as_str);
    if previous == Some("join") {
        return false;
    }
    let timestamp = event
        .get("origin_server_ts")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        / 1000.0;
    timestamp >= saved_at - STARTUP_GRACE_SECONDS
}

/// Pick event ids exempt from the startup grace filter for a resumed catch-up sync.
pub fn select_catch_up_ids(
    sync_data: &Value,
    startup_ts: f64,
    window: u64,
    saved_at: f64,
    user_id: &str,
) -> HashSet<String> {
    let mut candidates: Vec<(f64, String)> = Vec::new();
    let oldest = (startup_ts - window as f64).max(saved_at - STARTUP_GRACE_SECONDS);
    let newest_bound = startup_ts - STARTUP_GRACE_SECONDS;
    let own = user_id.trim().to_lowercase();
    let Some(join) = sync_data
        .get("rooms")
        .and_then(|rooms| rooms.get("join"))
        .and_then(Value::as_object)
    else {
        return HashSet::new();
    };
    for room in join.values() {
        let timeline = room.get("timeline");
        let events: &[Value] = timeline
            .and_then(|timeline| timeline.get("events"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let state_events: &[Value] = room
            .get("state")
            .and_then(|state| state.get("events"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if events
            .iter()
            .chain(state_events.iter())
            .any(|event| joined_since_checkpoint(event, user_id, saved_at))
        {
            continue;
        }
        let mut room_candidates: Vec<(f64, String)> = Vec::new();
        for event in events {
            let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
            if !matches!(kind, "m.room.message" | "m.room.encrypted") {
                continue;
            }
            let Some(event_id) = event
                .get("event_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let sender = event
                .get("sender")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_lowercase();
            if !own.is_empty() && sender == own {
                continue;
            }
            let timestamp = event
                .get("origin_server_ts")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                / 1000.0;
            if oldest <= timestamp && timestamp < newest_bound {
                room_candidates.push((timestamp, event_id.to_owned()));
            }
        }
        room_candidates.sort_by(|left, right| {
            right
                .0
                .partial_cmp(&left.0)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        room_candidates.truncate(PER_ROOM_CAP);
        candidates.extend(room_candidates);
    }
    candidates.sort_by(|left, right| {
        right
            .0
            .partial_cmp(&left.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    candidates.truncate(TOTAL_CAP);
    candidates.into_iter().map(|(_, id)| id).collect()
}

/// Whether a `/sync` error is a homeserver throttle (`429` / `M_LIMIT_EXCEEDED`).
pub fn is_rate_limited(status: Option<u16>, errcode: Option<&str>) -> bool {
    status == Some(429) || errcode.is_some_and(|code| code.eq_ignore_ascii_case("M_LIMIT_EXCEEDED"))
}

/// Whether a `/sync` error invalidates the saved cursor (4xx except throttles).
pub fn cursor_rejected(status: Option<u16>) -> bool {
    status.is_some_and(|status| (400..500).contains(&status) && status != 429)
}

/// Per-listen catch-up state: the startup timestamp, replay exemptions and grace-drop counters.
#[derive(Debug, Clone)]
pub struct CatchUpRuntime {
    pub window: u64,
    pub user_id: String,
    pub startup_ts: f64,
    exemptions: HashSet<String>,
    skipped: u64,
    oldest_age: f64,
    newest_age: f64,
    backlog_open: bool,
}

impl CatchUpRuntime {
    pub fn new(window: u64, user_id: impl Into<String>, startup_ts: f64) -> Self {
        Self {
            window,
            user_id: user_id.into(),
            startup_ts,
            exemptions: HashSet::new(),
            skipped: 0,
            oldest_age: 0.0,
            newest_age: f64::INFINITY,
            backlog_open: false,
        }
    }

    pub fn set_exemptions(&mut self, exemptions: HashSet<String>) {
        self.exemptions = exemptions;
    }

    /// True once for an event id selected for catch-up replay.
    pub fn take_exemption(&mut self, event_id: &str) -> bool {
        self.exemptions.remove(event_id)
    }

    pub fn count_skip(&mut self, age: f64) {
        self.skipped = self.skipped.saturating_add(1);
        self.oldest_age = self.oldest_age.max(age);
        self.newest_age = self.newest_age.min(age);
    }

    #[cfg(test)]
    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    /// One summary line for the startup-grace drops since the last report, then reset counters.
    #[cfg(test)]
    pub fn report_initial_sync(&mut self) -> Option<String> {
        self.report_phase("initial sync")
    }

    /// Report the initial-sync drops and arm the E2EE decrypted-backlog phase (upstream
    /// `report_initial_sync(encrypted)`): with a decryptor attached, delayed decrypt tasks may
    /// still drop backlog during the initial-sync grace window.
    pub fn report_initial_sync_with_e2ee(&mut self, encrypted: bool) -> Option<String> {
        let summary = self.report_phase("initial sync");
        self.backlog_open = encrypted;
        summary
    }

    /// Report drops still pending from the E2EE decrypted-backlog phase at most once per connect
    /// (upstream `flush_backlog`).
    pub fn flush_backlog(&mut self) -> Option<String> {
        if !self.backlog_open {
            return None;
        }
        self.backlog_open = false;
        self.report_phase("decrypted backlog")
    }

    #[cfg(test)]
    pub fn backlog_open(&self) -> bool {
        self.backlog_open
    }

    fn report_phase(&mut self, phase: &str) -> Option<String> {
        if self.skipped == 0 {
            return None;
        }
        let skipped = self.skipped;
        let oldest = if self.oldest_age.is_finite() {
            self.oldest_age
        } else {
            0.0
        };
        let newest = if self.newest_age.is_finite() {
            self.newest_age
        } else {
            0.0
        };
        self.skipped = 0;
        self.oldest_age = 0.0;
        self.newest_age = f64::INFINITY;
        let remedy = if self.window > 0 {
            format!(
                "those outside catch_up_window_seconds ({}s), before the saved sync checkpoint, or over the replay cap were not delivered",
                self.window
            )
        } else {
            "any sent while the gateway was offline were not delivered; set platforms.matrix.extra.catch_up_window_seconds to answer them after a restart"
                .to_owned()
        };
        Some(format!(
            "Matrix: {phase} skipped {skipped} message(s) older than startup (oldest {oldest:.0}s, newest {newest:.0}s before); {remedy}"
        ))
    }
}

/// Per-connect retry bookkeeping for the resumed catch-up sync: retry transient failures on the
/// same cursor, fail the connect when a throttle outlasts the retry budget, and fall back to a
/// tokenless sync for cursor rejection or non-throttle failure.
pub fn should_fail_connect_rate_limited(
    rate_limited: bool,
    retries: usize,
    max_retries: usize,
) -> bool {
    rate_limited && retries >= max_retries
}

/// Small helper for logging the limited timelines notice (kept pure/testable).
pub fn limited_timeline_rooms(sync_data: &Value) -> Vec<String> {
    let mut rooms: Vec<String> = sync_data
        .get("rooms")
        .and_then(|rooms| rooms.get("join"))
        .and_then(Value::as_object)
        .map(|join| {
            join.iter()
                .filter(|(_, room)| {
                    room.get("timeline")
                        .and_then(|timeline| timeline.get("limited"))
                        .and_then(Value::as_bool)
                        == Some(true)
                })
                .map(|(room, _)| room.clone())
                .collect()
        })
        .unwrap_or_default();
    rooms.sort();
    rooms
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: f64 = 1_800_000_000.0;
    const USER: &str = "@bot:example.org";

    fn event(index: usize, age: f64) -> Value {
        json!({
            "event_id": format!("$event{index}"),
            "type": "m.room.message",
            "origin_server_ts": ((NOW - age) * 1000.0) as i64,
            "sender": "@alice:example.org",
            "content": {"msgtype": "m.text", "body": format!("hello {index}")},
        })
    }

    fn room(events: Vec<Value>) -> Value {
        json!({"timeline": {"events": events}})
    }

    #[test]
    fn window_parsing_clamps_and_rejects_invalid() {
        let mut extra = std::collections::BTreeMap::new();
        assert_eq!(resolve_catch_up_window(&extra), 0);
        extra.insert("catch_up_window_seconds".into(), json!(3600));
        assert_eq!(resolve_catch_up_window(&extra), 3600);
        extra.insert("catch_up_window_seconds".into(), json!("7200"));
        assert_eq!(resolve_catch_up_window(&extra), 7200);
        extra.insert("catch_up_window_seconds".into(), json!(-5));
        assert_eq!(resolve_catch_up_window(&extra), 0);
        extra.insert("catch_up_window_seconds".into(), json!(999_999));
        assert_eq!(resolve_catch_up_window(&extra), MAX_CATCH_UP_WINDOW_SECONDS);
        extra.insert("catch_up_window_seconds".into(), json!("nope"));
        assert_eq!(resolve_catch_up_window(&extra), 0);
        extra.insert("catch_up_window_seconds".into(), json!(true));
        assert_eq!(resolve_catch_up_window(&extra), 0);
    }

    #[test]
    fn checkpoint_roundtrip_bom_user_guard_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_since(dir.path(), USER), None);
        save_checkpoint(dir.path(), USER, "s0", NOW - 120.0).unwrap();
        assert_eq!(
            load_since(dir.path(), USER),
            Some(("s0".to_owned(), NOW - 120.0))
        );
        assert_eq!(load_since(dir.path(), "@other:example.org"), None);
        // BOM + invalid rows are tolerated.
        let path = checkpoint_path(dir.path());
        fs::write(
            &path,
            format!(
                "\u{feff}{}",
                json!({"user_id": USER, "next_batch": "s1", "saved_at": NOW})
            ),
        )
        .unwrap();
        assert_eq!(load_since(dir.path(), USER), Some(("s1".to_owned(), NOW)));
        fs::write(
            &path,
            json!({"user_id": USER, "next_batch": "", "saved_at": NOW}).to_string(),
        )
        .unwrap();
        assert_eq!(load_since(dir.path(), USER), None);
        fs::write(
            &path,
            json!({"user_id": USER, "next_batch": "s2"}).to_string(),
        )
        .unwrap();
        assert_eq!(load_since(dir.path(), USER), None);
        fs::write(&path, "{bad json").unwrap();
        assert_eq!(load_since(dir.path(), USER), None);

        save_checkpoint(dir.path(), USER, "s3", NOW).unwrap();
        remove_checkpoint(dir.path()).unwrap();
        assert_eq!(load_since(dir.path(), USER), None);
        remove_checkpoint(dir.path()).unwrap();
    }

    #[test]
    fn select_catch_up_honors_window_checkpoint_own_join_caps_and_sender() {
        let sync = json!({"rooms": {"join": {
            "!active:example.org": room(vec![
                event(0, 60.0),
                event(1, 3601.0),
                event(2, 120.0),
            ]),
            "!quiet:example.org": room(vec![event(3, 60.0)]),
            "!joined:example.org": {
                "timeline": {"events": [event(4, 60.0)]},
                "state": {"events": [{
                    "type": "m.room.member",
                    "state_key": USER,
                    "content": {"membership": "join"},
                    "unsigned": {"prev_content": {"membership": "leave"}},
                    "origin_server_ts": ((NOW - 100.0) * 1000.0) as i64,
                }]},
            },
        }}});
        let ids = select_catch_up_ids(&sync, NOW, 3600, NOW - 120.0, USER);
        assert!(ids.contains("$event0"));
        assert!(ids.contains("$event2"));
        assert!(ids.contains("$event3"));
        assert!(!ids.contains("$event1"), "outside catch-up window");
        assert!(!ids.contains("$event4"), "own-join room skipped");

        // Own sender never replays; pre-checkpoint events are excluded.
        let own = json!({
            "event_id": "$own", "type": "m.room.message", "sender": USER,
            "origin_server_ts": ((NOW - 60.0) * 1000.0) as i64,
        });
        let old = event(9, 500.0);
        let sync = json!({"rooms": {"join": {
            "!room:example.org": {
                "timeline": {"events": [own, old]},
                "state": {"events": []},
            }
        }}});
        let ids = select_catch_up_ids(&sync, NOW, 3600, NOW - 60.0, USER);
        assert!(!ids.contains("$own"));
        assert!(!ids.contains(old["event_id"].as_str().unwrap()));

        // Per-room cap keeps newest 20, overall cap keeps newest 100.
        let events: Vec<Value> = (0..30).map(|i| event(i, 60.0 + i as f64)).collect();
        let mut join = serde_json::Map::new();
        for room_index in 0..6 {
            let mut room_events = Vec::new();
            for (i, raw) in events.iter().enumerate() {
                let mut copy = raw.clone();
                copy["event_id"] = json!(format!("$r{room_index}-{i}"));
                room_events.push(copy);
            }
            join.insert(format!("!room{room_index}:example.org"), room(room_events));
        }
        let sync = json!({"rooms": {"join": join}});
        let ids = select_catch_up_ids(&sync, NOW, 3600, NOW - 120.0, USER);
        assert_eq!(ids.len(), 100);
        assert!(ids.contains("$r0-0"));
        assert!(!ids.contains("$r0-29"));
    }

    #[test]
    fn runtime_exemption_once_and_grace_summary() {
        let mut runtime = CatchUpRuntime::new(3600, USER, NOW);
        runtime.set_exemptions(HashSet::from(["$a".to_owned()]));
        assert!(runtime.take_exemption("$a"));
        assert!(!runtime.take_exemption("$a"));
        runtime.count_skip(120.0);
        runtime.count_skip(360.0);
        assert_eq!(runtime.skipped(), 2);
        let summary = runtime.report_initial_sync().unwrap();
        assert!(summary.contains("skipped 2 message(s)"), "{summary}");
        assert!(
            summary.contains("catch_up_window_seconds (3600s)"),
            "{summary}"
        );
        assert_eq!(runtime.report_initial_sync(), None);

        let mut disabled = CatchUpRuntime::new(0, USER, NOW);
        disabled.count_skip(30.0);
        let summary = disabled.report_initial_sync().unwrap();
        assert!(summary.contains("offline were not delivered"), "{summary}");
        assert!(
            summary.contains("set platforms.matrix.extra.catch_up_window_seconds"),
            "{summary}"
        );

        // E2EE decrypted-backlog phase: armed only for an encrypted connect, reported once.
        let mut encrypted = CatchUpRuntime::new(3600, USER, NOW);
        encrypted.report_initial_sync_with_e2ee(true);
        assert!(encrypted.backlog_open());
        assert_eq!(encrypted.flush_backlog(), None);
        assert!(!encrypted.backlog_open());
        let mut backlog = CatchUpRuntime::new(3600, USER, NOW);
        backlog.report_initial_sync_with_e2ee(true);
        backlog.count_skip(45.0);
        let summary = backlog.flush_backlog().unwrap();
        assert!(
            summary.contains("decrypted backlog skipped 1 message(s)"),
            "{summary}"
        );
        assert_eq!(backlog.flush_backlog(), None);
        let mut plain = CatchUpRuntime::new(3600, USER, NOW);
        plain.report_initial_sync_with_e2ee(false);
        plain.count_skip(10.0);
        assert_eq!(plain.flush_backlog(), None);
        assert_eq!(plain.skipped(), 1);
    }

    #[test]
    fn rate_limit_and_cursor_rejection_classification() {
        assert!(is_rate_limited(Some(429), None));
        assert!(is_rate_limited(Some(400), Some("m_limit_exceeded")));
        assert!(!is_rate_limited(Some(502), Some("M_UNKNOWN")));
        assert!(cursor_rejected(Some(400)));
        assert!(cursor_rejected(Some(403)));
        assert!(!cursor_rejected(Some(429)));
        assert!(!cursor_rejected(Some(502)));
        assert!(!cursor_rejected(None));
        assert!(should_fail_connect_rate_limited(true, 3, 3));
        assert!(!should_fail_connect_rate_limited(true, 2, 3));
        assert!(!should_fail_connect_rate_limited(false, 3, 3));
        assert_eq!(
            limited_timeline_rooms(
                &json!({"rooms": {"join": {"!a:x": {"timeline": {"limited": true}}}}})
            )
            .len(),
            1
        );
    }
}
