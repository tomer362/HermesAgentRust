//! Cross-connection bot relay: Desktop-synced remote roster, on-disk outbox/claimed/replies and
//! injectable-clock drain/replay semantics.
//!
//! Port of upstream `bots/relay.py` minus the Desktop socket itself. All paths use [`PathBuf`]
//! joins (no platform separators embedded in strings), and every clock-dependent operation takes
//! an injectable [`Clock`] so timeout/TTL tests need no sleeps.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use hermes_runtime::clock::{Clock, SystemClock};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::author::{TurnAuthor, turn_author_env as author_env};
use super::failure;
use super::roster::alias_forms;

pub const RELAY_DIR_NAME: &str = "bot_relay";
pub const ROSTER_FILE: &str = "roster.json";
pub const OUTBOX_DIR: &str = "outbox";
pub const CLAIMED_DIR: &str = "claimed";
pub const REPLIES_DIR: &str = "replies";
pub const LOCKS_DIR: &str = "locks";

pub const TURN_WAIT_SECONDS_FALLBACK: f64 = 120.0;
pub const DEFAULT_ENVELOPE_TTL_SECONDS: i64 = 900;
pub const TURN_ATTEMPT_TIMEOUT_SECONDS: f64 = 600.0;
pub const TURN_MAX_ATTEMPTS: i64 = 2;
pub const DESKTOP_DELIVER_SETTLEMENT_MARGIN_SECONDS: f64 = 180.0;
pub const DESKTOP_DELIVER_TIMEOUT_SECONDS: f64 = TURN_WAIT_SECONDS_FALLBACK
    + TURN_ATTEMPT_TIMEOUT_SECONDS * (TURN_MAX_ATTEMPTS as f64)
    + DESKTOP_DELIVER_SETTLEMENT_MARGIN_SECONDS;
pub const REOFFER_AFTER_SECONDS: f64 = DESKTOP_DELIVER_TIMEOUT_SECONDS + 60.0;
pub const REPLY_WAIT_SECONDS: f64 = REOFFER_AFTER_SECONDS + DESKTOP_DELIVER_TIMEOUT_SECONDS + 60.0;
pub const STALE_AFTER_SECONDS: f64 = 6.0 * 3600.0;
pub const ROSTER_FRESH_SECONDS: f64 = 600.0;

fn handle_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$").expect("handle regex"))
}

fn envelope_id_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{32}$").expect("envelope id regex"))
}

fn sender_stamp_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)^(Message from 🤖 .+? \(@)([A-Za-z0-9_-]+)(\): )")
            .expect("sender stamp regex")
    })
}

/// One validated row of the Desktop-pushed remote roster.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAgent {
    pub profile: String,
    pub handle: String,
    pub connection_id: String,
    #[serde(default)]
    pub connection_label: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub online: Option<bool>,
}

impl RemoteAgent {
    pub fn label(&self) -> String {
        let where_ = if self.connection_label.is_empty() {
            &self.connection_id
        } else {
            &self.connection_label
        };
        format!("@{} on {where_}", self.handle)
    }
}

/// Cross-connection envelope queued for the Desktop relay.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RelayEnvelope {
    pub id: String,
    pub created_at: f64,
    #[serde(default)]
    pub canonical_delivery_v1: bool,
    pub from_profile: String,
    pub from_handle: String,
    pub target_connection: String,
    pub target_profile: String,
    pub target_handle: String,
    pub message: String,
}

impl RelayEnvelope {
    pub fn to_value(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Some(object) = value.as_object_mut() {
            object.insert("created_at".to_owned(), json!(self.created_at as i64));
        }
        value
    }

    pub fn label(&self) -> String {
        format!("@{} on {}", self.target_handle, self.target_connection)
    }
}

/// Persisted reply/error for one envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayReply {
    pub id: String,
    pub at: i64,
    #[serde(default)]
    pub reply: String,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub reason: String,
}

/// Refusal from `enqueue_envelope` when a target is definitively offline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayRefused {
    pub reason: String,
    pub message: String,
}

impl std::fmt::Display for RelayRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RelayRefused {}

/// Remote target resolution outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteTargetMatch {
    Found(RemoteAgent),
    Ambiguous,
}

/// Bot-mode config helpers read lazily from a profile config.
pub fn bot_mode_cfg_i64(root: &Path, key: &str) -> Option<i64> {
    let raw = hermes_config::profile_config::read_config(root).ok()?;
    let doc = hermes_config::document::parse_document(&raw).ok()?;
    doc.get("bot_mode")
        .and_then(|section| section.get(key))
        .and_then(Value::as_i64)
}

pub fn envelope_ttl_seconds(root: &Path) -> i64 {
    bot_mode_cfg_i64(root, "envelope_ttl_seconds").unwrap_or(DEFAULT_ENVELOPE_TTL_SECONDS)
}

pub fn turn_wait_seconds(root: &Path) -> f64 {
    bot_mode_cfg_i64(root, "turn_wait_seconds")
        .map(|value| (value as f64).max(0.0))
        .unwrap_or(TURN_WAIT_SECONDS_FALLBACK)
}

pub fn relay_root(root: &Path) -> PathBuf {
    root.join(RELAY_DIR_NAME)
}

fn ensure_dirs(root: &Path) -> Result<PathBuf, String> {
    let base = relay_root(root);
    for sub in [OUTBOX_DIR, CLAIMED_DIR, REPLIES_DIR] {
        fs::create_dir_all(base.join(sub)).map_err(|error| format!("create relay dir: {error}"))?;
    }
    Ok(base)
}

fn atomic_write_json(path: &Path, value: &Value, sort_keys: bool) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "state file has no parent directory".to_owned())?;
    fs::create_dir_all(parent).map_err(|error| format!("create state dir: {error}"))?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)
        .map_err(|error| format!("stage state file: {error}"))?;
    let rendered = if sort_keys {
        let mut clone = value.clone();
        sort_json(&mut clone);
        serde_json::to_vec(&clone)
    } else {
        serde_json::to_vec(value)
    }
    .map_err(|error| format!("serialize state: {error}"))?;
    staged
        .write_all(&rendered)
        .map_err(|error| format!("write state: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    staged
        .persist(path)
        .map_err(|error| format!("replace state file: {}", error.error))?;
    Ok(())
}

fn sort_json(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = std::mem::take(map).into_iter().collect();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            for (key, mut item) in entries {
                sort_json(&mut item);
                map.insert(key, item);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(sort_json),
        _ => {}
    }
}

fn file_mtime_secs(path: &Path) -> Option<f64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs_f64())
}

fn normalize_roster_row(row: &Value) -> Option<RemoteAgent> {
    let object = row.as_object()?;
    let text = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned()
    };
    let profile = text("profile");
    if profile.is_empty() {
        return None;
    }
    let handle = {
        let raw = text("handle");
        let raw = raw.trim_start_matches('@').to_owned();
        if raw.is_empty() {
            if profile == "default" {
                "hermes".to_owned()
            } else {
                profile.clone()
            }
        } else {
            raw
        }
    };
    let connection_id = text("connection_id");
    if connection_id.is_empty()
        || !handle_re().is_match(&handle)
        || !handle_re().is_match(&profile)
        || !handle_re().is_match(&connection_id)
    {
        return None;
    }
    let connection_label = text("connection_label").chars().take(80).collect();
    let title = text("title").chars().take(120).collect();
    let description = text("description")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(160)
        .collect();
    let online = object.get("online").and_then(Value::as_bool);
    Some(RemoteAgent {
        profile,
        handle,
        connection_id,
        connection_label,
        title,
        description,
        online,
    })
}

/// Atomically persist the Desktop-pushed remote roster; returns accepted count.
pub fn write_remote_roster(root: &Path, rows: &[Value], now: f64) -> Result<usize, String> {
    let base = ensure_dirs(root)?;
    let mut by_key: BTreeMap<(String, String), RemoteAgent> = BTreeMap::new();
    for row in rows {
        if let Some(normalized) = normalize_roster_row(row) {
            by_key
                .entry((normalized.connection_id.clone(), normalized.profile.clone()))
                .or_insert(normalized);
        }
    }
    let agents: Vec<RemoteAgent> = by_key.into_values().collect();
    let count = agents.len();
    let payload = json!({"updated_at": now as i64, "agents": agents});
    atomic_write_json(&base.join(ROSTER_FILE), &payload, true)?;
    Ok(count)
}

fn read_roster_document(root: &Path) -> Option<(Vec<RemoteAgent>, Option<f64>)> {
    let path = relay_root(root).join(ROSTER_FILE);
    let raw = fs::read_to_string(path).ok()?;
    let data: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    let object = data.as_object()?;
    let updated = object.get("updated_at").and_then(Value::as_f64);
    let agents = object.get("agents")?.as_array()?;
    let rows = agents.iter().filter_map(normalize_roster_row).collect();
    Some((rows, updated))
}

/// Current remote roster (possibly empty). Corrupt or missing reads as empty.
pub fn read_remote_roster(root: &Path) -> Vec<RemoteAgent> {
    read_roster_document(root)
        .map(|(rows, _)| rows)
        .unwrap_or_default()
}

fn target_ids(row: &RemoteAgent) -> BTreeSet<String> {
    BTreeSet::from([row.handle.to_lowercase(), row.profile.to_lowercase()])
}

fn target_aliases(row: &RemoteAgent) -> BTreeSet<String> {
    let mut aliases = target_ids(row);
    aliases.extend(alias_forms(&row.title));
    aliases
}

/// Resolve a bare handle/profile/title slug or `<form>@<connection-id>` against the remote roster.
pub fn resolve_remote_target(
    raw_target: &str,
    roster: &[RemoteAgent],
) -> Option<RemoteTargetMatch> {
    let stripped = raw_target.trim().trim_start_matches('@');
    let (want, connection) = match stripped.split_once('@') {
        Some((want, conn)) => (want.trim(), Some(conn.trim())),
        None => (stripped, None),
    };
    if want.is_empty() || connection.is_some_and(str::is_empty) {
        return None;
    }
    let want = want.to_lowercase();
    let connection = connection.map(str::to_lowercase);
    let rows: Vec<&RemoteAgent> = roster
        .iter()
        .filter(|row| {
            connection
                .as_deref()
                .is_none_or(|conn| row.connection_id.eq_ignore_ascii_case(conn))
        })
        .collect();
    let mut matches: Vec<&RemoteAgent> = rows
        .iter()
        .copied()
        .filter(|row| target_ids(row).contains(&want))
        .collect();
    if matches.is_empty() {
        matches = rows
            .into_iter()
            .filter(|row| target_aliases(row).contains(&want))
            .collect();
    }
    match matches.as_slice() {
        [] => None,
        [row] => Some(RemoteTargetMatch::Found((*row).clone())),
        _ => Some(RemoteTargetMatch::Ambiguous),
    }
}

fn title_slug(row: &RemoteAgent) -> String {
    let title = row.title.trim().to_lowercase();
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches('-').to_owned();
    alias_forms(&row.title)
        .contains(&slug)
        .then_some(slug)
        .unwrap_or_default()
}

/// One unambiguous target string per row, shortest first.
pub fn remote_target_forms(roster: &[RemoteAgent], local_taken: &BTreeSet<String>) -> Vec<String> {
    let taken: BTreeSet<String> = local_taken.iter().map(|form| form.to_lowercase()).collect();
    let mut id_claims: BTreeMap<String, usize> = BTreeMap::new();
    let mut alias_claims: BTreeMap<String, usize> = BTreeMap::new();
    for row in roster {
        for form in target_ids(row) {
            *id_claims.entry(form.to_lowercase()).or_default() += 1;
        }
        for form in target_aliases(row) {
            *alias_claims.entry(form.to_lowercase()).or_default() += 1;
        }
    }
    roster
        .iter()
        .map(|row| {
            let slug = title_slug(row);
            for (candidate, claims) in [(row.handle.clone(), &id_claims), (slug, &alias_claims)] {
                let lower = candidate.to_lowercase();
                if !candidate.is_empty()
                    && !taken.contains(&lower)
                    && claims.get(&lower).copied().unwrap_or(0) == 1
                {
                    return candidate;
                }
            }
            format!("{}@{}", row.handle, row.connection_id)
        })
        .collect()
}

/// Target forms that address rows matching `raw_target` (for ambiguity errors).
pub fn matching_target_forms(
    raw_target: &str,
    roster: &[RemoteAgent],
    local_taken: &BTreeSet<String>,
) -> Vec<String> {
    let want = raw_target
        .trim()
        .trim_start_matches('@')
        .split('@')
        .next()
        .unwrap_or_default()
        .to_lowercase();
    remote_target_forms(roster, local_taken)
        .into_iter()
        .zip(roster)
        .filter(|(_, row)| target_aliases(row).contains(&want))
        .map(|(form, _)| form)
        .collect()
}

/// Rewrite a relayed DM's sender stamp so its `@handle` is the reply-safe form for this gateway.
pub fn qualify_sender_stamp(
    message: &str,
    from_handle: &str,
    from_connection: &str,
    roster: &[RemoteAgent],
    local_taken: &BTreeSet<String>,
) -> String {
    let handle = from_handle.trim().trim_start_matches('@');
    let connection = from_connection.trim();
    let Some(captures) = sender_stamp_re().captures(message) else {
        return message.to_owned();
    };
    if !handle_re().is_match(handle) || !handle_re().is_match(connection) {
        return message.to_owned();
    }
    let forms = remote_target_forms(roster, local_taken);
    let by_key: BTreeMap<(String, String), String> = roster
        .iter()
        .zip(forms)
        .map(|(row, form)| {
            (
                (row.connection_id.to_lowercase(), row.handle.to_lowercase()),
                form,
            )
        })
        .collect();
    let form = by_key
        .get(&(connection.to_lowercase(), handle.to_lowercase()))
        .cloned()
        .unwrap_or_else(|| format!("{handle}@{connection}"));
    let whole = captures.get(0).expect("full match");
    let prefix = captures.get(1).map_or("", |m| m.as_str());
    let suffix = captures.get(3).map_or("", |m| m.as_str());
    format!("{prefix}{form}{suffix}{}", &message[whole.end()..])
}

/// Liveness tri-state for a remote target from a fresh roster. `None` means unknown (fail open).
pub fn target_liveness(root: &Path, target: &RemoteAgent, now: f64) -> Option<bool> {
    let (roster, updated) = read_roster_document(root)?;
    let updated = updated.or_else(|| file_mtime_secs(&relay_root(root).join(ROSTER_FILE)))?;
    if now - updated > ROSTER_FRESH_SECONDS || roster.is_empty() {
        return None;
    }
    let row = roster
        .iter()
        .find(|row| row.connection_id == target.connection_id && row.profile == target.profile)?;
    row.online
}

/// Queue a cross-connection DM. Refuses with `runtime_offline` when the target is definitely
/// offline; unknown liveness enqueues (fail open).
pub fn enqueue_envelope(
    root: &Path,
    target: &RemoteAgent,
    message: &str,
    sender_profile: &str,
    sender_handle: &str,
    now: f64,
) -> Result<RelayEnvelope, RelayRefused> {
    if target_liveness(root, target, now) == Some(false) {
        return Err(RelayRefused {
            reason: failure::RUNTIME_OFFLINE.to_owned(),
            message: format!(
                "{} is offline right now — the message was NOT queued. Try again once that machine reconnects to the Desktop.",
                target.label()
            ),
        });
    }
    let base = ensure_dirs(root).map_err(|message| RelayRefused {
        reason: failure::UNKNOWN.to_owned(),
        message,
    })?;
    let envelope = RelayEnvelope {
        id: uuid::Uuid::new_v4().simple().to_string(),
        created_at: now,
        canonical_delivery_v1: true,
        from_profile: sender_profile.to_owned(),
        from_handle: sender_handle.to_owned(),
        target_connection: target.connection_id.clone(),
        target_profile: target.profile.clone(),
        target_handle: target.handle.clone(),
        message: message.to_owned(),
    };
    atomic_write_json(
        &base.join(OUTBOX_DIR).join(format!("{}.json", envelope.id)),
        &envelope.to_value(),
        false,
    )
    .map_err(|message| RelayRefused {
        reason: failure::UNKNOWN.to_owned(),
        message,
    })?;
    Ok(envelope)
}

fn envelope_from_path(path: &Path) -> Option<(RelayEnvelope, f64)> {
    let raw = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    let object = value.as_object()?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let created = object
        .get("created_at")
        .and_then(Value::as_f64)
        .or_else(|| file_mtime_secs(path))
        .unwrap_or(0.0);
    let text = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let envelope = RelayEnvelope {
        id,
        created_at: created,
        canonical_delivery_v1: object
            .get("canonical_delivery_v1")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        from_profile: text("from_profile"),
        from_handle: text("from_handle"),
        target_connection: text("target_connection"),
        target_profile: text("target_profile"),
        target_handle: text("target_handle"),
        message: text("message"),
    };
    Some((envelope, created))
}

fn queued_at(path: &Path) -> (f64, String) {
    let created = envelope_from_path(path)
        .map(|(_, created)| created)
        .unwrap_or(0.0);
    (
        created,
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned(),
    )
}

fn expire_if_stale(root: &Path, path: &Path, ttl: f64, now: f64) -> bool {
    let Some((envelope, created)) = envelope_from_path(path) else {
        return false;
    };
    if ttl <= 0.0 || now - created <= ttl {
        return false;
    }
    let _ = write_reply(
        root,
        &envelope.id,
        "",
        &format!(
            "queued message to @{} on {} expired after {ttl}s waiting for the Desktop to drain it — it was NOT delivered. Resend once the Desktop reconnects.",
            if envelope.target_handle.is_empty() {
                "?"
            } else {
                &envelope.target_handle
            },
            if envelope.target_connection.is_empty() {
                "?"
            } else {
                &envelope.target_connection
            },
        ),
        failure::QUEUED_EXPIRED,
        now,
    );
    true
}

fn settle_pre_upgrade_claim(root: &Path, _path: &Path, envelope: &RelayEnvelope, now: f64) {
    let created = envelope.created_at;
    if now - created < REOFFER_AFTER_SECONDS {
        return;
    }
    let label = format!(
        "@{} on {}",
        if envelope.target_handle.is_empty() {
            "?"
        } else {
            &envelope.target_handle
        },
        if envelope.target_connection.is_empty() {
            "?"
        } else {
            &envelope.target_connection
        }
    );
    let _ = write_reply(
        root,
        &envelope.id,
        "",
        &format!(
            "the message to {label} was picked up before this gateway was upgraded and its delivery was never reported — it may or may not have been delivered. It will not be retried; check with the recipient before resending."
        ),
        failure::UNKNOWN,
        now,
    );
}

fn replay_unanswered(
    root: &Path,
    base: &Path,
    seen: &BTreeSet<String>,
    now: f64,
) -> Vec<((f64, String), RelayEnvelope)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(base.join(CLAIMED_DIR)) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort_by(|left, right| {
        let left_key = queued_at(left);
        let right_key = queued_at(right);
        left_key
            .0
            .total_cmp(&right_key.0)
            .then_with(|| left_key.1.cmp(&right_key.1))
    });
    for path in paths {
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let Some((envelope, created)) = envelope_from_path(&path) else {
            continue;
        };
        if !envelope.id.is_empty()
            && base
                .join(REPLIES_DIR)
                .join(format!("{}.json", envelope.id))
                .exists()
        {
            continue;
        }
        if seen.contains(&envelope.id) {
            continue;
        }
        let label = format!(
            "@{} on {}",
            if envelope.target_handle.is_empty() {
                "?"
            } else {
                &envelope.target_handle
            },
            if envelope.target_connection.is_empty() {
                "?"
            } else {
                &envelope.target_connection
            }
        );
        if !envelope.canonical_delivery_v1 {
            settle_pre_upgrade_claim(root, &path, &envelope, now);
            continue;
        }
        if !envelope.id.is_empty() && now - created > REPLY_WAIT_SECONDS {
            let _ = write_reply(
                root,
                &envelope.id,
                "",
                &format!(
                    "no reply from {label} within {REPLY_WAIT_SECONDS}s of sending — the Desktop picked the message up but never reported a delivery. It will not be retried; resend if it matters."
                ),
                failure::DELIVERY_TIMEOUT,
                now,
            );
            continue;
        }
        out.push((queued_at(&path), envelope));
    }
    out
}

/// Drain the outbox oldest-first. Claimed-but-unanswered canonical envelopes replay until a reply
/// lands or their wait budget expires with a typed timeout reply.
pub fn claim_pending_envelopes(root: &Path, now: f64) -> Vec<RelayEnvelope> {
    let Ok(base) = ensure_dirs(root) else {
        return Vec::new();
    };
    let _ = sweep_stale(root, now, STALE_AFTER_SECONDS);
    let ttl = envelope_ttl_seconds(root) as f64;
    let mut collected: Vec<((f64, String), RelayEnvelope)> = Vec::new();
    let mut paths: Vec<PathBuf> = fs::read_dir(base.join(OUTBOX_DIR))
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    paths.sort_by(|left, right| {
        let left_key = queued_at(left);
        let right_key = queued_at(right);
        left_key
            .0
            .total_cmp(&right_key.0)
            .then_with(|| left_key.1.cmp(&right_key.1))
    });
    for path in paths {
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        if expire_if_stale(root, &path, ttl, now) {
            let _ = fs::remove_file(&path);
            continue;
        }
        let order = queued_at(&path);
        let claimed = base.join(CLAIMED_DIR).join(
            path.file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("envelope.json")),
        );
        if fs::rename(&path, &claimed).is_err() {
            continue;
        }
        if let Some((envelope, _)) = envelope_from_path(&claimed) {
            collected.push((order, envelope));
        }
    }
    collected.sort_by(|left, right| {
        left.0
            .0
            .total_cmp(&right.0.0)
            .then_with(|| left.0.1.cmp(&right.0.1))
    });
    let seen: BTreeSet<String> = collected.iter().map(|(_, env)| env.id.clone()).collect();
    collected.extend(replay_unanswered(root, &base, &seen, now));
    collected.sort_by(|left, right| {
        left.0
            .0
            .total_cmp(&right.0.0)
            .then_with(|| left.0.1.cmp(&right.0.1))
    });
    collected
        .into_iter()
        .map(|(_, envelope)| envelope)
        .collect()
}

/// Persist the reply/error for an envelope. Idempotent by envelope id: the first settled reply
/// stands, error or not.
pub fn write_reply(
    root: &Path,
    envelope_id: &str,
    reply: &str,
    error: &str,
    reason: &str,
    now: f64,
) -> Result<PathBuf, String> {
    let safe = envelope_id.trim();
    if !envelope_id_re().is_match(safe) {
        return Err(format!("invalid envelope id: {envelope_id:?}"));
    }
    let base = ensure_dirs(root)?;
    let path = base.join(REPLIES_DIR).join(format!("{safe}.json"));
    if path.exists() {
        return Ok(path);
    }
    let mut code = reason.trim().to_owned();
    if code.is_empty() && !error.trim().is_empty() {
        code = failure::classify_agent_error(error).to_owned();
    }
    let payload = RelayReply {
        id: safe.to_owned(),
        at: now as i64,
        reply: reply.to_owned(),
        error: error.to_owned(),
        reason: code,
    };
    atomic_write_json(
        &path,
        &serde_json::to_value(&payload).map_err(|error| error.to_string())?,
        false,
    )?;
    Ok(path)
}

/// Read a persisted reply for an envelope id.
pub fn read_reply(root: &Path, envelope_id: &str) -> Option<RelayReply> {
    let safe = envelope_id.trim();
    if !envelope_id_re().is_match(safe) {
        return None;
    }
    let path = relay_root(root)
        .join(REPLIES_DIR)
        .join(format!("{safe}.json"));
    let raw = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    serde_json::from_value(value).ok()
}

/// Remove stale relay artifacts older than `max_age_seconds`; returns removed count.
pub fn sweep_stale(root: &Path, now: f64, max_age_seconds: f64) -> usize {
    let base = relay_root(root);
    let mut removed = 0;
    for sub in [CLAIMED_DIR, REPLIES_DIR, OUTBOX_DIR] {
        let Ok(entries) = fs::read_dir(base.join(sub)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Some(modified) = file_mtime_secs(&path) else {
                continue;
            };
            if now - modified > max_age_seconds && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Hourly sweep of stale relay artifacts under the install root.
pub fn cleanup_bot_relay_artifacts(root: &Path, now: f64) -> usize {
    if !relay_root(root).is_dir() {
        return 0;
    }
    sweep_stale(root, now, STALE_AFTER_SECONDS)
}

/// Author of a relayed DM's recipient turn, from the sender fields.
pub fn delivery_turn_author(
    from_profile: &str,
    from_handle: &str,
    from_connection: Option<&str>,
) -> Option<TurnAuthor> {
    let profile = from_profile.trim();
    if profile.is_empty() {
        return None;
    }
    let origin = from_connection
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let id = match origin {
        Some(origin) => format!("bot:{origin}/{profile}"),
        None => format!("bot:{profile}"),
    };
    let handle = from_handle.trim();
    Some(TurnAuthor {
        id,
        name: if handle.is_empty() {
            profile.to_owned()
        } else {
            handle.to_owned()
        },
        is_bot: true,
        hops: None,
        origin: None,
    })
}

/// `HERMES_TURN_AUTHOR` environment assignment for a delivery child.
pub fn turn_author_env(author: &TurnAuthor) -> (String, String) {
    author_env(author)
}

/// Relay transport scoped to one sender-side relay root with an injectable clock.
#[derive(Clone)]
pub struct RelayStore {
    root: PathBuf,
    clock: Arc<dyn Clock>,
}

impl RelayStore {
    pub fn new(root: impl Into<PathBuf>, clock: Arc<dyn Clock>) -> Self {
        Self {
            root: root.into(),
            clock,
        }
    }

    pub fn system(root: impl Into<PathBuf>) -> Self {
        Self::new(root, Arc::new(SystemClock))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn now(&self) -> f64 {
        self.clock.now()
    }

    pub fn write_remote_roster(&self, rows: &[Value]) -> Result<usize, String> {
        write_remote_roster(&self.root, rows, self.now())
    }

    pub fn read_remote_roster(&self) -> Vec<RemoteAgent> {
        read_remote_roster(&self.root)
    }

    pub fn resolve_remote_target(&self, raw_target: &str) -> Option<RemoteTargetMatch> {
        resolve_remote_target(raw_target, &self.read_remote_roster())
    }

    pub fn enqueue(
        &self,
        target: &RemoteAgent,
        message: &str,
        sender_profile: &str,
        sender_handle: &str,
    ) -> Result<RelayEnvelope, RelayRefused> {
        enqueue_envelope(
            &self.root,
            target,
            message,
            sender_profile,
            sender_handle,
            self.now(),
        )
    }

    pub fn claim_pending(&self) -> Vec<RelayEnvelope> {
        claim_pending_envelopes(&self.root, self.now())
    }

    pub fn write_reply(
        &self,
        envelope_id: &str,
        reply: &str,
        error: &str,
        reason: &str,
    ) -> Result<PathBuf, String> {
        write_reply(&self.root, envelope_id, reply, error, reason, self.now())
    }

    pub fn read_reply(&self, envelope_id: &str) -> Option<RelayReply> {
        read_reply(&self.root, envelope_id)
    }

    pub fn sweep_stale(&self) -> usize {
        sweep_stale(&self.root, self.now(), STALE_AFTER_SECONDS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_runtime::clock::FakeClock;
    use serde_json::json;

    fn rows() -> Vec<Value> {
        vec![
            json!({
                "profile": "default",
                "handle": "hermes",
                "connection_id": "cloud-1",
                "connection_label": "Hermes Cloud",
                "title": "Moxie",
                "description": "Main cloud agent"
            }),
            json!({
                "profile": "researcher",
                "handle": "researcher",
                "connection_id": "ssh-vps",
                "connection_label": "VPS"
            }),
        ]
    }

    #[test]
    fn roster_roundtrip_validation_and_resolution() {
        let tmp = tempfile::tempdir().unwrap();
        let mut input = rows();
        input.extend([
            json!({"profile": "", "handle": "x", "connection_id": "c"}),
            json!({"profile": "bad name!", "connection_id": "c"}),
            json!("not-a-dict"),
            json!({"profile": "default", "handle": "hermes", "connection_id": "cloud-1"}),
        ]);
        let count = write_remote_roster(tmp.path(), &input, 100.0).unwrap();
        assert_eq!(count, 2);
        let roster = read_remote_roster(tmp.path());
        assert_eq!(
            roster
                .iter()
                .map(|r| r.profile.as_str())
                .collect::<Vec<_>>(),
            vec!["default", "researcher"]
        );
        assert_eq!(roster[0].title, "Moxie");
        assert!(matches!(
            resolve_remote_target("researcher", &roster),
            Some(RemoteTargetMatch::Found(row)) if row.connection_id == "ssh-vps"
        ));
        assert!(matches!(
            resolve_remote_target("@hermes", &roster),
            Some(RemoteTargetMatch::Found(row)) if row.profile == "default"
        ));
        assert!(matches!(
            resolve_remote_target("hermes@cloud-1", &roster),
            Some(RemoteTargetMatch::Found(row)) if row.profile == "default"
        ));
        assert!(resolve_remote_target("hermes@nope", &roster).is_none());
        assert!(resolve_remote_target("ghost", &roster).is_none());
    }

    #[test]
    fn ambiguous_and_target_forms() {
        let roster = vec![
            normalize_roster_row(&json!({"profile":"default","handle":"hermes","connection_id":"vps-1","title":"CoS Bot"})).unwrap(),
            normalize_roster_row(&json!({"profile":"default","handle":"hermes","connection_id":"cloud-1","title":"Ops Bot"})).unwrap(),
            normalize_roster_row(&json!({"profile":"cos-bot","handle":"cos-bot","connection_id":"cloud-1","title":"Other"})).unwrap(),
        ];
        let forms = remote_target_forms(&roster, &BTreeSet::new());
        assert_eq!(forms, vec!["hermes@vps-1", "ops-bot", "cos-bot"]);
        assert!(matches!(
            resolve_remote_target("cos-bot", &roster),
            Some(RemoteTargetMatch::Found(_))
        ));
        let ambiguous = vec![
            normalize_roster_row(&json!({"profile":"scout","handle":"scout","connection_id":"a"}))
                .unwrap(),
            normalize_roster_row(&json!({"profile":"scout","handle":"scout","connection_id":"b"}))
                .unwrap(),
        ];
        assert_eq!(
            resolve_remote_target("scout", &ambiguous),
            Some(RemoteTargetMatch::Ambiguous)
        );
        let forms = remote_target_forms(&ambiguous, &BTreeSet::new());
        assert_eq!(forms, vec!["scout@a", "scout@b"]);
    }

    #[test]
    fn qualification_rewrites_remote_default_stamp() {
        let roster = vec![
            normalize_roster_row(&json!({"profile":"default","handle":"hermes","connection_id":"vps-1","title":"CoS Bot"})).unwrap(),
            normalize_roster_row(&json!({"profile":"default","handle":"hermes","connection_id":"cloud-1","title":"Ops Bot"})).unwrap(),
        ];
        let rewritten = qualify_sender_stamp(
            "Message from 🤖 hermes (@hermes): ping",
            "hermes",
            "vps-1",
            &roster,
            &BTreeSet::new(),
        );
        assert_eq!(rewritten, "Message from 🤖 hermes (@cos-bot): ping");
    }

    #[test]
    fn ttl_zero_and_invalid_fall_back() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            envelope_ttl_seconds(tmp.path()),
            DEFAULT_ENVELOPE_TTL_SECONDS
        );
        fs::write(
            tmp.path().join("config.yaml"),
            "bot_mode:\n  envelope_ttl_seconds: 0\n",
        )
        .unwrap();
        assert_eq!(envelope_ttl_seconds(tmp.path()), 0);
        fs::write(
            tmp.path().join("config.yaml"),
            "bot_mode:\n  envelope_ttl_seconds: nope\n",
        )
        .unwrap();
        assert_eq!(
            envelope_ttl_seconds(tmp.path()),
            DEFAULT_ENVELOPE_TTL_SECONDS
        );
    }

    #[test]
    fn outbox_claim_replays_and_first_reply_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_000.0));
        let store = RelayStore::new(tmp.path(), clock.clone());
        store.write_remote_roster(&rows()).unwrap();
        let target = match store.resolve_remote_target("researcher").unwrap() {
            RemoteTargetMatch::Found(row) => row,
            _ => panic!("target"),
        };
        let env = store.enqueue(&target, "hi", "work", "work").unwrap();
        assert_eq!(env.id.len(), 32);
        let claimed = store.claim_pending();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, env.id);
        assert_eq!(store.claim_pending(), claimed);
        let first = store.write_reply(&env.id, "done", "", "").unwrap();
        let before = fs::read_to_string(&first).unwrap();
        let second = store
            .write_reply(&env.id, "replacement", "late", "delivery_timeout")
            .unwrap();
        assert_eq!(second, first);
        assert_eq!(fs::read_to_string(&first).unwrap(), before);
        assert!(store.claim_pending().is_empty());
        assert!(store.write_reply("../evil", "x", "", "").is_err());
    }

    #[test]
    fn offline_refusal_ttl_expiry_and_timeout_with_fake_clock() {
        let tmp = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(2_000.0));
        let store = RelayStore::new(tmp.path(), clock.clone());
        store.write_remote_roster(&rows()).unwrap();
        let mut target = match store.resolve_remote_target("researcher").unwrap() {
            RemoteTargetMatch::Found(row) => row,
            _ => panic!("target"),
        };
        target.online = Some(false);
        // Rewrite the row with online=false and a fresh timestamp.
        store
            .write_remote_roster(&[json!({
                "profile": "researcher", "handle": "researcher", "connection_id": "ssh-vps", "online": false
            })])
            .unwrap();
        let refused = store
            .enqueue(&target, "hi", "default", "hermes")
            .unwrap_err();
        assert_eq!(refused.reason, failure::RUNTIME_OFFLINE);
        assert!(refused.message.contains("offline"));

        // Unknown liveness (stale roster) fails open.
        clock.advance(ROSTER_FRESH_SECONDS + 1.0);
        let queued = store.enqueue(&target, "hi", "default", "hermes").unwrap();
        assert!(
            tmp.path()
                .join(RELAY_DIR_NAME)
                .join(OUTBOX_DIR)
                .join(format!("{}.json", queued.id))
                .exists()
        );

        // TTL expiry on claim writes queued_expired.
        clock.advance(DEFAULT_ENVELOPE_TTL_SECONDS as f64 + 1.0);
        assert!(store.claim_pending().is_empty());
        let reply = store.read_reply(&queued.id).unwrap();
        assert_eq!(reply.reason, failure::QUEUED_EXPIRED);
    }

    #[test]
    fn claimed_unanswered_replays_then_times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(5_000.0));
        let store = RelayStore::new(tmp.path(), clock.clone());
        let target = RemoteAgent {
            profile: "scout".to_owned(),
            handle: "scout".to_owned(),
            connection_id: "cloud-1".to_owned(),
            connection_label: String::new(),
            title: String::new(),
            description: String::new(),
            online: None,
        };
        let env = store.enqueue(&target, "lost", "w", "w").unwrap();
        assert_eq!(store.claim_pending()[0].id, env.id);
        clock.advance(10.0);
        assert_eq!(store.claim_pending()[0].id, env.id);
        clock.advance(REPLY_WAIT_SECONDS + 1.0);
        assert!(store.claim_pending().is_empty());
        let reply = store.read_reply(&env.id).unwrap();
        assert_eq!(reply.reason, failure::DELIVERY_TIMEOUT);
    }

    #[test]
    fn claim_ignores_non_object_envelope_and_orders_oldest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(10_000.0));
        let store = RelayStore::new(tmp.path(), clock.clone());
        let target = RemoteAgent {
            profile: "scout".to_owned(),
            handle: "scout".to_owned(),
            connection_id: "cloud-1".to_owned(),
            connection_label: String::new(),
            title: String::new(),
            description: String::new(),
            online: None,
        };
        let first = store.enqueue(&target, "first", "w", "w").unwrap();
        clock.advance(1.0);
        let second = store.enqueue(&target, "second", "w", "w").unwrap();
        let base = relay_root(tmp.path());
        fs::write(
            base.join(OUTBOX_DIR)
                .join(format!("{}.json", "9".repeat(32))),
            "\"nope\"",
        )
        .unwrap();
        let claimed = store.claim_pending();
        let ids: Vec<&str> = claimed.iter().map(|env| env.id.as_str()).collect();
        assert_eq!(ids, vec![first.id.as_str(), second.id.as_str()]);
        assert!(
            !base
                .join(OUTBOX_DIR)
                .join(format!("{}.json", "9".repeat(32)))
                .exists()
        );
        assert!(
            base.join(CLAIMED_DIR)
                .join(format!("{}.json", "9".repeat(32)))
                .exists()
        );
    }

    #[test]
    fn stale_artifact_sweep_with_fake_clock() {
        let tmp = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_000_000.0));
        let store = RelayStore::new(tmp.path(), clock.clone());
        let target = RemoteAgent {
            profile: "scout".to_owned(),
            handle: "scout".to_owned(),
            connection_id: "cloud-1".to_owned(),
            connection_label: String::new(),
            title: String::new(),
            description: String::new(),
            online: None,
        };
        let env = store.enqueue(&target, "old", "w", "w").unwrap();
        let reply = store.write_reply(&env.id, "done", "", "").unwrap();
        // File mtimes are wall-clock; set them explicitly to the fake-now minus stale window.
        let past = std::time::SystemTime::UNIX_EPOCH
            + std::time::Duration::from_secs_f64(1_000_000.0 - STALE_AFTER_SECONDS - 1.0);
        let _ = filetime_set(&reply, past);
        let outbox = relay_root(tmp.path())
            .join(OUTBOX_DIR)
            .join(format!("{}.json", env.id));
        let _ = filetime_set(&outbox, past);
        clock.advance(1.0);
        let removed = store.sweep_stale();
        assert_eq!(removed, 2);
        assert!(!reply.exists() && !outbox.exists());
    }

    fn filetime_set(path: &Path, time: std::time::SystemTime) -> std::io::Result<()> {
        // No external crate: `filetime` isn't a dependency; use std by writing then touching via
        // File::set_modified (stable since 1.75).
        let file = fs::OpenOptions::new().write(true).open(path)?;
        file.set_modified(time)
    }

    #[test]
    fn delivery_author_qualifies_remote_origin() {
        let local = delivery_turn_author("default", "hermes", None).unwrap();
        assert_eq!(local.id, "bot:default");
        assert!(local.is_bot);
        let remote = delivery_turn_author("scout", "scout", Some("cloud-1")).unwrap();
        assert_eq!(remote.id, "bot:cloud-1/scout");
        assert_eq!(remote.name, "scout");
    }
}
