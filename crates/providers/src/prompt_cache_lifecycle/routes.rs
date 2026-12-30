//! Learned per-route prompt-cache behavior (`agent/prompt_cache_routes.py`).
//!
//! The store learns from usage Hermes already receives: routes that never read back (`no-cache`),
//! routes that rewrite on every hit (`write-on-hit`), early-expiring caches with a learned lifetime
//! (`lifetime:<s>`), and whether an explicit marker cache reads while an automatic one dies early.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use hermes_config::providers::normalize_route_base_url;
use serde::{Deserialize, Serialize};

use super::cache_warming_delay_s;

pub const MAX_ENTRIES: usize = 500;
pub const EXPIRY_SECONDS: f64 = 7.0 * 24.0 * 3600.0;
pub const MIN_SAMPLES: usize = 2;
pub const MIN_LEARNED_FIRE_SECONDS: f64 = 60.0;
const SAME_PREFIX_SHARE: f64 = 0.05;
const REWRITE_SHARE: f64 = 0.5;
const GAPS_KEPT: usize = 8;

pub(crate) fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The profile's route-store path: `<HERMES_RUST_HOME|HERMES_HOME>/cache/prompt_cache_routes.json`.
pub fn default_path() -> Option<PathBuf> {
    let home = std::env::var_os("HERMES_RUST_HOME").or_else(|| std::env::var_os("HERMES_HOME"))?;
    Some(
        PathBuf::from(home)
            .join("cache")
            .join("prompt_cache_routes.json"),
    )
}

/// `(provider, normalized base_url, model, explicit|implicit)` route key.
pub fn route_key(provider: &str, base_url: &str, model: &str, explicit: bool) -> String {
    let endpoint = normalize_route_base_url(base_url);
    format!(
        "{}|{}|{}|{}",
        provider,
        endpoint,
        model,
        if explicit { "explicit" } else { "implicit" }
    )
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RouteEntry {
    pub updated: f64,
    pub reads: u64,
    pub attempts: u64,
    pub write_on_hit: u64,
    pub samples: u64,
    pub longest_hit: f64,
    pub hit_gaps: Vec<f64>,
    pub miss_gaps: Vec<f64>,
    pub write_on_hit_gaps: Vec<f64>,
    pub miss_gaps_sessions: Vec<String>,
    pub write_on_hit_gaps_sessions: Vec<String>,
}

impl RouteEntry {
    fn well_formed(&self) -> bool {
        let counters = [
            self.updated,
            self.reads as f64,
            self.attempts as f64,
            self.write_on_hit as f64,
            self.samples as f64,
            self.longest_hit,
        ];
        counters.iter().all(|value| value.is_finite())
            && self
                .hit_gaps
                .iter()
                .chain(&self.miss_gaps)
                .chain(&self.write_on_hit_gaps)
                .all(|value| value.is_finite())
    }
}

fn load(path: &Path, now: f64) -> BTreeMap<String, RouteEntry> {
    let Ok(text) = fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let parsed: BTreeMap<String, RouteEntry> = serde_json::from_str(&text).unwrap_or_default();
    parsed
        .into_iter()
        .filter(|(_, entry)| entry.well_formed() && now - entry.updated < EXPIRY_SECONDS)
        .collect()
}

fn save(path: &Path, mut data: BTreeMap<String, RouteEntry>) {
    if data.len() > MAX_ENTRIES {
        let mut keep: Vec<_> = data.keys().cloned().collect();
        keep.sort_by(|a, b| {
            data[a]
                .updated
                .partial_cmp(&data[b].updated)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let skip = keep.len() - MAX_ENTRIES;
        let kept: std::collections::BTreeSet<_> = keep.into_iter().skip(skip).collect();
        data.retain(|key, _| kept.contains(key));
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let Ok(json) = serde_json::to_vec(&data) else {
        return;
    };
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    if fs::write(&tmp, json).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

fn push(entry: &mut RouteEntry, field: &str, gap: f64, session_id: &str) {
    let rounded = (gap * 10.0).round() / 10.0;
    match field {
        "hit_gaps" => {
            entry.hit_gaps.push(rounded);
            let excess = entry.hit_gaps.len().saturating_sub(GAPS_KEPT);
            if excess > 0 {
                entry.hit_gaps.drain(..excess);
            }
        }
        "miss_gaps" | "write_on_hit_gaps" => {
            let mut gaps = if field == "miss_gaps" {
                std::mem::take(&mut entry.miss_gaps)
            } else {
                std::mem::take(&mut entry.write_on_hit_gaps)
            };
            let mut sessions = if field == "miss_gaps" {
                std::mem::take(&mut entry.miss_gaps_sessions)
            } else {
                std::mem::take(&mut entry.write_on_hit_gaps_sessions)
            };
            gaps.push(rounded);
            sessions.push(session_id.to_owned());
            if sessions.len() > gaps.len() {
                let extra = sessions.len() - gaps.len();
                sessions.drain(..extra);
            }
            while sessions.len() < gaps.len() {
                sessions.insert(0, String::new());
            }
            while gaps.len() > GAPS_KEPT {
                let duplicate = sessions
                    .iter()
                    .enumerate()
                    .find(|(_, sid)| sessions.iter().filter(|other| *other == *sid).count() > 1)
                    .map(|(index, _)| index)
                    .unwrap_or(0);
                gaps.remove(duplicate);
                sessions.remove(duplicate);
            }
            if field == "miss_gaps" {
                entry.miss_gaps = gaps;
                entry.miss_gaps_sessions = sessions;
            } else {
                entry.write_on_hit_gaps = gaps;
                entry.write_on_hit_gaps_sessions = sessions;
            }
        }
        _ => {}
    }
}

fn sessions(entry: &RouteEntry, field: &str, keep: Option<&[bool]>) -> usize {
    let (values, sid_list) = match field {
        "miss_gaps" => (&entry.miss_gaps, &entry.miss_gaps_sessions),
        "write_on_hit_gaps" => (&entry.write_on_hit_gaps, &entry.write_on_hit_gaps_sessions),
        _ => return 0,
    };
    let mut sids: Vec<String> = sid_list.clone();
    if values.is_empty() {
        sids.clear();
    } else if sids.len() > values.len() {
        sids.drain(..sids.len() - values.len());
    } else if sids.len() < values.len() {
        let mut padded = vec![String::new(); values.len() - sids.len()];
        padded.extend(sids);
        sids = padded;
    }
    let mut distinct = std::collections::HashSet::new();
    for (index, sid) in sids.iter().enumerate() {
        if keep.is_none_or(|keep| keep.get(index).copied().unwrap_or(false)) {
            distinct.insert(sid.clone());
        }
    }
    distinct.len()
}

fn routine_hit(entry: &RouteEntry, gap_s: Option<f64>, read: u64, write: u64, now: f64) -> bool {
    entry.reads >= MIN_SAMPLES as u64
        && (write as f64) < REWRITE_SHARE * read as f64
        && gap_s.is_none_or(|gap| gap <= entry.hit_gaps.iter().copied().fold(0.0, f64::max))
        && now - entry.updated < 24.0 * 3600.0
}

/// Fold one response's cache usage into the route store.
#[allow(clippy::too_many_arguments)]
pub fn observe_at(
    path: &Path,
    provider: &str,
    base_url: &str,
    model: &str,
    explicit: bool,
    read: u64,
    write: u64,
    gap_s: Option<f64>,
    tier_s: Option<f64>,
    now: f64,
    replay: bool,
    session_id: &str,
) {
    let hit = read > 0;
    let known = gap_s.is_some_and(|gap| tier_s.is_some_and(|tier| gap < tier));
    if !hit && !known {
        return;
    }
    let key = route_key(provider, base_url, model, explicit);
    let _guard = lock();
    let mut data = load(path, now);
    let entry = data.entry(key).or_default();
    if hit && routine_hit(entry, gap_s, read, write, now) {
        return;
    }
    if hit {
        entry.reads += 1;
        if let Some(gap) = gap_s {
            push(entry, "hit_gaps", gap, "");
            let rounded = (gap * 10.0).round() / 10.0;
            entry.longest_hit = entry.longest_hit.max(rounded);
        }
        if replay && (write as f64 - read as f64).abs() <= SAME_PREFIX_SHARE * read as f64 {
            entry.write_on_hit += 1;
            push(entry, "write_on_hit_gaps", gap_s.unwrap_or(0.0), session_id);
        }
    } else {
        entry.attempts += 1;
        push(entry, "miss_gaps", gap_s.unwrap_or(0.0), session_id);
    }
    entry.samples += 1;
    entry.updated = now;
    save(path, data);
}

/// Observe using the active profile's store path (no-op when no home is resolvable).
#[allow(clippy::too_many_arguments)]
pub fn observe(
    provider: &str,
    base_url: &str,
    model: &str,
    explicit: bool,
    read: u64,
    write: u64,
    gap_s: Option<f64>,
    tier_s: Option<f64>,
    now: Option<f64>,
    replay: bool,
    session_id: &str,
) {
    if let Some(path) = default_path() {
        observe_at(
            &path,
            provider,
            base_url,
            model,
            explicit,
            read,
            write,
            gap_s,
            tier_s,
            now.unwrap_or_else(now_seconds),
            replay,
            session_id,
        );
    }
}

/// The shortest miss gap past the longest hit ever seen and under the tier, when >= 2 such misses
/// from >= 2 sessions agree.
pub fn learned_lifetime(entry: &RouteEntry, tier_s: f64) -> Option<f64> {
    let longest_hit = entry
        .hit_gaps
        .iter()
        .copied()
        .fold(entry.longest_hit, f64::max);
    let keep: Vec<bool> = entry
        .miss_gaps
        .iter()
        .map(|gap| *gap > longest_hit && *gap < tier_s)
        .collect();
    let early: Vec<f64> = entry
        .miss_gaps
        .iter()
        .zip(&keep)
        .filter(|(_, keep)| **keep)
        .map(|(gap, _)| *gap)
        .collect();
    if early.len() < MIN_SAMPLES || sessions(entry, "miss_gaps", Some(&keep)) < MIN_SAMPLES {
        return None;
    }
    early.into_iter().reduce(f64::min)
}

fn rule(entry: &RouteEntry, tier_s: Option<f64>) -> Option<String> {
    if rule_is_empty(entry) {
        return None;
    }
    if entry.reads == 0
        && entry.attempts >= MIN_SAMPLES as u64
        && sessions(entry, "miss_gaps", None) >= MIN_SAMPLES
    {
        return Some("no-cache".into());
    }
    if entry.write_on_hit >= MIN_SAMPLES as u64
        && sessions(entry, "write_on_hit_gaps", None) >= MIN_SAMPLES
    {
        return Some("write-on-hit".into());
    }
    if let Some(tier_s) = tier_s
        && let Some(life) = learned_lifetime(entry, tier_s)
    {
        let delay = cache_warming_delay_s(life);
        return Some(
            if delay.is_none_or(|delay| delay < MIN_LEARNED_FIRE_SECONDS) {
                "short-lived".into()
            } else {
                format!("lifetime:{}", life as i64)
            },
        );
    }
    None
}

fn rule_is_empty(entry: &RouteEntry) -> bool {
    entry.reads == 0
        && entry.attempts == 0
        && entry.write_on_hit == 0
        && entry.hit_gaps.is_empty()
        && entry.miss_gaps.is_empty()
        && entry.write_on_hit_gaps.is_empty()
}

/// The learned rule in effect for a route.
pub fn rule_for_at(
    path: &Path,
    provider: &str,
    base_url: &str,
    model: &str,
    explicit: bool,
    tier_s: Option<f64>,
    now: f64,
) -> Option<String> {
    let _guard = lock();
    let data = load(path, now);
    data.get(&route_key(provider, base_url, model, explicit))
        .and_then(|entry| rule(entry, tier_s))
}

pub fn rule_for(
    provider: &str,
    base_url: &str,
    model: &str,
    explicit: bool,
    tier_s: Option<f64>,
    now: Option<f64>,
) -> Option<String> {
    let path = default_path()?;
    rule_for_at(
        &path,
        provider,
        base_url,
        model,
        explicit,
        tier_s,
        now.unwrap_or_else(now_seconds),
    )
}

/// `warming_rule`: the rule for the request's own cache, including an implicit route whose markers
/// were dropped because the explicit cache never reads back.
pub fn warming_rule(
    provider: &str,
    base_url: &str,
    model: &str,
    marked: bool,
    tier_s: Option<f64>,
    now: Option<f64>,
) -> Option<String> {
    let path = default_path()?;
    warming_rule_at(&path, provider, base_url, model, marked, tier_s, now)
}

/// [`warming_rule`] against an explicit store path.
pub fn warming_rule_at(
    path: &Path,
    provider: &str,
    base_url: &str,
    model: &str,
    marked: bool,
    tier_s: Option<f64>,
    now: Option<f64>,
) -> Option<String> {
    let now = now.unwrap_or_else(now_seconds);
    let _guard = lock();
    let data = load(path, now);
    let explicit = data
        .get(&route_key(provider, base_url, model, true))
        .cloned()
        .unwrap_or_default();
    let implicit = data
        .get(&route_key(provider, base_url, model, false))
        .cloned()
        .unwrap_or_default();
    let result = rule(if marked { &explicit } else { &implicit }, tier_s);
    if result.is_none()
        && !marked
        && implicit.reads == 0
        && rule(&explicit, None).as_deref() == Some("no-cache")
    {
        return Some("no-cache".into());
    }
    result
}

/// Learned marker choice: `Some(false)` when explicit markers never read back, `Some(true)` when
/// the automatic cache dies early while the explicit one reads, else `None`.
pub fn marker_preference(
    provider: &str,
    base_url: &str,
    model: &str,
    now: Option<f64>,
) -> Option<bool> {
    let path = default_path()?;
    let path = path.as_path();
    let now = now.unwrap_or_else(now_seconds);
    let _guard = lock();
    let data = load(path, now);
    let explicit = data
        .get(&route_key(provider, base_url, model, true))
        .cloned()
        .unwrap_or_default();
    if rule(&explicit, None).as_deref() == Some("no-cache") {
        return Some(false);
    }
    let implicit = data
        .get(&route_key(provider, base_url, model, false))
        .cloned()
        .unwrap_or_default();
    if explicit.reads > 0
        && !rule_is_empty(&implicit)
        && learned_lifetime(&implicit, 1800.0).is_some()
    {
        return Some(true);
    }
    None
}

/// The one short word `/context` shows for a learned rule.
pub fn display_rule(rule: Option<&str>) -> Option<String> {
    let rule = rule?;
    Some(
        if rule.starts_with("lifetime:") {
            "short-lived"
        } else {
            rule
        }
        .to_owned(),
    )
}

/// Test helper for building route entries from maps.
pub fn _entry_for_test(
    path: &Path,
    provider: &str,
    base_url: &str,
    model: &str,
    explicit: bool,
    now: f64,
) -> Option<HashMap<String, serde_json::Value>> {
    let _guard = lock();
    let data = load(path, now);
    data.get(&route_key(provider, base_url, model, explicit))
        .map(|entry| {
            let mut map = HashMap::new();
            if let Ok(serde_json::Value::Object(object)) = serde_json::to_value(entry) {
                for (key, value) in object {
                    map.insert(key, value);
                }
            }
            map
        })
}
