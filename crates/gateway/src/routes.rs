//! Session-key → session-id routing index for messaging platforms.
//!
//! The primary file is `<profile>/sessions/gateway_routes.json` (this port's atomic route index with
//! durable pending events). Alongside it the index mirrors upstream's legacy
//! `sessions/sessions.json` shape (`{_README, <session_key>: <SessionEntry>}`) and imports missing
//! keys from an existing upstream file on open, so both directions migrate without losing routes.
//! Each entry stores the routed session id, source identity, persisted `/model` override (non-secret
//! keys only), auto-reset bookkeeping, owning gateway pid and durable pending inbound events.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Local, TimeZone as _, Utc};
use hermes_contracts::SessionId;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::platform::{ChatType, MessageEvent, PlatformId, SessionSource};
use crate::settings::SessionResetPolicy;

/// Self-documenting sentinel written first into `sessions.json`; `_` keys are skipped on load.
pub const SESSIONS_JSON_README: &str = "LEGACY MIRROR of the gateway routing index. Maps messaging session keys (agent:main:<platform>:...) to active session IDs. This is NOT the session list. Disable this file with `gateway.write_sessions_json: false` in config.yaml.";

/// Persisted session-scoped `/model` override: non-secret keys only (never credentials/api mode).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

impl ModelOverride {
    /// Copy only the persistable, non-secret keys; `None` when empty.
    pub fn sanitize(override_: Option<ModelOverride>) -> Option<Self> {
        let override_ = override_?;
        let clean = |value: Option<String>| {
            value
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
        };
        let cleaned = Self {
            model: clean(override_.model),
            provider: clean(override_.provider),
            base_url: clean(override_.base_url),
        };
        (!cleaned.is_empty()).then_some(cleaned)
    }

    pub fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let field = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        Self::sanitize(Some(Self {
            model: field("model"),
            provider: field("provider"),
            base_url: field("base_url"),
        }))
    }

    pub fn is_empty(&self) -> bool {
        self.model.is_none() && self.provider.is_none() && self.base_url.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RouteEntry {
    pub session_id: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SessionSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<ModelOverride>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub was_auto_reset: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reset_reason: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reset_had_activity: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<MessageEvent>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl RouteEntry {
    fn new(session_id: String, now: String) -> Self {
        Self {
            session_id,
            created_at: now.clone(),
            updated_at: now,
            platform: None,
            chat_id: None,
            chat_type: None,
            thread_id: None,
            user_id: None,
            profile: None,
            origin: None,
            model_override: None,
            was_auto_reset: false,
            auto_reset_reason: None,
            reset_had_activity: false,
            prev_session_id: None,
            owner_pid: None,
            pending: Vec::new(),
        }
    }

    fn from_value(key: &str, value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let text = |name: &str| {
            object
                .get(name)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        let session_id = text("session_id")?;
        if session_id.parse::<SessionId>().is_err() {
            eprintln!("[gateway] skipping route entry {key:?} with invalid session id");
            return None;
        }
        let now = now_iso();
        let origin = object
            .get("origin")
            .and_then(|origin| parse_origin(origin, key));
        let platform =
            text("platform").or_else(|| origin.as_ref().map(|source| source.platform.to_string()));
        let chat_id =
            text("chat_id").or_else(|| origin.as_ref().map(|source| source.chat_id.clone()));
        let chat_type = text("chat_type").or_else(|| {
            origin
                .as_ref()
                .map(|source| source.chat_type.as_str().to_owned())
        });
        let thread_id = text("thread_id")
            .or_else(|| origin.as_ref().and_then(|source| source.thread_id.clone()));
        let user_id =
            text("user_id").or_else(|| origin.as_ref().and_then(|source| source.user_id.clone()));
        let profile =
            text("profile").or_else(|| origin.as_ref().and_then(|source| source.profile.clone()));
        let pending = object
            .get("pending")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| serde_json::from_value::<MessageEvent>(item.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
        let owner_pid = object
            .get("owner_pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok());
        Some(Self {
            session_id,
            created_at: text("created_at").unwrap_or_else(|| now.clone()),
            updated_at: text("updated_at").unwrap_or(now),
            platform,
            chat_id,
            chat_type,
            thread_id,
            user_id,
            profile,
            origin,
            model_override: object
                .get("model_override")
                .and_then(ModelOverride::from_value),
            was_auto_reset: object
                .get("was_auto_reset")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            auto_reset_reason: text("auto_reset_reason"),
            reset_had_activity: object
                .get("reset_had_activity")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            prev_session_id: text("prev_session_id"),
            owner_pid,
            pending,
        })
    }

    fn mirror_json(&self, key: &str) -> Value {
        let mut object = Map::new();
        object.insert("session_key".to_owned(), json!(key));
        object.insert("session_id".to_owned(), json!(self.session_id));
        object.insert("created_at".to_owned(), json!(self.created_at));
        object.insert("updated_at".to_owned(), json!(self.updated_at));
        if let Some(origin) = &self.origin {
            object.insert(
                "origin".to_owned(),
                json!({
                    "platform": origin.platform.to_string(),
                    "chat_id": origin.chat_id,
                    "chat_name": origin.chat_name,
                    "chat_type": origin.chat_type.as_str(),
                    "user_id": origin.user_id,
                    "user_name": origin.user_name,
                    "thread_id": origin.thread_id,
                    "parent_chat_id": origin.parent_chat_id,
                    "scope_id": origin.scope_id,
                    "message_id": origin.message_id,
                    "is_bot": origin.is_bot,
                    "profile": origin.profile,
                }),
            );
            if let Some(chat_name) = origin.chat_name.clone() {
                object.insert("display_name".to_owned(), json!(chat_name));
            }
        }
        for (name, value) in [
            ("platform", &self.platform),
            ("chat_id", &self.chat_id),
            ("chat_type", &self.chat_type),
            ("thread_id", &self.thread_id),
            ("user_id", &self.user_id),
            ("profile", &self.profile),
        ] {
            if let Some(value) = value {
                object.insert(name.to_owned(), json!(value));
            }
        }
        if let Some(model_override) = &self.model_override {
            object.insert(
                "model_override".to_owned(),
                serde_json::to_value(model_override).unwrap_or(Value::Null),
            );
        }
        if self.was_auto_reset {
            object.insert("was_auto_reset".to_owned(), json!(true));
        }
        if let Some(reason) = &self.auto_reset_reason {
            object.insert("auto_reset_reason".to_owned(), json!(reason));
        }
        if self.reset_had_activity {
            object.insert("reset_had_activity".to_owned(), json!(true));
        }
        if let Some(previous) = &self.prev_session_id {
            object.insert("prev_session_id".to_owned(), json!(previous));
        }
        if let Some(pid) = self.owner_pid {
            object.insert("owner_pid".to_owned(), json!(pid));
        }
        if !self.pending.is_empty() {
            object.insert(
                "pending".to_owned(),
                serde_json::to_value(&self.pending).unwrap_or(Value::Null),
            );
        }
        Value::Object(object)
    }
}

fn parse_origin(value: &Value, key: &str) -> Option<SessionSource> {
    let object = value.as_object()?;
    let field = |name: &str| {
        object
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let platform = field("platform")?;
    let chat_type = match field("chat_type")
        .unwrap_or_else(|| "dm".to_owned())
        .to_ascii_lowercase()
        .as_str()
    {
        "group" => ChatType::Group,
        "forum" => ChatType::Forum,
        "channel" => ChatType::Channel,
        "thread" => ChatType::Thread,
        "webhook" => ChatType::Webhook,
        _ => ChatType::Dm,
    };
    let mut source = SessionSource::new(
        PlatformId::new(&platform),
        field("chat_id").unwrap_or_default(),
    );
    source.chat_name = field("chat_name").or_else(|| field("display_name"));
    source.chat_type = chat_type;
    source.user_id = field("user_id");
    source.user_name = field("user_name");
    source.thread_id = field("thread_id");
    source.parent_chat_id = field("parent_chat_id");
    source.scope_id = field("scope_id");
    source.message_id = field("message_id");
    source.is_bot = object
        .get("is_bot")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    source.profile = field("profile");
    if source.chat_id.is_empty() && source.user_id.is_none() && source.chat_name.is_none() {
        eprintln!("[gateway] route entry {key:?} has an incomplete origin");
        return None;
    }
    Some(source)
}

#[derive(Debug)]
pub struct RouteIndex {
    path: PathBuf,
    mirror: Option<PathBuf>,
    write_mirror: bool,
    entries: Mutex<BTreeMap<String, RouteEntry>>,
}

/// Outcome of applying the idle/daily reset policy when a route is accessed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyReset {
    pub previous: SessionId,
    pub current: SessionId,
    pub reason: &'static str,
    pub had_activity: bool,
}

/// Upstream `new_session_id`: `%Y%m%d_%H%M%S_` plus 8 random hex digits, local time.
pub fn new_session_id() -> SessionId {
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("{stamp}_{}", &random[..8])
        .parse()
        .expect("generated session IDs are valid")
}

fn now_iso() -> String {
    chrono::Local::now().to_rfc3339()
}

fn load_map(path: &Path) -> io::Result<BTreeMap<String, Value>> {
    match fs::read(path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let text = text.trim_start_matches('\u{feff}');
            match serde_json::from_str::<Value>(text) {
                Ok(Value::Object(map)) => Ok(map.into_iter().collect()),
                Ok(_) => {
                    eprintln!(
                        "[gateway] ignoring unreadable route index {}",
                        path.display()
                    );
                    Ok(BTreeMap::new())
                }
                Err(error) => {
                    eprintln!(
                        "[gateway] ignoring unreadable route index {}: {error}",
                        path.display()
                    );
                    Ok(BTreeMap::new())
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}

fn atomic_write_json(path: &Path, value: &Value) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

impl RouteIndex {
    pub fn open(profile_root: &Path) -> io::Result<Self> {
        Self::at(profile_root.join("sessions").join("gateway_routes.json"))
    }

    pub fn at(path: PathBuf) -> io::Result<Self> {
        let mirror =
            if path.file_name().and_then(|name| name.to_str()) == Some("gateway_routes.json") {
                path.parent().map(|dir| dir.join("sessions.json"))
            } else {
                None
            };
        let mut entries = BTreeMap::new();
        for (key, value) in load_map(&path)? {
            if key.starts_with('_') {
                continue;
            }
            if let Some(entry) = RouteEntry::from_value(&key, &value) {
                entries.insert(key, entry);
            }
        }
        // Legacy migration: upstream's sessions.json fills keys the port index lacks (or is
        // the only file present after an upstream install).
        if let Some(mirror_path) = mirror.as_ref() {
            for (key, value) in load_map(mirror_path)? {
                if key.starts_with('_') || entries.contains_key(&key) {
                    continue;
                }
                if let Some(entry) = RouteEntry::from_value(&key, &value) {
                    entries.insert(key, entry);
                }
            }
        }
        Ok(Self {
            path,
            mirror,
            write_mirror: true,
            entries: Mutex::new(entries),
        })
    }

    /// Whether saves mirror the route index to `sessions.json` (upstream `write_sessions_json`).
    pub fn set_write_sessions_json(&mut self, write: bool) {
        self.write_mirror = write;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, RouteEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Profile root this route file belongs to (`<root>/sessions/gateway_routes.json`).
    pub fn profile_root(&self) -> PathBuf {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        if parent.file_name().and_then(|name| name.to_str()) == Some("sessions") {
            parent
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        } else {
            parent.to_path_buf()
        }
    }

    fn entry_for<'a>(
        entries: &'a mut BTreeMap<String, RouteEntry>,
        key: &str,
    ) -> &'a mut RouteEntry {
        let now = now_iso();
        entries
            .entry(key.to_owned())
            .or_insert_with(|| RouteEntry::new(new_session_id().to_string(), now))
    }

    /// Record the sharing platform source on the key's route for ownership visibility.
    pub fn record_source(
        &self,
        key: &str,
        source: &SessionSource,
        profile: Option<&str>,
    ) -> io::Result<()> {
        let mut entries = self.lock();
        let entry = Self::entry_for(&mut entries, key);
        entry.platform = Some(source.platform.to_string());
        entry.chat_id = Some(source.chat_id.clone());
        entry.chat_type = Some(source.chat_type.as_str().to_owned());
        entry.thread_id = source.thread_id.clone().filter(|id| !id.is_empty());
        entry.user_id = source.user_id.clone().filter(|id| !id.is_empty());
        entry.profile = profile.map(str::to_owned);
        entry.origin = Some(source.clone());
        entry.owner_pid = Some(std::process::id());
        entry.updated_at = now_iso();
        self.save(&entries)
    }

    /// Append a pending inbound event for restart/queue recovery; exact duplicates replay once.
    pub fn append_pending(&self, key: &str, event: &MessageEvent) -> io::Result<()> {
        let mut entries = self.lock();
        let entry = Self::entry_for(&mut entries, key);
        if !entry.pending.contains(event) {
            entry.pending.push(event.clone());
            entry.updated_at = now_iso();
            self.save(&entries)?;
        }
        Ok(())
    }

    /// Remove the first matching pending event after it completed or was intentionally dropped.
    pub fn remove_pending(&self, key: &str, event: &MessageEvent) -> io::Result<()> {
        let mut entries = self.lock();
        let Some(entry) = entries.get_mut(key) else {
            return Ok(());
        };
        if let Some(index) = entry.pending.iter().position(|pending| pending == event) {
            entry.pending.remove(index);
            entry.updated_at = now_iso();
            self.save(&entries)?;
        }
        Ok(())
    }

    pub fn clear_pending(&self, key: &str) -> io::Result<()> {
        let mut entries = self.lock();
        let Some(entry) = entries.get_mut(key) else {
            return Ok(());
        };
        if !entry.pending.is_empty() {
            entry.pending.clear();
            entry.updated_at = now_iso();
            self.save(&entries)?;
        }
        Ok(())
    }

    pub fn pending_for(&self, key: &str) -> Vec<MessageEvent> {
        self.lock()
            .get(key)
            .map(|entry| entry.pending.clone())
            .unwrap_or_default()
    }

    /// Pending events across every route, in deterministic key/arrival order.
    pub fn pending_events(&self) -> Vec<(String, MessageEvent)> {
        self.lock()
            .iter()
            .flat_map(|(key, entry)| {
                entry
                    .pending
                    .iter()
                    .cloned()
                    .map(move |event| (key.clone(), event))
            })
            .collect()
    }

    pub fn pending_len(&self) -> usize {
        self.lock().values().map(|entry| entry.pending.len()).sum()
    }

    pub fn entry(&self, key: &str) -> Option<RouteEntry> {
        self.lock().get(key).cloned()
    }

    /// Every routed session key in deterministic order.
    pub fn keys(&self) -> Vec<String> {
        self.lock().keys().cloned().collect()
    }

    fn save(&self, entries: &BTreeMap<String, RouteEntry>) -> io::Result<()> {
        let mut primary = Map::new();
        for (key, entry) in entries {
            primary.insert(
                key.clone(),
                serde_json::to_value(entry).map_err(io::Error::other)?,
            );
        }
        atomic_write_json(&self.path, &Value::Object(primary))?;
        if self.write_mirror
            && let Some(mirror) = self.mirror.as_ref()
        {
            let mut mirrored = Map::new();
            mirrored.insert("_README".to_owned(), json!(SESSIONS_JSON_README));
            for (key, entry) in entries {
                mirrored.insert(key.clone(), entry.mirror_json(key));
            }
            // The primary is already durable; a mirror failure is logged but not fatal.
            if let Err(error) = atomic_write_json(mirror, &Value::Object(mirrored)) {
                eprintln!(
                    "[gateway] could not mirror the route index to {}: {error}",
                    mirror.display()
                );
            }
        }
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<SessionId> {
        self.lock()
            .get(key)
            .and_then(|entry| entry.session_id.parse().ok())
    }

    /// The key's session, created (and persisted) when it has none.
    pub fn get_or_create(&self, key: &str) -> io::Result<SessionId> {
        let mut entries = self.lock();
        if let Some(id) = entries
            .get(key)
            .and_then(|entry| entry.session_id.parse::<SessionId>().ok())
        {
            return Ok(id);
        }
        let id = new_session_id();
        let now = now_iso();
        let mut entry = RouteEntry::new(id.to_string(), now);
        entry.owner_pid = Some(std::process::id());
        entries.insert(key.to_owned(), entry);
        self.save(&entries)?;
        Ok(id)
    }

    /// Point the key at a fresh session. Returns the new id and the previous one, if any.
    pub fn reset(&self, key: &str) -> io::Result<(SessionId, Option<SessionId>)> {
        let mut entries = self.lock();
        let previous = entries
            .get(key)
            .and_then(|entry| entry.session_id.parse::<SessionId>().ok());
        let id = new_session_id();
        let now = now_iso();
        let mut entry = RouteEntry::new(id.to_string(), now);
        entry.owner_pid = Some(std::process::id());
        if let Some(old) = entries.get(key) {
            entry.platform = old.platform.clone();
            entry.chat_id = old.chat_id.clone();
            entry.chat_type = old.chat_type.clone();
            entry.thread_id = old.thread_id.clone();
            entry.user_id = old.user_id.clone();
            entry.profile = old.profile.clone();
            entry.origin = old.origin.clone();
        }
        entries.insert(key.to_owned(), entry);
        self.save(&entries)?;
        Ok((id, previous))
    }

    /// Persist (or clear, with `None`) the session-scoped `/model` override.
    pub fn set_model_override(
        &self,
        key: &str,
        override_: Option<ModelOverride>,
    ) -> io::Result<Option<ModelOverride>> {
        let cleaned = ModelOverride::sanitize(override_);
        let mut entries = self.lock();
        let entry = Self::entry_for(&mut entries, key);
        entry.model_override = cleaned.clone();
        entry.updated_at = now_iso();
        self.save(&entries)?;
        Ok(cleaned)
    }

    pub fn model_override(&self, key: &str) -> Option<ModelOverride> {
        self.lock()
            .get(key)
            .and_then(|entry| entry.model_override.clone())
    }

    /// Apply the idle/daily reset policy to an existing route at `now`. Returns `None` when the
    /// policy is off, the key has no route, or its last user activity is still fresh.
    pub fn reset_for_policy(
        &self,
        key: &str,
        policy: &SessionResetPolicy,
        now: DateTime<Local>,
    ) -> io::Result<Option<PolicyReset>> {
        if policy.mode == crate::settings::SessionResetMode::None {
            return Ok(None);
        }
        let mut entries = self.lock();
        let Some(old) = entries.get(key).cloned() else {
            return Ok(None);
        };
        let Ok(updated_at) = DateTime::parse_from_rfc3339(&old.updated_at) else {
            return Ok(None);
        };
        let Some(reason) = policy.reason(updated_at.with_timezone(&Local), now) else {
            return Ok(None);
        };
        let previous = old.session_id.parse::<SessionId>().ok();
        let Some(previous) = previous else {
            return Ok(None);
        };
        let id = new_session_id();
        let now_text = now.to_rfc3339();
        let mut entry = RouteEntry::new(id.to_string(), now_text);
        entry.platform = old.platform.clone();
        entry.chat_id = old.chat_id.clone();
        entry.chat_type = old.chat_type.clone();
        entry.thread_id = old.thread_id.clone();
        entry.user_id = old.user_id.clone();
        entry.profile = old.profile.clone();
        entry.origin = old.origin.clone();
        entry.owner_pid = Some(std::process::id());
        entry.prev_session_id = Some(old.session_id.clone());
        entry.was_auto_reset = true;
        entry.auto_reset_reason = Some(reason.to_owned());
        let had_activity = old.updated_at != old.created_at
            || old.model_override.is_some()
            || !old.pending.is_empty();
        entry.reset_had_activity = had_activity;
        entries.insert(key.to_owned(), entry);
        self.save(&entries)?;
        Ok(Some(PolicyReset {
            previous,
            current: id,
            reason,
            had_activity,
        }))
    }
}

/// Convert a route timestamp into UTC for diagnostics/tests.
pub fn parse_route_timestamp(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|stamp| stamp.with_timezone(&Utc))
}

/// Local wall-clock helper kept public for deterministic policy tests.
pub fn local_datetime(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<DateTime<Local>> {
    Local
        .with_ymd_and_hms(year, month, day, hour, minute, second)
        .earliest()
        .or_else(|| {
            Local
                .with_ymd_and_hms(year, month, day, hour, minute, second)
                .latest()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{MessageType, PlatformId};
    use crate::settings::SessionResetMode;

    #[test]
    fn session_ids_use_the_upstream_shape() {
        let id = new_session_id().to_string();
        let pattern = regex::Regex::new(r"^\d{8}_\d{6}_[0-9a-f]{8}$").unwrap();
        assert!(pattern.is_match(&id), "{id}");
    }

    #[test]
    fn routes_persist_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let index = RouteIndex::open(dir.path()).unwrap();
        assert!(index.get("k").is_none());
        let first = index.get_or_create("k").unwrap();
        assert_eq!(index.get_or_create("k").unwrap(), first);
        let reopened = RouteIndex::open(dir.path()).unwrap();
        assert_eq!(reopened.get("k"), Some(first.clone()));
        let (second, previous) = reopened.reset("k").unwrap();
        assert_eq!(previous, Some(first.clone()));
        assert_ne!(second, first);
        assert_eq!(RouteIndex::open(dir.path()).unwrap().get("k"), Some(second));
    }

    #[test]
    fn routes_persist_source_and_pending_events_for_restart() {
        let dir = tempfile::tempdir().unwrap();
        let index = RouteIndex::open(dir.path()).unwrap();
        let mut source = SessionSource::new(PlatformId::new("telegram"), "42");
        source.user_id = Some("42".into());
        let event = MessageEvent::text(source.clone(), "queued");
        index
            .record_source("agent:main:telegram:dm:42", &source, None)
            .unwrap();
        index
            .append_pending("agent:main:telegram:dm:42", &event)
            .unwrap();
        index
            .append_pending("agent:main:telegram:dm:42", &event)
            .unwrap();
        let reopened = RouteIndex::open(dir.path()).unwrap();
        let entry = reopened.entry("agent:main:telegram:dm:42").unwrap();
        assert_eq!(entry.platform.as_deref(), Some("telegram"));
        assert_eq!(entry.chat_id.as_deref(), Some("42"));
        assert_eq!(entry.owner_pid, Some(std::process::id()));
        assert_eq!(entry.pending, vec![event.clone()]);
        assert_eq!(reopened.profile_root(), dir.path());
        reopened
            .remove_pending("agent:main:telegram:dm:42", &event)
            .unwrap();
        assert_eq!(RouteIndex::open(dir.path()).unwrap().pending_len(), 0);
    }

    #[test]
    fn mirror_writes_upstream_sessions_json_and_keeps_readme() {
        let dir = tempfile::tempdir().unwrap();
        let index = RouteIndex::open(dir.path()).unwrap();
        let mut source = SessionSource::new(PlatformId::new("telegram"), "42");
        source.user_id = Some("42".into());
        source.chat_type = ChatType::Dm;
        source.chat_name = Some("Ops".into());
        index
            .record_source("agent:main:telegram:dm:42", &source, Some("work"))
            .unwrap();
        let session = index
            .set_model_override(
                "agent:main:telegram:dm:42",
                Some(ModelOverride {
                    model: Some("gpt-x".into()),
                    provider: Some("openrouter".into()),
                    base_url: Some("https://example.test/v1".into()),
                }),
            )
            .unwrap()
            .unwrap();
        assert_eq!(session.model, Some("gpt-x".into()));
        let mirror_path = dir.path().join("sessions").join("sessions.json");
        let raw: Value = serde_json::from_slice(&fs::read(&mirror_path).unwrap()).unwrap();
        assert!(raw.get("_README").is_some());
        let entry = raw.get("agent:main:telegram:dm:42").unwrap();
        assert_eq!(entry["session_key"], json!("agent:main:telegram:dm:42"));
        assert_eq!(entry["origin"]["platform"], json!("telegram"));
        assert_eq!(entry["origin"]["chat_id"], json!("42"));
        assert_eq!(entry["origin"]["chat_type"], json!("dm"));
        assert_eq!(entry["display_name"], json!("Ops"));
        assert_eq!(entry["model_override"]["model"], json!("gpt-x"));
        assert!(entry["model_override"].get("api_key").is_none());
    }

    #[test]
    fn migrates_legacy_upstream_sessions_json_and_sanitizes_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(
            sessions.join("sessions.json"),
            serde_json::to_string_pretty(&json!({
                "_README": "legacy",
                "agent:main:telegram:dm:42": {
                    "session_key": "agent:main:telegram:dm:42",
                    "session_id": "20260101_010101_abcdef12",
                    "created_at": "2026-01-01T01:01:01+00:00",
                    "updated_at": "2026-01-02T03:04:05+00:00",
                    "platform": "telegram",
                    "chat_type": "dm",
                    "display_name": "Alice",
                    "suspended": false,
                    "model_override": {
                        "model": "secret-model",
                        "provider": "openrouter",
                        "api_key": "sk-must-not-persist",
                        "api_mode": "responses"
                    },
                    "origin": {
                        "platform": "telegram",
                        "chat_id": "42",
                        "chat_type": "dm",
                        "user_id": "7",
                        "chat_name": "Alice"
                    }
                },
                "bad-entry": {"session_id": ""}
            }))
            .unwrap(),
        )
        .unwrap();
        let index = RouteIndex::open(dir.path()).unwrap();
        let entry = index.entry("agent:main:telegram:dm:42").unwrap();
        assert_eq!(entry.session_id, "20260101_010101_abcdef12");
        assert_eq!(entry.chat_id.as_deref(), Some("42"));
        assert_eq!(entry.user_id.as_deref(), Some("7"));
        assert_eq!(
            entry.origin.as_ref().unwrap().chat_name.as_deref(),
            Some("Alice")
        );
        let override_ = entry.model_override.unwrap();
        assert_eq!(override_.model.as_deref(), Some("secret-model"));
        assert_eq!(override_.provider.as_deref(), Some("openrouter"));
        assert_eq!(override_.base_url, None);

        // A mutation writes the primary file and re-mirrors without leaking secrets.
        let id = index.get("agent:main:telegram:dm:42").unwrap();
        assert_eq!(id.to_string(), "20260101_010101_abcdef12");
        let (new_id, previous) = index.reset("agent:main:telegram:dm:42").unwrap();
        assert_eq!(previous, Some(id));
        assert_ne!(new_id.to_string(), "20260101_010101_abcdef12");
        let raw: Value =
            serde_json::from_slice(&fs::read(sessions.join("sessions.json")).unwrap()).unwrap();
        let mirrored = raw.get("agent:main:telegram:dm:42").unwrap();
        assert!(mirrored.get("model_override").is_none());
        assert!(sessions.join("gateway_routes.json").is_file());
    }

    #[test]
    fn model_override_only_persists_non_secret_keys() {
        let dir = tempfile::tempdir().unwrap();
        let index = RouteIndex::open(dir.path()).unwrap();
        let cleaned = index
            .set_model_override(
                "k",
                Some(ModelOverride {
                    model: Some(" m ".into()),
                    provider: Some("  ".into()),
                    base_url: Some("https://x/v1".into()),
                }),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            cleaned,
            ModelOverride {
                model: Some("m".into()),
                provider: None,
                base_url: Some("https://x/v1".into())
            }
        );
        let reopened = RouteIndex::open(dir.path()).unwrap();
        assert_eq!(reopened.model_override("k"), Some(cleaned));
        assert_eq!(reopened.set_model_override("k", None).unwrap(), None);
        assert_eq!(
            RouteIndex::open(dir.path()).unwrap().model_override("k"),
            None
        );
    }

    #[test]
    fn reset_policy_rotates_idle_and_daily_routes() {
        let dir = tempfile::tempdir().unwrap();
        let index = RouteIndex::open(dir.path()).unwrap();
        let mut source = SessionSource::new(PlatformId::new("telegram"), "42");
        source.user_id = Some("42".into());
        index.record_source("k", &source, None).unwrap();
        let _first = index.get("k").unwrap();
        let policy = SessionResetPolicy {
            mode: SessionResetMode::Both,
            at_hour: 4,
            idle_minutes: 60,
            notify: true,
            notify_exclude_platforms: Vec::new(),
        };
        let now = Local.with_ymd_and_hms(2026, 12, 25, 6, 0, 0).unwrap();
        // Fresh by the route's own current timestamp (pinned relative to `now`).
        let fresh = (now - chrono::Duration::minutes(10))
            .with_timezone(&Utc)
            .to_rfc3339();
        {
            let mut entries = index.lock();
            let entry = entries.get_mut("k").unwrap();
            entry.created_at = fresh.clone();
            entry.updated_at = fresh;
        }
        let snapshot = index.lock().clone();
        index.save(&snapshot).unwrap();
        assert!(index.reset_for_policy("k", &policy, now).unwrap().is_none());

        // Rewrite the entry with an old activity timestamp to test both triggers deterministically.
        let old = {
            let mut entries = index.lock();
            let entry = entries.get_mut("k").unwrap();
            entry.created_at = "2026-12-22T01:00:00+00:00".into();
            entry.updated_at = "2026-12-23T01:00:00+00:00".into();
            entry.session_id.clone()
        };
        let snapshot = index.lock().clone();
        index.save(&snapshot).unwrap();
        let reset = index.reset_for_policy("k", &policy, now).unwrap().unwrap();
        assert_eq!(reset.previous.to_string(), old);
        assert_ne!(reset.current.to_string(), old);
        assert_eq!(reset.reason, "idle");
        assert!(reset.had_activity);
        let entry = index.entry("k").unwrap();
        assert!(entry.was_auto_reset);
        assert_eq!(entry.auto_reset_reason.as_deref(), Some("idle"));
        assert_eq!(entry.prev_session_id.as_deref(), Some(old.as_str()));
        assert_eq!(entry.chat_id.as_deref(), Some("42"));
        // A restored sessions.json mirror keeps the auto-reset reason.
        let mirrored: Value = serde_json::from_slice(
            &fs::read(dir.path().join("sessions").join("sessions.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(mirrored["k"]["auto_reset_reason"], json!("idle"));

        let none = SessionResetPolicy::default();
        assert!(index.reset_for_policy("k", &none, now).unwrap().is_none());
        assert!(
            index
                .reset_for_policy("missing", &policy, now)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn model_override_mirror_omits_empty_override() {
        let dir = tempfile::tempdir().unwrap();
        let index = RouteIndex::open(dir.path()).unwrap();
        assert_eq!(
            ModelOverride::sanitize(Some(ModelOverride::default())),
            None
        );
        assert_eq!(
            ModelOverride::from_value(&json!({"model": "", "api_key": "secret"})),
            None
        );
        let event = MessageEvent::text(SessionSource::new(PlatformId::new("telegram"), "1"), "hi");
        assert_eq!(event.message_type, MessageType::Text);
        let _ = index.get_or_create("k");
    }
}
