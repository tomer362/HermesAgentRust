//! Skill usage telemetry, provenance and recoverable archive support for the curator.
//!
//! Ports the storage/provenance half of upstream `tools/skill_usage.py`: the profile sidecar
//! `skills/.usage.json` keyed by skill name (counters, `created_by`, `pinned`, `locked`,
//! lifecycle state), local/external/hub/bundled provenance, recovery archives under
//! `skills/.archive/`, and the reporting helpers behind `hermes curator status|usage|adopt`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use chrono::{SecondsFormat, Utc};
use serde_json::{Map, Value, json};

use hermes_config::file_lock::FileLock;

pub const STATE_ACTIVE: &str = "active";
pub const STATE_STALE: &str = "stale";
pub const STATE_ARCHIVED: &str = "archived";
const VALID_STATES: [&str; 3] = [STATE_ACTIVE, STATE_STALE, STATE_ARCHIVED];
const EXCLUDED_DIRS: [&str; 10] = [
    ".git",
    ".hub",
    ".archive",
    ".locks",
    ".curator_backups",
    ".venv",
    "venv",
    "node_modules",
    "__pycache__",
    "site-packages",
];

fn process_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn skills_dir(profile: &Path) -> PathBuf {
    profile.join("skills")
}

pub fn usage_path(profile: &Path) -> PathBuf {
    skills_dir(profile).join(".usage.json")
}

pub fn archive_dir(profile: &Path) -> PathBuf {
    skills_dir(profile).join(".archive")
}

pub fn suppressed_path(profile: &Path) -> PathBuf {
    skills_dir(profile).join(".curator_suppressed")
}

pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn empty_record() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("created_by".into(), Value::Null);
    map.insert("use_count".into(), json!(0));
    map.insert("view_count".into(), json!(0));
    map.insert("last_used_at".into(), Value::Null);
    map.insert("last_viewed_at".into(), Value::Null);
    map.insert("patch_count".into(), json!(0));
    map.insert("patch_generation".into(), json!(0));
    map.insert("last_reused_patch_generation".into(), json!(0));
    map.insert("last_patched_at".into(), Value::Null);
    map.insert("created_at".into(), Value::String(now_iso()));
    map.insert("state".into(), json!(STATE_ACTIVE));
    map.insert("pinned".into(), json!(false));
    map.insert("locked".into(), json!(false));
    map.insert("archived_at".into(), Value::Null);
    map.insert("first_seen_at".into(), Value::Null);
    map
}

fn backfilled(record: Option<&Value>) -> Map<String, Value> {
    let base = match record {
        Some(Value::Object(map)) => map.clone(),
        _ => empty_record(),
    };
    let mut out = base;
    for (key, value) in empty_record() {
        out.entry(key).or_insert(value);
    }
    out
}

fn value_int(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(number)) => number.as_i64().unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn non_negative_int(value: Option<&Value>) -> i64 {
    if matches!(value, Some(Value::Bool(_))) {
        return 0;
    }
    value_int(value).max(0)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        _ => false,
    }
}

fn parse_timestamp(value: Option<&Value>) -> Option<(chrono::DateTime<chrono::Utc>, String)> {
    let raw = value?.as_str()?;
    if raw.trim().is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|parsed| (parsed.with_timezone(&Utc), raw.to_owned()))
}

pub fn latest_activity_at(record: &Map<String, Value>) -> Option<String> {
    let mut stamps: Vec<(chrono::DateTime<chrono::Utc>, String)> = [
        record.get("last_used_at"),
        record.get("last_viewed_at"),
        record.get("last_patched_at"),
    ]
    .into_iter()
    .filter_map(parse_timestamp)
    .collect();
    stamps.sort_by_key(|a| a.0);
    stamps.pop().map(|(_, raw)| raw)
}

pub fn activity_count(record: &Map<String, Value>) -> i64 {
    ["use_count", "view_count", "patch_count"]
        .into_iter()
        .map(|key| value_int(record.get(key)))
        .sum()
}

/// Load `.usage.json` strictly: missing is `{}`, unreadable/invalid JSON or a non-object root
/// is an error (the lock guards fail closed on it). Non-object records are dropped.
pub fn load_usage_strict(profile: &Path) -> Result<Map<String, Value>, String> {
    let path = usage_path(profile);
    match fs::read_to_string(&path) {
        Ok(text) => {
            let text = text.trim_start_matches('\u{feff}');
            if text.trim().is_empty() {
                return Ok(Map::new());
            }
            let parsed: Value = serde_json::from_str(text)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            let Value::Object(map) = parsed else {
                return Err(format!("{} holds a non-object JSON value", path.display()));
            };
            Ok(map
                .into_iter()
                .filter(|(_, value)| value.is_object())
                .collect())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// Best-effort load: malformed or unreadable files read as no records.
pub fn load_usage(profile: &Path) -> Map<String, Value> {
    load_usage_strict(profile).unwrap_or_default()
}

pub fn save_usage(profile: &Path, data: &Map<String, Value>) -> bool {
    let path = usage_path(profile);
    let Some(parent) = path.parent() else {
        return false;
    };
    if fs::create_dir_all(parent).is_err() {
        return false;
    }
    let mut sorted: BTreeMap<&String, &Value> = BTreeMap::new();
    for (key, value) in data {
        sorted.insert(key, value);
    }
    let rendered = match serde_json::to_string_pretty(&sorted) {
        Ok(text) => text,
        Err(_) => return false,
    };
    let Ok(mut temp) = tempfile::NamedTempFile::new_in(parent) else {
        return false;
    };
    if temp
        .write_all(rendered.as_bytes())
        .and_then(|()| temp.write_all(b"\n"))
        .is_err()
    {
        return false;
    }
    temp.persist(&path).is_ok()
}

fn update_usage<F, T>(profile: &Path, mutate: F) -> Option<T>
where
    F: FnOnce(&mut Map<String, Value>) -> (T, bool),
{
    let _process = process_lock();
    let skills = skills_dir(profile);
    if fs::create_dir_all(&skills).is_err() {
        return None;
    }
    let lock_path = skills.join(".usage.json.lock");
    let _file_lock = FileLock::acquire(&lock_path).ok()?;
    let mut data = load_usage_strict(profile).ok()?;
    let (result, dirty) = mutate(&mut data);
    if dirty && !save_usage(profile, &data) {
        return None;
    }
    Some(result)
}

fn mutate_record<F>(profile: &Path, name: &str, mutate: F) -> bool
where
    F: FnOnce(&mut Map<String, Value>),
{
    if name.is_empty() {
        return false;
    }
    update_usage(profile, |data| {
        let entry = data
            .entry(name.to_owned())
            .or_insert_with(|| Value::Object(empty_record()));
        let mut record = backfilled(Some(entry));
        mutate(&mut record);
        *entry = Value::Object(record);
        ((), true)
    })
    .is_some()
}

/// Backfilled record for `name`; fresh defaults when absent.
pub fn get_record(profile: &Path, name: &str) -> Map<String, Value> {
    backfilled(load_usage(profile).get(name))
}

pub fn set_locked(profile: &Path, name: &str, locked: bool) -> bool {
    mutate_record(profile, name, |record| {
        record.insert("locked".into(), json!(locked));
    })
}

/// Strict lock lookup: a corrupt or unreadable sidecar errors instead of reading as unlocked.
pub fn is_locked(profile: &Path, name: &str) -> Result<bool, String> {
    let data = load_usage_strict(profile)?;
    Ok(data
        .get(name)
        .and_then(Value::as_object)
        .is_some_and(|record| truthy(record.get("locked"))))
}

pub fn locked_skill_names(profile: &Path, strict: bool) -> Result<Vec<String>, String> {
    let data = if strict {
        load_usage_strict(profile)?
    } else {
        load_usage(profile)
    };
    let mut names: Vec<String> = data
        .iter()
        .filter_map(|(name, value)| {
            value
                .as_object()
                .filter(|record| truthy(record.get("locked")))
                .map(|_| name.clone())
        })
        .collect();
    names.sort();
    Ok(names)
}

// ── Skill discovery / provenance ────────────────────────────────────────────────────────────

/// Skill name from a SKILL.md frontmatter, falling back to *fallback* (upstream `read_skill_name`).
pub fn read_skill_name(skill_md: &Path, fallback: &str) -> String {
    read_frontmatter_name(skill_md).unwrap_or_else(|| fallback.to_owned())
}

fn read_frontmatter_name(skill_md: &Path) -> Option<String> {
    let bytes = fs::read(skill_md).ok()?;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.lines();
    let first = lines.next()?.trim();
    if first != "---" {
        return None;
    }
    for line in lines {
        let line = line.trim();
        if line == "---" {
            break;
        }
        if let Some(rest) = line.strip_prefix("name:") {
            let value = rest.trim().trim_matches(['\'', '"']);
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn walk_skill_dirs(root: &Path) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    if !root.is_dir() {
        return found;
    }
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 8 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        let skill_md = dir.join("SKILL.md");
        if let Ok(metadata) = fs::symlink_metadata(&skill_md)
            && metadata.is_file()
            && !metadata.is_symlink()
        {
            let fallback = dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("")
                .to_owned();
            let name = read_frontmatter_name(&skill_md).unwrap_or_else(|| fallback.clone());
            found.push((name, dir));
            continue;
        }
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if EXCLUDED_DIRS.contains(&name.as_str()) || name.starts_with('.') {
                continue;
            }
            let Ok(metadata) = entry.file_type() else {
                continue;
            };
            if metadata.is_dir() && !metadata.is_symlink() {
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    found
}

fn read_lines(path: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    text.trim_start_matches('\u{feff}')
        .lines()
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

pub fn bundled_names(profile: &Path) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = read_lines(&skills_dir(profile).join(".bundled_manifest"))
        .into_iter()
        .filter_map(|line| {
            let name = line.split(':').next().unwrap_or("").trim().to_owned();
            (!name.is_empty()).then_some(name)
        })
        .collect();
    for name in read_lines(&suppressed_path(profile)) {
        if !name.starts_with('#') {
            names.insert(name);
        }
    }
    names
}

pub fn hub_installed_names(profile: &Path) -> BTreeSet<String> {
    let skills = skills_dir(profile);
    let lock_path = skills.join(".hub").join("lock.json");
    let Ok(text) = fs::read_to_string(&lock_path) else {
        return BTreeSet::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return BTreeSet::new();
    };
    let Some(installed) = parsed.get("installed").and_then(Value::as_object) else {
        return BTreeSet::new();
    };
    let mut names: BTreeSet<String> = installed.keys().cloned().collect();
    for entry in installed.values() {
        let Some(install_path) = entry.get("install_path").and_then(Value::as_str) else {
            continue;
        };
        let resolved = skills.join(install_path);
        if resolved.join("SKILL.md").is_file()
            && let Some(name) = read_frontmatter_name(&resolved.join("SKILL.md"))
        {
            names.insert(name);
        }
    }
    names
}

pub fn is_bundled(profile: &Path, name: &str) -> bool {
    bundled_names(profile).contains(name)
}

pub fn is_hub_installed(profile: &Path, name: &str) -> bool {
    hub_installed_names(profile).contains(name)
}

pub fn is_protected_builtin(_name: &str) -> bool {
    false
}

pub fn prune_builtins_enabled(profile: &Path) -> bool {
    let config = hermes_config::skills::read_skills_config(profile);
    hermes_config::skills::prune_builtins(&config)
}

fn local_dirs(profile: &Path) -> Vec<PathBuf> {
    let config = hermes_config::skills::read_skills_config(profile);
    let mut roots = vec![skills_dir(profile)];
    if let Some(create) = hermes_config::skills::create_dir(profile, &config) {
        roots.push(create);
    }
    roots
}

fn external_dirs(profile: &Path) -> Vec<PathBuf> {
    let config = hermes_config::skills::read_skills_config(profile);
    let mut dirs = hermes_config::skills::external_dirs(profile, &config);
    for dir in hermes_config::skills::project_skill_dirs(profile, &config) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Find a local (profile skills or create_dir) skill directory by frontmatter/display name.
pub fn find_local_skill_dir(profile: &Path, name: &str) -> Option<PathBuf> {
    for root in local_dirs(profile) {
        let found = walk_skill_dirs(&root);
        for (display, dir) in found {
            let rel = dir
                .strip_prefix(&root)
                .unwrap_or(&dir)
                .to_string_lossy()
                .replace('\\', "/");
            let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if display == name || rel == name || dir_name == name {
                return Some(dir);
            }
        }
    }
    None
}

pub fn find_external_skill_dir(profile: &Path, name: &str) -> Option<PathBuf> {
    for root in external_dirs(profile) {
        let found = walk_skill_dirs(&root);
        for (display, dir) in found {
            let rel = dir
                .strip_prefix(&root)
                .unwrap_or(&dir)
                .to_string_lossy()
                .replace('\\', "/");
            let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if display == name || rel == name || dir_name == name {
                return Some(dir);
            }
        }
    }
    None
}

fn is_external_path(profile: &Path, path: &Path) -> bool {
    let Ok(path) = fs::canonicalize(path) else {
        return false;
    };
    external_dirs(profile).iter().any(|root| {
        fs::canonicalize(root)
            .map(|root| path.starts_with(root))
            .unwrap_or(false)
    })
}

pub fn is_agent_created(profile: &Path, name: &str) -> bool {
    !(is_bundled(profile, name) || is_hub_installed(profile, name))
        && (find_local_skill_dir(profile, name).is_some()
            || find_external_skill_dir(profile, name).is_none())
}

pub fn is_curation_eligible(profile: &Path, name: &str) -> bool {
    if is_protected_builtin(name) || is_hub_installed(profile, name) {
        return false;
    }
    let local = find_local_skill_dir(profile, name);
    if let Some(path) = &local
        && is_external_path(profile, path)
    {
        return false;
    }
    if is_bundled(profile, name) {
        return prune_builtins_enabled(profile);
    }
    if let Some(path) = &local {
        return !is_external_path(profile, path);
    }
    find_external_skill_dir(profile, name).is_none()
}

pub fn is_curator_managed(profile: &Path, name: &str) -> bool {
    load_usage(profile).get(name).is_some_and(|record| {
        record.as_object().is_some_and(|record| {
            record.get("created_by").and_then(Value::as_str) == Some("agent")
                || record.get("agent_created").and_then(Value::as_bool) == Some(true)
        })
    })
}

pub fn provenance(profile: &Path, name: &str) -> &'static str {
    if is_hub_installed(profile, name) {
        "hub"
    } else if is_bundled(profile, name) {
        "bundled"
    } else if find_local_skill_dir(profile, name).is_none()
        && find_external_skill_dir(profile, name).is_some()
    {
        "external"
    } else {
        "agent"
    }
}

// ── Lifecycle observer seam (`on_skill_lifecycle`) ──────────────────────────────────────────

/// Facts emitted after an authoritative skill-usage state change (observer-only, like
/// upstream `tools/skill_usage.py::_emit_skill_lifecycle`).
#[derive(Clone, Debug, PartialEq)]
pub struct SkillLifecycleEvent {
    pub action: String,
    pub skill_name: String,
    pub provenance: String,
    pub task_id: String,
    pub session_id: String,
    pub use_count: Option<i64>,
    pub reused: Option<bool>,
    pub reuse_after_patch: Option<bool>,
}

impl SkillLifecycleEvent {
    pub fn to_json(&self) -> Value {
        json!({
            "action": self.action,
            "skill_name": self.skill_name,
            "provenance": self.provenance,
            "task_id": self.task_id,
            "session_id": self.session_id,
            "use_count": self.use_count,
            "reused": self.reused,
            "reuse_after_patch": self.reuse_after_patch,
        })
    }
}

pub type LifecycleObserver = Arc<dyn Fn(&SkillLifecycleEvent) + Send + Sync>;

struct ObserverRegistry {
    next_id: u64,
    observers: Vec<(u64, LifecycleObserver)>,
}

fn observer_registry() -> &'static Mutex<ObserverRegistry> {
    static REGISTRY: OnceLock<Mutex<ObserverRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        Mutex::new(ObserverRegistry {
            next_id: 1,
            observers: Vec::new(),
        })
    })
}

/// RAII subscription to lifecycle events; dropping it unsubscribes.
#[must_use = "dropping the subscription unsubscribes the observer"]
pub struct LifecycleSubscription {
    id: u64,
}

impl Drop for LifecycleSubscription {
    fn drop(&mut self) {
        if let Ok(mut registry) = observer_registry().lock() {
            registry.observers.retain(|(id, _)| *id != self.id);
        }
    }
}

pub fn subscribe_lifecycle(observer: LifecycleObserver) -> LifecycleSubscription {
    let mut registry = observer_registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let id = registry.next_id;
    registry.next_id += 1;
    registry.observers.push((id, observer));
    LifecycleSubscription { id }
}

pub fn telemetry_provenance(
    profile: &Path,
    name: &str,
    record: Option<&Map<String, Value>>,
) -> &'static str {
    if is_hub_installed(profile, name) || is_bundled(profile, name) || name.contains(':') {
        return "installed";
    }
    if let Some(created_by) = record
        .and_then(|record| record.get("created_by"))
        .and_then(Value::as_str)
    {
        match created_by {
            "installed" => return "installed",
            "agent" => return "agent_created",
            _ => {}
        }
    }
    if find_external_skill_dir(profile, name).is_some() {
        return "external";
    }
    if find_local_skill_dir(profile, name).is_some() || record.is_some() {
        return "local";
    }
    "unknown"
}

pub fn emit_skill_lifecycle(
    profile: &Path,
    name: &str,
    action: &str,
    record: Option<&Map<String, Value>>,
    task_id: Option<&str>,
    session_id: Option<&str>,
) {
    let event = SkillLifecycleEvent {
        action: action.to_owned(),
        skill_name: name.to_owned(),
        provenance: telemetry_provenance(profile, name, record).to_owned(),
        task_id: task_id.unwrap_or("").to_owned(),
        session_id: session_id.unwrap_or("").to_owned(),
        use_count: record
            .and_then(|record| record.get("use_count"))
            .and_then(Value::as_i64),
        reused: record
            .and_then(|record| record.get("reused"))
            .and_then(Value::as_bool),
        reuse_after_patch: record
            .and_then(|record| record.get("reuse_after_patch"))
            .and_then(Value::as_bool),
    };
    let observers: Vec<LifecycleObserver> = observer_registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .observers
        .iter()
        .map(|(_, observer)| Arc::clone(observer))
        .collect();
    for observer in observers {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observer(&event)));
    }
}

// ── Counters and provenance writes ──────────────────────────────────────────────────────────

fn bump(record: &mut Map<String, Value>, count_key: &str, ts_key: &str) {
    let next = non_negative_int(record.get(count_key)) + 1;
    record.insert(count_key.into(), json!(next));
    record.insert(ts_key.into(), Value::String(now_iso()));
}

pub fn bump_view(profile: &Path, name: &str) {
    mutate_record(profile, name, |record| {
        bump(record, "view_count", "last_viewed_at");
    });
}

pub fn bump_use(profile: &Path, name: &str) {
    bump_use_with_context(profile, name, None, None);
}

/// `bump_use` with correlation ids; emits `loaded` lifecycle facts after the write commits.
pub fn bump_use_with_context(
    profile: &Path,
    name: &str,
    task_id: Option<&str>,
    session_id: Option<&str>,
) {
    if name.is_empty() {
        return;
    }
    let facts = update_usage(profile, |data| {
        let entry = data
            .entry(name.to_owned())
            .or_insert_with(|| Value::Object(empty_record()));
        let mut record = backfilled(Some(entry));
        let uses = non_negative_int(record.get("use_count"));
        let generation = non_negative_int(record.get("patch_generation"));
        let last_reused =
            non_negative_int(record.get("last_reused_patch_generation")).min(generation);
        let reused = uses > 0;
        let reuse_after_patch = uses > 0 && generation > last_reused;
        record.insert("use_count".into(), json!(uses + 1));
        record.insert("last_used_at".into(), Value::String(now_iso()));
        record.insert("patch_generation".into(), json!(generation));
        record.insert(
            "last_reused_patch_generation".into(),
            json!(if reuse_after_patch {
                generation
            } else {
                last_reused
            }),
        );
        let mut facts = Map::new();
        facts.insert(
            "created_by".into(),
            record.get("created_by").cloned().unwrap_or(Value::Null),
        );
        facts.insert("use_count".into(), json!(uses + 1));
        facts.insert("reused".into(), json!(reused));
        facts.insert("reuse_after_patch".into(), json!(reuse_after_patch));
        *entry = Value::Object(record);
        (Some(facts), true)
    });
    if let Some(Some(facts)) = facts {
        emit_skill_lifecycle(profile, name, "loaded", Some(&facts), task_id, session_id);
    }
}

pub fn bump_patch(profile: &Path, name: &str) {
    bump_patch_with_action(profile, name, "patch", None, None);
}

/// `bump_patch` with the skill_manage action name; emits `patched` for `patch` and `edited`
/// for the other mutating actions.
pub fn bump_patch_with_action(
    profile: &Path,
    name: &str,
    action: &str,
    task_id: Option<&str>,
    session_id: Option<&str>,
) {
    if name.is_empty() {
        return;
    }
    let facts = update_usage(profile, |data| {
        let entry = data
            .entry(name.to_owned())
            .or_insert_with(|| Value::Object(empty_record()));
        let mut record = backfilled(Some(entry));
        bump(&mut record, "patch_count", "last_patched_at");
        let generation = non_negative_int(record.get("patch_generation")) + 1;
        record.insert("patch_generation".into(), json!(generation));
        let mut facts = Map::new();
        facts.insert(
            "created_by".into(),
            record.get("created_by").cloned().unwrap_or(Value::Null),
        );
        *entry = Value::Object(record);
        (Some(facts), true)
    });
    if let Some(Some(facts)) = facts {
        emit_skill_lifecycle(
            profile,
            name,
            if action == "patch" {
                "patched"
            } else {
                "edited"
            },
            Some(&facts),
            task_id,
            session_id,
        );
    }
}

pub fn record_created_with_context(
    profile: &Path,
    name: &str,
    agent_created: bool,
    task_id: Option<&str>,
    session_id: Option<&str>,
) {
    if name.is_empty() {
        return;
    }
    let facts = update_usage(profile, |data| {
        let entry = data
            .entry(name.to_owned())
            .or_insert_with(|| Value::Object(empty_record()));
        let mut record = backfilled(Some(entry));
        record.clear();
        record.extend(empty_record());
        record.insert(
            "created_by".into(),
            json!(if agent_created { "agent" } else { "learn" }),
        );
        let mut facts = Map::new();
        facts.insert("created_by".into(), record["created_by"].clone());
        *entry = Value::Object(record);
        (Some(facts), true)
    });
    if let Some(Some(facts)) = facts {
        emit_skill_lifecycle(profile, name, "created", Some(&facts), task_id, session_id);
    }
}

/// Record creation provenance: background review creations get `created_by: "agent"` (the
/// curator-management opt-in); foreground creates get the learning-signal marker `"learn"`.
pub fn record_created(profile: &Path, name: &str, agent_created: bool) {
    record_created_with_context(profile, name, agent_created, None, None);
}

pub fn record_installed(profile: &Path, name: &str) {
    if name.is_empty() {
        return;
    }
    let facts = update_usage(profile, |data| {
        let entry = data
            .entry(name.to_owned())
            .or_insert_with(|| Value::Object(empty_record()));
        let mut record = backfilled(Some(entry));
        record.insert("created_by".into(), json!("installed"));
        record.insert("state".into(), json!(STATE_ACTIVE));
        record.insert("archived_at".into(), Value::Null);
        let mut facts = Map::new();
        facts.insert("created_by".into(), record["created_by"].clone());
        *entry = Value::Object(record);
        (Some(facts), true)
    });
    if let Some(Some(facts)) = facts {
        emit_skill_lifecycle(profile, name, "installed", Some(&facts), None, None);
    }
}

pub fn mark_agent_created(profile: &Path, name: &str) -> bool {
    mutate_record(profile, name, |record| {
        record.insert("created_by".into(), json!("agent"));
    })
}

pub fn adopt_skill(profile: &Path, name: &str) -> (bool, String) {
    if name.is_empty() {
        return (false, "no skill name given".to_owned());
    }
    if is_protected_builtin(name) {
        return (
            false,
            format!("'{name}' is a protected built-in; the curator never manages it"),
        );
    }
    if is_hub_installed(profile, name) {
        return (
            false,
            format!("'{name}' is hub-installed; its upstream owns it"),
        );
    }
    if is_bundled(profile, name) {
        return (
            false,
            format!(
                "'{name}' is a bundled built-in — it is governed by curator.prune_builtins, not by adoption"
            ),
        );
    }
    let skill_dir = find_local_skill_dir(profile, name);
    if skill_dir.is_none() {
        if find_external_skill_dir(profile, name).is_some() {
            return (
                false,
                format!("'{name}' lives in skills.external_dirs and is read-only to the curator"),
            );
        }
        return (false, format!("skill '{name}' not found"));
    }
    if let Some(dir) = skill_dir
        && is_external_path(profile, &dir)
    {
        return (
            false,
            format!(
                "skill '{name}' lives in skills.external_dirs; external skills are read-only to the curator"
            ),
        );
    }
    if is_curator_managed(profile, name) {
        return (true, format!("'{name}' is already curator-managed"));
    }
    if mark_agent_created(profile, name) && is_curator_managed(profile, name) {
        (true, format!("adopted '{name}' into curator management"))
    } else {
        (false, format!("could not mark '{name}' as curator-managed"))
    }
}

pub fn set_pinned(profile: &Path, name: &str, pinned: bool) -> bool {
    if !is_curation_eligible(profile, name) {
        return false;
    }
    mutate_record(profile, name, |record| {
        record.insert("pinned".into(), json!(pinned));
    })
}

pub fn set_state(profile: &Path, name: &str, state: &str) -> bool {
    if !VALID_STATES.contains(&state) || !is_curation_eligible(profile, name) {
        return false;
    }
    if name.is_empty() {
        return false;
    }
    let facts = update_usage(profile, |data| {
        let entry = data
            .entry(name.to_owned())
            .or_insert_with(|| Value::Object(empty_record()));
        let mut record = backfilled(Some(entry));
        let previous = record
            .get("state")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let changed = previous.as_deref() != Some(state);
        if changed {
            record.insert("state".into(), json!(state));
            if state != STATE_STALE {
                record.insert(
                    "archived_at".into(),
                    if state == STATE_ARCHIVED {
                        Value::String(now_iso())
                    } else {
                        Value::Null
                    },
                );
            }
        }
        let mut facts = Map::new();
        facts.insert("changed".into(), json!(changed));
        facts.insert(
            "created_by".into(),
            record.get("created_by").cloned().unwrap_or(Value::Null),
        );
        facts.insert(
            "previous_state".into(),
            previous.map_or(Value::Null, Value::String),
        );
        *entry = Value::Object(record);
        (facts, changed)
    });
    let facts = facts.unwrap_or_else(|| {
        let mut map = Map::new();
        map.insert("changed".into(), json!(false));
        map
    });
    if facts.get("changed").and_then(Value::as_bool) == Some(true) {
        let restored = state == STATE_ACTIVE
            && facts.get("previous_state").and_then(Value::as_str) == Some(STATE_ARCHIVED);
        let action = if restored {
            Some("restored")
        } else {
            match state {
                STATE_ARCHIVED => Some("archived"),
                STATE_STALE => Some("stale"),
                _ => None,
            }
        };
        if let Some(action) = action {
            emit_skill_lifecycle(profile, name, action, Some(&facts), None, None);
        }
    }
    facts.get("changed").and_then(Value::as_bool) == Some(true)
}

/// Seed a baseline record for a curation-eligible skill so its inactivity clock starts at first
/// sight rather than epoch (`seed_record_if_missing`).
pub fn seed_record_if_missing(profile: &Path, skill_name: &str) -> bool {
    if skill_name.is_empty() || !is_curation_eligible(profile, skill_name) {
        return false;
    }
    update_usage(profile, |data| {
        if data.contains_key(skill_name) {
            return (false, false);
        }
        let mut record = empty_record();
        record.insert("first_seen_at".into(), Value::String(now_iso()));
        data.insert(skill_name.to_owned(), Value::Object(record));
        (true, true)
    })
    .unwrap_or(false)
}

/// Re-anchor a never-used bundled skill's clock to now once (`reanchor_clock`).
pub fn reanchor_clock(profile: &Path, skill_name: &str) -> bool {
    if skill_name.is_empty() {
        return false;
    }
    mutate_record_leaving_unchanged(profile, skill_name, |record| {
        let now = now_iso();
        record.insert("created_at".into(), Value::String(now.clone()));
        record.insert("first_seen_at".into(), Value::String(now));
        if record.get("state").and_then(Value::as_str) == Some(STATE_STALE) {
            record.insert("state".into(), json!(STATE_ACTIVE));
        }
    })
}

/// Like `mutate_record` but keeps writes idempotent for fixture seeding helpers.
fn mutate_record_leaving_unchanged<F>(profile: &Path, name: &str, mutate: F) -> bool
where
    F: FnOnce(&mut Map<String, Value>),
{
    if name.is_empty() {
        return false;
    }
    update_usage(profile, |data| {
        let entry = data
            .entry(name.to_owned())
            .or_insert_with(|| Value::Object(empty_record()));
        let mut record = backfilled(Some(entry));
        mutate(&mut record);
        *entry = Value::Object(record);
        ((), true)
    })
    .is_some()
}

pub fn forget(profile: &Path, name: &str) {
    if name.is_empty() {
        return;
    }
    let _ = update_usage(profile, |data| ((), data.remove(name).is_some()));
}

fn toggle_suppressed(profile: &Path, name: &str, add: bool) {
    let path = suppressed_path(profile);
    let mut names: BTreeSet<String> = read_lines(&path)
        .into_iter()
        .filter(|line| !line.starts_with('#'))
        .collect();
    if name.is_empty() || (names.contains(name) == add) {
        return;
    }
    if add {
        names.insert(name.to_owned());
    } else {
        names.remove(name);
    }
    if fs::create_dir_all(skills_dir(profile)).is_err() {
        return;
    }
    let mut text = names.into_iter().collect::<Vec<_>>().join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    let _ = fs::write(path, text);
}

// ── Archive / restore ───────────────────────────────────────────────────────────────────────

pub fn list_archived_skill_names(profile: &Path) -> Vec<String> {
    let root = archive_dir(profile);
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn relocate(
    profile: &Path,
    src: &Path,
    dest: &Path,
    skill_name: &str,
    action: &str,
) -> (bool, String) {
    let before = crate::skill_ledger::capture_before(
        profile,
        Some(src),
        action == "archive",
        Some(skill_name),
    );
    if let Some(parent) = dest.parent()
        && let Err(error) = fs::create_dir_all(parent)
    {
        return (false, format!("failed to {action}: {error}"));
    }
    if let Err(error) = fs::rename(src, dest) {
        // Cross-device move fallback: copy recursively then remove.
        if let Err(copy_error) = copy_dir_all(src, dest) {
            return (
                false,
                format!("failed to {action}: {error}; copy fallback failed: {copy_error}"),
            );
        }
        let _ = fs::remove_dir_all(src);
    }
    if action == "archive" {
        let _ =
            fs::File::open(dest).and_then(|file| file.set_modified(std::time::SystemTime::now()));
    }
    if action == "restore" || is_bundled(profile, skill_name) {
        toggle_suppressed(profile, skill_name, action == "archive");
    }
    set_state(
        profile,
        skill_name,
        if action == "archive" {
            STATE_ARCHIVED
        } else {
            STATE_ACTIVE
        },
    );
    let _ = crate::skill_ledger::record_mutation(
        profile,
        action,
        skill_name,
        before.unwrap_or_default(),
        Some(dest),
        None,
    );
    (
        true,
        format!(
            "{action}d to {}",
            dest.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        ),
    )
}

fn copy_dir_all(src: &Path, dest: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let target = dest.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&path, &target)?;
        } else if entry.file_type()?.is_file() {
            fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

/// Move a curation-eligible local skill into `skills/.archive/` (flat layout). Refuses hub,
/// bundled (unless `curator.prune_builtins`), external, pinned/locked and protected skills.
pub fn archive_skill(profile: &Path, skill_name: &str) -> (bool, String) {
    let skill_dir = find_local_skill_dir(profile, skill_name);
    if skill_dir.is_none() && find_external_skill_dir(profile, skill_name).is_some() {
        return (
            false,
            format!(
                "skill '{skill_name}' lives in skills.external_dirs; external skills are read-only to the curator"
            ),
        );
    }
    if !is_curation_eligible(profile, skill_name) {
        if is_protected_builtin(skill_name) {
            return (
                false,
                format!(
                    "skill '{skill_name}' is a protected built-in; it backs load-bearing UX and is never archived or consolidated"
                ),
            );
        }
        if is_hub_installed(profile, skill_name) {
            return (
                false,
                format!("skill '{skill_name}' is hub-installed; never archive"),
            );
        }
        return (
            false,
            format!(
                "skill '{skill_name}' is a bundled built-in; enable curator.prune_builtins to allow pruning it"
            ),
        );
    }
    let Some(skill_dir) = skill_dir else {
        return (false, format!("skill '{skill_name}' not found"));
    };
    if is_external_path(profile, &skill_dir) {
        return (
            false,
            format!(
                "skill '{skill_name}' lives in skills.external_dirs; external skills are read-only to the curator"
            ),
        );
    }
    if truthy(get_record(profile, skill_name).get("pinned"))
        || skill_dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|dir_name| truthy(get_record(profile, dir_name).get("pinned")))
    {
        return (
            false,
            format!("skill '{skill_name}' is pinned — unpin it first"),
        );
    }
    let root = skills_root_for(profile, &skill_dir);
    let canonical_root = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let canonical_skill = fs::canonicalize(&skill_dir).unwrap_or_else(|_| skill_dir.clone());
    if !canonical_skill.starts_with(&canonical_root) || canonical_skill == canonical_root {
        return (
            false,
            format!("skill '{skill_name}' is outside the profile skills root"),
        );
    }
    let mut dest = archive_dir(profile).join(skill_name);
    if dest.exists() {
        let stamp = Utc::now().format("%Y%m%d%H%M%S");
        let collision_base = skill_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(skill_name);
        dest = archive_dir(profile).join(format!("{collision_base}-{stamp}"));
    }
    relocate(profile, &skill_dir, &dest, skill_name, "archive")
}

fn skills_root_for(profile: &Path, skill_dir: &Path) -> PathBuf {
    if skill_dir.starts_with(skills_dir(profile)) {
        skills_dir(profile)
    } else {
        let config = hermes_config::skills::read_skills_config(profile);
        hermes_config::skills::create_dir(profile, &config).unwrap_or_else(|| skills_dir(profile))
    }
}

pub fn restore_skill(profile: &Path, skill_name: &str) -> (bool, String) {
    if is_hub_installed(profile, skill_name) {
        return (
            false,
            format!(
                "skill '{skill_name}' is now hub-installed; restore would shadow the upstream version"
            ),
        );
    }
    if is_bundled(profile, skill_name) && !prune_builtins_enabled(profile) {
        return (
            false,
            format!(
                "skill '{skill_name}' is now bundled; restore would shadow the upstream version"
            ),
        );
    }
    let archive_root = archive_dir(profile);
    if !archive_root.exists() {
        return (false, "no archive directory".to_owned());
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(archive_root.clone(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 4 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                dirs.push(path.clone());
                stack.push((path, depth + 1));
            }
        }
    }
    dirs.sort();
    let prefix = format!("{skill_name}-");
    let mut candidates: Vec<PathBuf> = dirs
        .iter()
        .filter(|path| path.file_name().and_then(|n| n.to_str()) == Some(skill_name))
        .cloned()
        .collect();
    if candidates.is_empty() {
        candidates = dirs
            .iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| {
                        name.starts_with(&prefix)
                            && name.len() == prefix.len() + 14
                            && name[prefix.len()..].chars().all(|ch| ch.is_ascii_digit())
                    })
            })
            .cloned()
            .collect();
        candidates.sort();
        candidates.reverse();
    }
    if candidates.is_empty() {
        candidates = dirs
            .iter()
            .filter(|path| {
                read_frontmatter_name(&path.join("SKILL.md")).as_deref() == Some(skill_name)
            })
            .cloned()
            .collect();
    }
    let Some(source) = candidates.into_iter().next() else {
        return (false, format!("skill '{skill_name}' not found in archive"));
    };
    let dest = skills_dir(profile).join(skill_name);
    if dest.exists() {
        return (
            false,
            format!("destination already exists: {}", dest.display()),
        );
    }
    relocate(profile, &source, &dest, skill_name, "restore")
}

// ── Reports ─────────────────────────────────────────────────────────────────────────────────

fn report_row(profile: &Path, name: &str, raw: Option<&Value>) -> Map<String, Value> {
    let mut row = backfilled(raw);
    row.insert("name".into(), json!(name));
    row.insert(
        "last_activity_at".into(),
        latest_activity_at(&row)
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    row.insert("activity_count".into(), json!(activity_count(&row)));
    row.insert("provenance".into(), json!(provenance(profile, name)));
    row
}

fn local_skill_names(profile: &Path) -> Vec<String> {
    let mut names = BTreeSet::new();
    for root in local_dirs(profile) {
        for (name, _) in walk_skill_dirs(&root) {
            names.insert(name);
        }
    }
    names.into_iter().collect()
}

pub fn list_managed_skill_names(profile: &Path) -> Vec<String> {
    let usage = load_usage(profile);
    let prune = prune_builtins_enabled(profile);
    local_skill_names(profile)
        .into_iter()
        .filter(|name| {
            if is_hub_installed(profile, name) || is_protected_builtin(name) {
                return false;
            }
            if is_bundled(profile, name) {
                return prune;
            }
            usage
                .get(name)
                .and_then(Value::as_object)
                .is_some_and(|record| {
                    record.get("created_by").and_then(Value::as_str) == Some("agent")
                        || record.get("agent_created").and_then(Value::as_bool) == Some(true)
                })
        })
        .collect()
}

pub fn list_unmanaged_skill_names(profile: &Path) -> Vec<String> {
    let usage = load_usage(profile);
    local_skill_names(profile)
        .into_iter()
        .filter(|name| {
            if is_hub_installed(profile, name)
                || is_bundled(profile, name)
                || !is_curation_eligible(profile, name)
            {
                return false;
            }
            !usage
                .get(name)
                .and_then(Value::as_object)
                .is_some_and(|record| {
                    record.get("created_by").and_then(Value::as_str) == Some("agent")
                        || record.get("agent_created").and_then(Value::as_bool) == Some(true)
                })
        })
        .collect()
}

pub fn unmanaged_report(profile: &Path) -> Vec<Map<String, Value>> {
    let usage = load_usage(profile);
    list_unmanaged_skill_names(profile)
        .into_iter()
        .map(|name| {
            let mut row = report_row(profile, &name, usage.get(&name));
            row.insert(
                "has_provenance_key".into(),
                json!(
                    usage
                        .get(&name)
                        .and_then(Value::as_object)
                        .is_some_and(|record| record.contains_key("created_by"))
                ),
            );
            row.insert("has_record".into(), json!(usage.contains_key(&name)));
            row
        })
        .collect()
}

pub fn curated_report(profile: &Path) -> Vec<Map<String, Value>> {
    let usage = load_usage(profile);
    let mut names: BTreeSet<String> = list_managed_skill_names(profile).into_iter().collect();
    for (name, value) in &usage {
        if value
            .as_object()
            .is_some_and(|record| truthy(record.get("pinned")))
            && is_curation_eligible(profile, name)
            && find_local_skill_dir(profile, name).is_some()
        {
            names.insert(name.clone());
        }
    }
    names
        .into_iter()
        .map(|name| {
            let mut row = report_row(profile, &name, usage.get(&name));
            row.insert("_persisted".into(), json!(usage.contains_key(&name)));
            row
        })
        .collect()
}

pub fn usage_report(profile: &Path) -> Vec<Map<String, Value>> {
    usage_report_with_plugin_skills(profile, &[])
}

/// Usage rows for every skill on disk plus plugin-provided skills (qualified names in
/// `plugin_skills`, which live outside the skills directory and report provenance `plugin`).
pub fn usage_report_with_plugin_skills(
    profile: &Path,
    plugin_skills: &[String],
) -> Vec<Map<String, Value>> {
    let usage = load_usage(profile);
    let mut names: BTreeSet<String> = local_skill_names(profile).into_iter().collect();
    for root in external_dirs(profile) {
        for (name, _) in walk_skill_dirs(&root) {
            names.insert(name);
        }
    }
    let mut rows: Vec<Map<String, Value>> = names
        .into_iter()
        .map(|name| {
            let mut row = report_row(profile, &name, usage.get(&name));
            row.insert("_persisted".into(), json!(usage.contains_key(&name)));
            row
        })
        .collect();
    for name in plugin_skills {
        if rows
            .iter()
            .any(|row| row.get("name").and_then(Value::as_str) == Some(name.as_str()))
        {
            continue;
        }
        let mut row = report_row(profile, name, usage.get(name));
        row.insert("provenance".into(), json!("plugin"));
        row.insert("_persisted".into(), json!(usage.contains_key(name)));
        rows.push(row);
    }
    rows.sort_by_key(|row| {
        row.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    });
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_skill(profile: &Path, name: &str) {
        let dir = skills_dir(profile).join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Demo.\n---\n# {name}\nBody\n"),
        )
        .unwrap();
    }

    #[test]
    fn sidecar_round_trip_defaults_and_corrupt_handling() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        let record = get_record(profile, "none");
        assert_eq!(record["use_count"], 0);
        assert_eq!(record["state"], "active");
        assert_eq!(record["pinned"], false);
        assert_eq!(record["locked"], false);
        bump_view(profile, "demo");
        bump_view(profile, "demo");
        assert_eq!(get_record(profile, "demo")["view_count"], 2);
        assert!(get_record(profile, "demo")["last_viewed_at"].is_string());
        fs::write(usage_path(profile), "{ not json }").unwrap();
        assert!(load_usage(profile).is_empty());
        assert!(load_usage_strict(profile).is_err());
        // Telemetry never overwrites a damaged sidecar.
        bump_view(profile, "demo");
        assert_eq!(
            fs::read_to_string(usage_path(profile)).unwrap(),
            "{ not json }"
        );
    }

    #[test]
    fn create_provenance_usage_and_patch_reuse_generation() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        record_created(profile, "private-skill", true);
        bump_use(profile, "private-skill");
        bump_patch(profile, "private-skill");
        bump_use(profile, "private-skill");
        let record = get_record(profile, "private-skill");
        assert_eq!(record["created_by"], "agent");
        assert_eq!(record["use_count"], 2);
        assert_eq!(record["patch_count"], 1);
        assert_eq!(record["patch_generation"], 1);
        assert_eq!(record["last_reused_patch_generation"], 1);
        record_created(profile, "learned", false);
        assert_eq!(get_record(profile, "learned")["created_by"], "learn");
        forget(profile, "learned");
        assert!(!load_usage(profile).contains_key("learned"));
    }

    #[test]
    fn locks_are_strict_and_preserve_records() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        assert!(set_locked(profile, "locked", true));
        assert_eq!(is_locked(profile, "locked"), Ok(true));
        assert_eq!(locked_skill_names(profile, true).unwrap(), ["locked"]);
        assert_eq!(get_record(profile, "locked")["pinned"], false);
        // Repairs restore per-skill guard.
        assert!(set_locked(profile, "locked", false));
        assert_eq!(is_locked(profile, "locked"), Ok(false));
        fs::write(usage_path(profile), "[]").unwrap();
        assert!(is_locked(profile, "locked").is_err());
        assert!(!set_locked(profile, "x", true));
        assert_eq!(fs::read_to_string(usage_path(profile)).unwrap(), "[]");
    }

    #[test]
    fn provenance_distinguishes_local_external_hub_and_bundled() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        seed_skill(profile, "local");
        assert_eq!(provenance(profile, "local"), "agent");
        assert!(is_curation_eligible(profile, "local"));
        let external = dir.path().join("vault");
        let ext_skill = external.join("ext-skill");
        fs::create_dir_all(&ext_skill).unwrap();
        fs::write(
            ext_skill.join("SKILL.md"),
            "---\nname: ext-skill\ndescription: x\n---\nBody\n",
        )
        .unwrap();
        fs::write(
            profile.join("config.yaml"),
            format!("skills:\n  external_dirs:\n    - {}\n", external.display()),
        )
        .unwrap();
        assert_eq!(provenance(profile, "ext-skill"), "external");
        assert!(!is_curation_eligible(profile, "ext-skill"));
        assert!(!is_agent_created(profile, "ext-skill"));
        fs::write(skills_dir(profile).join(".bundled_manifest"), "local:abc\n").unwrap();
        assert_eq!(provenance(profile, "local"), "bundled");
        assert!(!is_curation_eligible(profile, "local"));
        fs::create_dir_all(skills_dir(profile).join(".hub")).unwrap();
        fs::write(
            skills_dir(profile).join(".hub/lock.json"),
            r#"{"installed": {"hub-skill": {"install_path": "hub-skill"}}}"#,
        )
        .unwrap();
        seed_skill(profile, "hub-skill");
        assert_eq!(provenance(profile, "hub-skill"), "hub");
        assert!(!is_agent_created(profile, "hub-skill"));
    }

    #[test]
    fn adopt_and_unmanaged_report_track_opt_in_marker() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        seed_skill(profile, "legacy");
        seed_skill(profile, "managed");
        mark_agent_created(profile, "managed");
        assert_eq!(list_unmanaged_skill_names(profile), ["legacy"]);
        let report = unmanaged_report(profile);
        assert_eq!(report.len(), 1);
        assert_eq!(report[0]["name"], "legacy");
        assert!(adopt_skill(profile, "legacy").0);
        assert!(is_curator_managed(profile, "legacy"));
        assert!(list_unmanaged_skill_names(profile).is_empty());
        assert_eq!(list_managed_skill_names(profile).len(), 2);
        let curated = curated_report(profile);
        assert!(curated.iter().any(|row| row["name"] == "managed"));
    }

    #[test]
    fn archive_and_restore_round_trip_and_refuse_external() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        seed_skill(profile, "demo");
        mark_agent_created(profile, "demo");
        let (ok, msg) = archive_skill(profile, "demo");
        assert!(ok, "{msg}");
        assert!(!skills_dir(profile).join("demo").exists());
        assert!(archive_dir(profile).join("demo/SKILL.md").is_file());
        assert_eq!(get_record(profile, "demo")["state"], "archived");
        assert_eq!(list_archived_skill_names(profile), ["demo"]);
        let (ok, msg) = restore_skill(profile, "demo");
        assert!(ok, "{msg}");
        assert!(skills_dir(profile).join("demo/SKILL.md").is_file());
        assert!(!archive_dir(profile).join("demo").exists());
        assert_eq!(get_record(profile, "demo")["state"], "active");
        let (ok, _) = archive_skill(profile, "missing");
        assert!(!ok);
    }

    #[test]
    fn lifecycle_events_cover_use_patch_create_state_and_plugin_usage() {
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        let events: Arc<Mutex<Vec<SkillLifecycleEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let subscription = subscribe_lifecycle(Arc::new(move |event: &SkillLifecycleEvent| {
            sink.lock().unwrap().push(event.clone());
        }));
        const SKILL: &str = "lifecycle-demo";
        const PLUGIN_SKILL: &str = "meshlike:lifecycle-model-3d";
        record_created_with_context(profile, SKILL, true, Some("task-1"), Some("sess-1"));
        bump_use_with_context(profile, SKILL, Some("task-1"), Some("sess-1"));
        bump_use_with_context(profile, SKILL, Some("task-1"), Some("sess-1"));
        bump_patch_with_action(profile, SKILL, "patch", None, None);
        bump_use_with_context(profile, SKILL, None, None);
        let _ = set_state(profile, SKILL, STATE_STALE);
        let _ = set_state(profile, SKILL, STATE_STALE);
        let _ = set_state(profile, SKILL, STATE_ARCHIVED);
        let _ = set_state(profile, SKILL, STATE_ACTIVE);
        record_installed(profile, PLUGIN_SKILL);
        drop(subscription);
        // Delivery after unsubscribe is a no-op.
        bump_view(profile, SKILL);

        let events: Vec<SkillLifecycleEvent> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.skill_name == SKILL || event.skill_name == PLUGIN_SKILL)
            .cloned()
            .collect();
        let actions: Vec<&str> = events.iter().map(|event| event.action.as_str()).collect();
        assert_eq!(
            actions,
            [
                "created",
                "loaded",
                "loaded",
                "patched",
                "loaded",
                "stale",
                "archived",
                "restored",
                "installed"
            ]
        );
        let loaded: Vec<&SkillLifecycleEvent> = events
            .iter()
            .filter(|event| event.action == "loaded")
            .collect();
        assert_eq!(
            loaded.iter().map(|event| event.reused).collect::<Vec<_>>(),
            [Some(false), Some(true), Some(true)]
        );
        assert_eq!(
            loaded
                .iter()
                .map(|event| event.reuse_after_patch)
                .collect::<Vec<_>>(),
            [Some(false), Some(false), Some(true)]
        );
        assert_eq!(loaded[0].task_id, "task-1");
        assert_eq!(loaded[0].session_id, "sess-1");
        assert_eq!(loaded[0].provenance, "agent_created");

        // Plugin-provided skills appear in usage_report with provenance "plugin" and never in
        // curated_report/unmanaged reporting.
        let rows = usage_report_with_plugin_skills(profile, &[PLUGIN_SKILL.to_owned()]);
        let plugin_row = rows
            .iter()
            .find(|row| row.get("name").and_then(Value::as_str) == Some(PLUGIN_SKILL))
            .unwrap();
        assert_eq!(plugin_row["provenance"], "plugin");
        assert_eq!(plugin_row["use_count"], 0);
        assert!(
            curated_report(profile)
                .iter()
                .all(|row| row.get("name").and_then(Value::as_str) != Some(PLUGIN_SKILL))
        );
    }

    #[test]
    fn seed_and_reanchor_anchor_never_used_clocks() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        seed_skill(profile, "fresh");
        assert!(seed_record_if_missing(profile, "fresh"));
        assert!(!seed_record_if_missing(profile, "fresh"));
        assert!(get_record(profile, "fresh")["first_seen_at"].is_string());
        let mut seeded = Map::new();
        seeded.insert(
            "bundled-demo".to_owned(),
            json!({"created_by": "installed", "state": STATE_STALE, "created_at": "2020-01-01T00:00:00+00:00"}),
        );
        save_usage(profile, &seeded);
        assert!(reanchor_clock(profile, "bundled-demo"));
        let record = get_record(profile, "bundled-demo");
        assert_eq!(record["state"], STATE_ACTIVE);
        assert_eq!(record["created_at"], record["first_seen_at"]);
        assert_ne!(record["created_at"], "2020-01-01T00:00:00+00:00");
    }

    #[test]
    fn archive_collision_and_restore_find_nested_legacy_archive_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        // Old nested archive layout under the directory name; restore matches the frontmatter
        // skill name recursively.
        let nested = archive_dir(profile).join("mlops/training/accelerate");
        fs::create_dir_all(&nested).unwrap();
        fs::write(
            nested.join("SKILL.md"),
            "---\nname: huggingface-accelerate\ndescription: Demo.\n---\nBody.\n",
        )
        .unwrap();
        let (ok, message) = restore_skill(profile, "huggingface-accelerate");
        assert!(ok, "{message}");
        assert!(
            skills_dir(profile)
                .join("huggingface-accelerate/SKILL.md")
                .is_file()
        );

        // A second archive collision uses the skill directory name for its timestamped folder.
        seed_skill(profile, "cat-demo");
        mark_agent_created(profile, "cat-demo");
        let first = "cat-demo";
        let (ok, message) = archive_skill(profile, first);
        assert!(ok, "{message}");
        seed_skill(profile, "cat-demo");
        mark_agent_created(profile, "cat-demo");
        let (ok, message) = archive_skill(profile, first);
        assert!(ok, "{message}");
        let archived: Vec<String> = fs::read_dir(archive_dir(profile))
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .filter(|name| name.starts_with("cat-demo"))
            .collect();
        assert_eq!(archived.len(), 2, "{archived:?}");
        assert!(
            archived
                .iter()
                .any(|name| name.starts_with("cat-demo-") && name.len() == "cat-demo-".len() + 14),
            "{archived:?}"
        );

        // A pin recorded under the skill's directory name still blocks archiving.
        seed_skill(profile, "pinned-dir");
        mark_agent_created(profile, "pinned-dir");
        let mut data = load_usage(profile);
        data.insert(
            "pinned-dir".to_owned(),
            json!({"pinned": true, "created_by": "agent"}),
        );
        save_usage(profile, &data);
        let (ok, message) = archive_skill(profile, "pinned-dir");
        assert!(!ok);
        assert!(message.contains("pinned"), "{message}");
    }
}
