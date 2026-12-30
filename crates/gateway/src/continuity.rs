//! Gateway lifecycle continuity: external drain control, runtime heartbeat/ownership status,
//! idle-exit accounting and the hooks used by restarts and the health surface.
//!
//! This is the bounded port of upstream `gateway/drain_control.py`, the runtime-status heartbeat
//! in `gateway/run.py` and the boot resume/idle gates in `run_idle_exit.py` / `run_auto_resume.py`.
//! It does not manage platform adapters or cron; callers pass a profile root and the tracker is
//! updated by the router as turns start, queue and finish.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::platform::SessionSource;

pub const DRAIN_REQUEST_FILE: &str = ".drain_request.json";
pub const DRAIN_REQUEST_MAX_AGE_SECONDS: f64 = 3600.0;
pub const RUNTIME_STATUS_FILE: &str = "gateway_runtime.json";

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// Upstream `current_instantiation_epoch`: `<boot_id>:<pid1_start>` when readable, else "".
/// Non-Linux hosts return "" so the epoch staleness check is disabled (never fail-closed).
pub fn current_instantiation_epoch() -> String {
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|value| value.trim().to_owned())
        .unwrap_or_default();
    let pid1_start = fs::read_to_string("/proc/1/stat")
        .ok()
        .and_then(|stat| {
            let tail = stat.rsplit_once(')')?.1;
            tail.split_whitespace().nth(19).map(str::to_owned)
        })
        .unwrap_or_default();
    if boot_id.is_empty() && pid1_start.is_empty() {
        String::new()
    } else {
        format!("{boot_id}:{pid1_start}")
    }
}

/// A present marker reads as draining unless it carries a definite staleness signal (a
/// different instantiation epoch or a `requested_at` older than one hour). Malformed or
/// unparseable bodies stay drain-active, matching upstream's fail-safe quiescing rule.
pub fn drain_marker_active(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(body) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return true;
    };
    let Some(object) = body.as_object() else {
        return true;
    };
    let current = current_instantiation_epoch();
    if let Some(epoch) = object.get("epoch").and_then(Value::as_str)
        && !current.is_empty()
        && !epoch.is_empty()
        && epoch != current
    {
        return false;
    }
    if let Some(requested_at) = object.get("requested_at").and_then(Value::as_str)
        && let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(requested_at)
    {
        let age = (chrono::Utc::now() - parsed.with_timezone(&chrono::Utc)).num_seconds() as f64;
        if age > DRAIN_REQUEST_MAX_AGE_SECONDS {
            return false;
        }
    }
    true
}

pub fn drain_launch_home(profile_root: &Path) -> Option<PathBuf> {
    if profile_root
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("profiles")
    {
        return profile_root
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
    }
    None
}

pub fn drain_requested(profile_root: &Path) -> bool {
    if drain_marker_active(&profile_root.join(DRAIN_REQUEST_FILE)) {
        return true;
    }
    drain_launch_home(profile_root)
        .filter(|home| home != profile_root)
        .is_some_and(|home| drain_marker_active(&home.join(DRAIN_REQUEST_FILE)))
}

pub fn drain_refusal(profile_root: &Path) -> Option<Response> {
    if !drain_requested(profile_root) {
        return None;
    }
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "error": {
                "message": "Gateway is draining existing work; retry shortly.",
                "type": "server_error",
                "code": "gateway_draining",
            }
        })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    Some(response)
}

/// Atomically write a begin-drain marker into `profile_root` (`0600` on Unix when supported by
/// the tempfile crate) and return its payload. Re-writing refreshes `requested_at`.
pub fn write_drain_request(
    profile_root: &Path,
    principal: &str,
    suppress_notification: bool,
) -> io::Result<Value> {
    fs::create_dir_all(profile_root)?;
    let payload = json!({
        "action": "drain",
        "requested_at": chrono::Utc::now().to_rfc3339(),
        "principal": principal,
        "epoch": current_instantiation_epoch(),
        "suppress_notification": suppress_notification,
    });
    let mut staged = tempfile::NamedTempFile::new_in(profile_root)?;
    serde_json::to_writer_pretty(&mut staged, &payload).map_err(io::Error::other)?;
    staged.write_all(b"\n")?;
    staged.as_file().sync_all()?;
    staged
        .persist(profile_root.join(DRAIN_REQUEST_FILE))
        .map_err(|error| error.error)?;
    Ok(payload)
}

/// Remove the drain marker; returns whether one was present and removed.
pub fn clear_drain_request(profile_root: &Path) -> bool {
    match fs::remove_file(profile_root.join(DRAIN_REQUEST_FILE)) {
        Ok(()) => true,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                eprintln!(
                    "drain-control: failed to remove {}: {error}",
                    profile_root.join(DRAIN_REQUEST_FILE).display()
                );
            }
            false
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeSession {
    pub session_key: String,
    pub session_id: Option<String>,
    pub platform: String,
    pub chat_id: String,
    pub owner_pid: u32,
    pub active: bool,
    pub queued: usize,
    pub updated_at: f64,
}

#[derive(Debug)]
struct TrackerInner {
    started_at: f64,
    updated_at: f64,
    last_heartbeat: f64,
    idle_since: Option<f64>,
    state: String,
    drain_reason: Option<String>,
    active_turns: usize,
    resumed_pending: usize,
    sessions: BTreeMap<String, RuntimeSession>,
    served_profiles: Vec<String>,
}

/// Process-local owner of the profile runtime-status file. Every mutation is written atomically
/// so `/health/detailed` and external supervisors can see session ownership and heartbeat state.
#[derive(Clone)]
pub struct LifecycleTracker {
    profile_root: PathBuf,
    owner_pid: u32,
    process_started_at: Option<i64>,
    inner: Arc<Mutex<TrackerInner>>,
}

impl LifecycleTracker {
    pub fn new(profile_root: &Path) -> Self {
        let owner_pid = std::process::id();
        let started = now_secs();
        let existing_served = read_runtime_status(profile_root)
            .and_then(|record| record.get("served_profiles").cloned())
            .and_then(|value| value.as_array().cloned())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let tracker = Self {
            profile_root: profile_root.to_path_buf(),
            owner_pid,
            process_started_at: hermes_config::gateway_pid::process_start_time(owner_pid),
            inner: Arc::new(Mutex::new(TrackerInner {
                started_at: started,
                updated_at: started,
                last_heartbeat: started,
                idle_since: Some(started),
                state: "starting".to_owned(),
                drain_reason: None,
                active_turns: 0,
                resumed_pending: 0,
                sessions: BTreeMap::new(),
                served_profiles: existing_served,
            })),
        };
        tracker.write();
        tracker
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TrackerInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn snapshot(&self) -> Value {
        let inner = self.lock();
        let sessions: Vec<Value> = inner
            .sessions
            .values()
            .map(|session| {
                json!({
                    "session_key": session.session_key,
                    "session_id": session.session_id,
                    "platform": session.platform,
                    "chat_id": session.chat_id,
                    "owner_pid": session.owner_pid,
                    "active": session.active,
                    "queued": session.queued,
                    "updated_at": session.updated_at,
                })
            })
            .collect();
        json!({
            "object": "hermes.gateway.runtime",
            "owner_pid": self.owner_pid,
            "pid": self.owner_pid,
            "process_started_at": self.process_started_at,
            "hermes_home": self
                .profile_root
                .canonicalize()
                .unwrap_or_else(|_| self.profile_root.clone())
                .to_string_lossy(),
            "code_sha": crate::code_skew::boot_code_sha(),
            "served_profiles": inner.served_profiles,
            "started_at": inner.started_at,
            "updated_at": inner.updated_at,
            "last_heartbeat": inner.last_heartbeat,
            "gateway_state": inner.state,
            "state": inner.state,
            "drain_reason": inner.drain_reason,
            "active_turns": inner.active_turns,
            "resumed_pending": inner.resumed_pending,
            "sessions": sessions,
        })
    }

    /// Publish the profile roster this gateway ticks (`gateway_state.json::served_profiles`).
    pub fn publish_served_profiles(&self, profiles: Vec<String>) {
        {
            let mut inner = self.lock();
            inner.served_profiles = profiles;
            inner.updated_at = now_secs();
        }
        self.write();
    }

    fn write(&self) {
        let path = self.profile_root.join(RUNTIME_STATUS_FILE);
        let snapshot = self.snapshot();
        if let Some(parent) = path.parent()
            && fs::create_dir_all(parent).is_err()
        {
            return;
        }
        let Some(dir) = path.parent().map(Path::to_path_buf) else {
            return;
        };
        let Ok(mut file) = tempfile::NamedTempFile::new_in(&dir) else {
            return;
        };
        if serde_json::to_writer_pretty(&mut file, &snapshot).is_err()
            || file.write_all(b"\n").is_err()
            || file.as_file().sync_all().is_err()
        {
            return;
        }
        let _ = file.persist(&path);
    }

    pub fn mark_running(&self) {
        {
            let mut inner = self.lock();
            inner.state = "running".to_owned();
            inner.drain_reason = None;
            inner.updated_at = now_secs();
        }
        self.write();
    }

    pub fn mark_draining(&self, reason: &str) {
        {
            let mut inner = self.lock();
            inner.state = "draining".to_owned();
            inner.drain_reason = Some(reason.to_owned());
            inner.updated_at = now_secs();
        }
        self.write();
    }

    pub fn mark_stopped(&self) {
        {
            let mut inner = self.lock();
            inner.state = "stopped".to_owned();
            inner.updated_at = now_secs();
        }
        self.write();
    }

    pub fn heartbeat(&self) {
        {
            let mut inner = self.lock();
            let now = now_secs();
            inner.last_heartbeat = now;
            inner.updated_at = now;
        }
        self.write();
    }

    pub fn note_resumed(&self, count: usize) {
        {
            let mut inner = self.lock();
            inner.resumed_pending = inner.resumed_pending.saturating_add(count);
            inner.updated_at = now_secs();
        }
        self.write();
    }

    pub fn queue_depth(&self, key: &str, source: &SessionSource, queued: usize) {
        {
            let mut inner = self.lock();
            let now = now_secs();
            let session = inner
                .sessions
                .entry(key.to_owned())
                .or_insert_with(|| RuntimeSession {
                    session_key: key.to_owned(),
                    session_id: None,
                    platform: source.platform.to_string(),
                    chat_id: source.chat_id.clone(),
                    owner_pid: self.owner_pid,
                    active: false,
                    queued,
                    updated_at: now,
                });
            session.platform = source.platform.to_string();
            session.chat_id = source.chat_id.clone();
            session.queued = queued;
            session.updated_at = now;
            inner.updated_at = now;
        }
        self.write();
    }

    pub fn turn_started(&self, key: &str, session_id: &str, source: &SessionSource, queued: usize) {
        {
            let mut inner = self.lock();
            let now = now_secs();
            inner.active_turns = inner.active_turns.saturating_add(1);
            inner.idle_since = None;
            inner.updated_at = now;
            let session = inner
                .sessions
                .entry(key.to_owned())
                .or_insert_with(|| RuntimeSession {
                    session_key: key.to_owned(),
                    session_id: Some(session_id.to_owned()),
                    platform: source.platform.to_string(),
                    chat_id: source.chat_id.clone(),
                    owner_pid: self.owner_pid,
                    active: true,
                    queued,
                    updated_at: now,
                });
            session.session_id = Some(session_id.to_owned());
            session.platform = source.platform.to_string();
            session.chat_id = source.chat_id.clone();
            session.owner_pid = self.owner_pid;
            session.active = true;
            session.queued = queued;
            session.updated_at = now;
        }
        self.write();
    }

    pub fn turn_finished(&self, key: &str, queued: usize) {
        {
            let mut inner = self.lock();
            let now = now_secs();
            inner.active_turns = inner.active_turns.saturating_sub(1);
            inner.updated_at = now;
            if let Some(session) = inner.sessions.get_mut(key) {
                session.active = false;
                session.queued = queued;
                session.updated_at = now;
            }
            if inner.active_turns == 0 {
                inner.idle_since = Some(now);
            }
        }
        self.write();
    }

    pub fn remove_session(&self, key: &str) {
        {
            let mut inner = self.lock();
            inner.sessions.remove(key);
            inner.updated_at = now_secs();
        }
        self.write();
    }

    /// Whether this process has been idle with no active turns for at least `timeout_secs`.
    /// A timeout of zero disables idle exit.
    pub fn idle_expired(&self, now: f64, timeout_secs: u64) -> bool {
        if timeout_secs == 0 {
            return false;
        }
        let inner = self.lock();
        inner.state == "running"
            && inner.active_turns == 0
            && inner
                .idle_since
                .is_some_and(|since| now - since >= timeout_secs as f64)
    }

    pub fn write_sync(&self) {
        self.write();
    }

    pub fn idle_expired_now(&self, timeout_secs: u64) -> bool {
        self.idle_expired(now_secs(), timeout_secs)
    }
}

pub fn read_runtime_status(profile_root: &Path) -> Option<Value> {
    let raw = fs::read(profile_root.join(RUNTIME_STATUS_FILE)).ok()?;
    serde_json::from_slice::<Value>(&raw).ok()
}

/// Publish `served_profiles` into a profile's runtime status before/without a full router (for
/// example a gateway serving only the API server). Existing fields are preserved.
pub fn publish_served_profiles(profile_root: &Path, served: &[String]) -> io::Result<()> {
    let mut record = read_runtime_status(profile_root).unwrap_or_else(|| {
        let pid = std::process::id();
        let now = now_secs();
        json!({
            "object": "hermes.gateway.runtime",
            "owner_pid": pid,
            "pid": pid,
            "process_started_at": hermes_config::gateway_pid::process_start_time(pid),
            "started_at": now,
            "updated_at": now,
            "last_heartbeat": now,
            "state": "starting",
            "gateway_state": "starting",
        })
    });
    let Some(object) = record.as_object_mut() else {
        return Ok(());
    };
    let pid = std::process::id();
    let now = now_secs();
    object.insert("owner_pid".to_owned(), json!(pid));
    object.insert("pid".to_owned(), json!(pid));
    object.insert(
        "hermes_home".to_owned(),
        json!(
            profile_root
                .canonicalize()
                .unwrap_or_else(|_| profile_root.to_path_buf())
                .to_string_lossy()
        ),
    );
    object.insert(
        "code_sha".to_owned(),
        crate::code_skew::boot_code_sha().map_or(Value::Null, Value::String),
    );
    object.insert("served_profiles".to_owned(), json!(served));
    object.insert("updated_at".to_owned(), json!(now));
    object.insert("last_heartbeat".to_owned(), json!(now));
    write_runtime_status(profile_root, &record)
}

/// Write an atomic runtime-status snapshot for callers without a router (tests/API-only use).
pub fn write_runtime_status(profile_root: &Path, value: &Value) -> io::Result<()> {
    fs::create_dir_all(profile_root)?;
    let mut file = tempfile::NamedTempFile::new_in(profile_root)?;
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(profile_root.join(RUNTIME_STATUS_FILE))
        .map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_marker_staleness_and_launch_home_are_shared() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profiles").join("coder");
        fs::create_dir_all(&profile).unwrap();
        assert!(!drain_requested(&profile));
        let marker = profile.join(DRAIN_REQUEST_FILE);
        fs::write(&marker, "not json").unwrap();
        assert!(drain_requested(&profile));
        fs::write(
            &marker,
            json!({"action": "drain", "requested_at": "2000-01-01T00:00:00Z"}).to_string(),
        )
        .unwrap();
        assert!(!drain_requested(&profile));
        fs::remove_file(&marker).unwrap();
        fs::write(
            dir.path().join(DRAIN_REQUEST_FILE),
            json!({"action": "drain"}).to_string(),
        )
        .unwrap();
        assert!(drain_requested(&profile));
        fs::write(
            marker,
            json!({"action": "drain", "epoch": "other"}).to_string(),
        )
        .unwrap();
        assert!(drain_requested(&profile));
    }

    #[test]
    fn tracker_writes_ownership_and_idle_state() {
        let dir = tempfile::tempdir().unwrap();
        let tracker = LifecycleTracker::new(dir.path());
        tracker.mark_running();
        let mut source = SessionSource::new(crate::platform::PlatformId::new("telegram"), "42");
        source.user_id = Some("42".into());
        tracker.turn_started("agent:main:telegram:dm:42", "sess-1", &source, 1);
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot["owner_pid"], json!(std::process::id()));
        assert_eq!(snapshot["pid"], json!(std::process::id()));
        assert_eq!(snapshot["gateway_state"], json!("running"));
        assert_eq!(snapshot["active_turns"], json!(1));
        assert_eq!(snapshot["sessions"][0]["session_id"], json!("sess-1"));
        assert!(!tracker.idle_expired(now_secs() + 10.0, 1));
        tracker.turn_finished("agent:main:telegram:dm:42", 0);
        assert!(tracker.idle_expired(now_secs() + 10.0, 1));
        assert!(!tracker.idle_expired(now_secs() + 10.0, 0));
        let stored = read_runtime_status(dir.path()).unwrap();
        assert_eq!(stored["state"], json!("running"));
        assert!(stored["hermes_home"].is_string());
    }

    #[test]
    fn served_profiles_publish_and_survive_tracker_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        publish_served_profiles(dir.path(), &["default".to_owned(), "coder".to_owned()]).unwrap();
        let stored = read_runtime_status(dir.path()).unwrap();
        assert_eq!(stored["served_profiles"], json!(["default", "coder"]));
        assert_eq!(stored["pid"], json!(std::process::id()));
        assert!(stored.get("code_sha").is_some());
        let tracker = LifecycleTracker::new(dir.path());
        assert_eq!(
            tracker.snapshot()["served_profiles"],
            json!(["default", "coder"])
        );
        tracker.publish_served_profiles(vec!["default".to_owned()]);
        assert_eq!(
            read_runtime_status(dir.path()).unwrap()["served_profiles"],
            json!(["default"])
        );
    }
}
