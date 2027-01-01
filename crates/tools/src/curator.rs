//! Curator background maintenance: automatic lifecycle transitions, the injectable LLM review /
//! consolidation pass, classification of archived skills and per-run reports
//! (`agent/curator.py`).
//!
//! The Rust port keeps the deterministic half (stale/archive/reactivate transitions, candidate
//! listing, per-run `run.json` + `REPORT.md` under `logs/curator/`, cron skill-reference rewrite
//! and consolidated-vs-pruned classification) and exposes the auxiliary-model review as a
//! [`CuratorReviewRunner`] seam. Callers inject a runner (tests use a deterministic fake; the CLI
//! reports that no review model runner is configured in this build).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::curator_backup;
use crate::skill_ledger;
use crate::skill_usage;

pub const DEFAULT_INTERVAL_HOURS: i64 = 24 * 7;
pub const DEFAULT_MIN_IDLE_HOURS: f64 = 2.0;
pub const DEFAULT_STALE_AFTER_DAYS: i64 = 14;
pub const DEFAULT_ARCHIVE_AFTER_DAYS: i64 = 30;
pub const DEFAULT_CONSOLIDATE: bool = false;
const DEFAULT_SKILL_DESC_LIMIT: usize = 60;

pub const CURATOR_DRY_RUN_BANNER: &str = "═══════════════════════════════════════════════════════════════\nDRY-RUN — REPORT ONLY. DO NOT MUTATE THE SKILL LIBRARY.\n═══════════════════════════════════════════════════════════════\n\nThis is a PREVIEW pass. Follow every instruction below EXCEPT:\n\n  • DO NOT call skill_manage with action=patch, create, delete, write_file, or remove_file.\n  • skills_list and skill_view are FINE — read as much as you need.\n\nYour output IS the deliverable. Produce the exact same human-readable summary and structured YAML block you would produce on a live run — but describe the actions you WOULD take, not actions you took. A downstream reviewer will read the report and decide whether to approve a live run with `hermes curator run` (no flag).\n\nIf you accidentally take a mutating action, say so explicitly in the summary so the reviewer can revert it.\n═══════════════════════════════════════════════════════════════";

pub const CURATOR_REVIEW_PROMPT: &str = "You are running as Hermes' background skill CURATOR. This is an UMBRELLA-BUILDING consolidation pass, not a passive audit and not a duplicate-finder.\n\nThe goal of the skill collection is a LIBRARY OF CLASS-LEVEL INSTRUCTIONS AND EXPERIENTIAL KNOWLEDGE. A collection of hundreds of narrow skills where each one captures one session's specific bug is a FAILURE of the library — not a feature. An agent searching skills matches on descriptions, not on exact names (the system prompt skill index shows {desc_limit} chars of a description — keep the trigger class in that window). One broad umbrella skill with labeled subsections beats five narrow siblings.\n\nHard rules — do not violate:\n1. DO NOT touch bundled, hub-installed, or external-dir skills. The candidate list below is already filtered to local curator-managed skills only.\n2. DO NOT delete any skill. Archiving (moving the skill's directory into ~/.hermes/skills/.archive/) is the maximum destructive action. Archives are recoverable; deletion is not.\n3. DO NOT touch skills shown as pinned=yes. Skip them entirely. DO NOT archive or prune any skill marked cron=yes (you may consolidate it, the curator rewrites cron skill references).\n4. DO NOT use usage counters as a reason to skip consolidation. Judge overlap on CONTENT, not use_count. Never archive a never-used skill (use=0) unless it is at least 30 days old AND its content is genuinely obsolete or fully absorbed elsewhere.\n5. When two or more skills serve one umbrella class, merge them. Use skill_manage action=create for a new umbrella, action=patch to extend one, action=write_file to add references/templates/scripts files, and action=delete with absorbed_into=<umbrella> to archive an absorbed sibling. Deletes without a verified forwarding target are refused; deterministic staleness pruning is not this pass's job.\n\nREAD BEFORE WRITE — enforced, not advisory. Before skill_manage action=patch, action=write_file on an existing file, or action=remove_file, call skill_view on that SAME target in this review turn. You have NO terminal access in this pass — every filesystem mutation goes through skill_manage so it is ledgered and rollback-able.\n\nWhen done, write a human summary AND a structured machine-readable block so downstream tooling can distinguish consolidation from pruning. Format EXACTLY:\n\n## Structured summary (required)\n```yaml\nconsolidations:\n  - from: <old-skill-name>\n    into: <umbrella-skill-name>\n    reason: <one short sentence — why merged, not just 'similar'>\nprunings:\n  - name: <skill-name>\n    reason: <one short sentence — why archived with no merge target>\n```\n\nEvery skill you moved to .archive/ MUST appear in exactly one of the two lists. Leave a list empty (`consolidations: []`) if none. Do not omit the block.";

// ── State + config ──────────────────────────────────────────────────────────────────────────

pub fn state_path(profile: &Path) -> PathBuf {
    profile.join("skills").join(".curator_state")
}

pub fn load_state(profile: &Path) -> Value {
    let base = json!({
        "last_run_at": null,
        "last_run_duration_seconds": null,
        "last_run_summary": null,
        "last_run_report_path": null,
        "last_report_path": null,
        "paused": false,
        "run_count": 0,
    });
    let Ok(text) = fs::read_to_string(state_path(profile)) else {
        return base;
    };
    let parsed: Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or(Value::Null);
    match parsed {
        Value::Object(mut map) => {
            let mut merged = base.as_object().cloned().unwrap_or_default();
            for key in merged.keys().cloned().collect::<Vec<_>>() {
                if let Some(value) = map.remove(&key) {
                    merged.insert(key, value);
                }
            }
            Value::Object(merged)
        }
        _ => base,
    }
}

pub fn save_state(profile: &Path, state: &Value) -> bool {
    let path = state_path(profile);
    let Some(parent) = path.parent() else {
        return false;
    };
    if fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(text) = serde_json::to_string_pretty(state) else {
        return false;
    };
    let Ok(mut temp) = tempfile::NamedTempFile::new_in(parent) else {
        return false;
    };
    temp.write_all(text.as_bytes())
        .and_then(|()| temp.write_all(b"\n"))
        .is_ok()
        && temp.persist(&path).is_ok()
}

fn config(profile: &Path) -> Value {
    hermes_config::skills::read_skills_config(profile)
}

fn config_section<'a>(value: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    value.get(key)?.as_object()
}

fn config_bool(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => {
            let lowered = text.trim().to_ascii_lowercase();
            if matches!(lowered.as_str(), "false" | "0" | "no" | "off") {
                false
            } else if matches!(lowered.as_str(), "true" | "1" | "yes" | "on") {
                true
            } else {
                default
            }
        }
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::Null) | None => default,
        Some(_) => default,
    }
}

fn config_i64(value: Option<&Value>, default: i64) -> i64 {
    match value {
        Some(Value::Number(number)) => number.as_i64().unwrap_or(default),
        Some(Value::String(text)) => text.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

pub fn is_enabled(profile: &Path) -> bool {
    let cfg = config(profile);
    config_bool(
        config_section(&cfg, "curator").and_then(|curator| curator.get("enabled")),
        true,
    )
}

pub fn is_paused(profile: &Path) -> bool {
    config_bool(load_state(profile).get("paused"), false)
}

pub fn interval_hours(profile: &Path) -> i64 {
    let cfg = config(profile);
    let value = config_section(&cfg, "curator")
        .and_then(|curator| curator.get("interval_hours"))
        .map_or(DEFAULT_INTERVAL_HOURS, |value| {
            config_i64(Some(value), DEFAULT_INTERVAL_HOURS)
        });
    if value < 1 {
        DEFAULT_INTERVAL_HOURS
    } else {
        value
    }
}

pub fn min_idle_hours(profile: &Path) -> f64 {
    let cfg = config(profile);
    config_section(&cfg, "curator")
        .and_then(|curator| curator.get("min_idle_hours"))
        .and_then(|value| match value {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => text.trim().parse::<f64>().ok(),
            _ => None,
        })
        .unwrap_or(DEFAULT_MIN_IDLE_HOURS)
}

fn bounded_days(profile: &Path, key: &str, default: i64) -> i64 {
    let cfg = config(profile);
    let value = config_section(&cfg, "curator")
        .and_then(|curator| curator.get(key))
        .map_or(default, |value| config_i64(Some(value), default));
    if value < 1 { default } else { value }
}

pub fn stale_after_days(profile: &Path) -> i64 {
    bounded_days(profile, "stale_after_days", DEFAULT_STALE_AFTER_DAYS)
}

pub fn archive_after_days(profile: &Path) -> i64 {
    bounded_days(profile, "archive_after_days", DEFAULT_ARCHIVE_AFTER_DAYS)
}

pub fn get_consolidate(profile: &Path) -> bool {
    let cfg = config(profile);
    config_bool(
        config_section(&cfg, "curator").and_then(|curator| curator.get("consolidate")),
        DEFAULT_CONSOLIDATE,
    )
}

// ── Cron job skill references (best effort) ──────────────────────────────────────────────────

pub fn jobs_path(profile: &Path) -> PathBuf {
    profile.join("cron").join("jobs.json")
}

fn jobs_list(parsed: &Value) -> Option<&Vec<Value>> {
    match parsed {
        Value::Object(map) => map.get("jobs").and_then(Value::as_array),
        Value::Array(items) => Some(items),
        _ => None,
    }
}

fn read_jobs_document(profile: &Path) -> Option<Value> {
    let text = fs::read_to_string(jobs_path(profile)).ok()?;
    let parsed: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    (parsed.is_object() || parsed.is_array()).then_some(parsed)
}

pub fn referenced_skill_names(profile: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let Some(document) = read_jobs_document(profile) else {
        return names;
    };
    let Some(jobs) = jobs_list(&document) else {
        return names;
    };
    for job in jobs {
        let Some(object) = job.as_object() else {
            continue;
        };
        if let Some(skill) = object
            .get("skill")
            .and_then(Value::as_str)
            .filter(|skill| !skill.is_empty())
        {
            names.insert(skill.to_owned());
        }
        if let Some(skills) = object.get("skills").and_then(Value::as_array) {
            for skill in skills {
                if let Some(skill) = skill.as_str().filter(|skill| !skill.is_empty()) {
                    names.insert(skill.to_owned());
                }
            }
        }
    }
    names
}

fn write_jobs_document(profile: &Path, document: &Value) -> bool {
    let path = jobs_path(profile);
    let Some(parent) = path.parent() else {
        return false;
    };
    if fs::create_dir_all(parent).is_err() {
        return false;
    }
    let _lock = hermes_config::file_lock::FileLock::acquire(&parent.join("jobs.json.lock")).ok();
    let Ok(rendered) = serde_json::to_string_pretty(document) else {
        return false;
    };
    let Ok(mut temp) = tempfile::NamedTempFile::new_in(parent) else {
        return false;
    };
    temp.write_all(rendered.as_bytes())
        .and_then(|()| temp.write_all(b"\n"))
        .is_ok()
        && temp.persist(&path).is_ok()
}

fn parse_iso(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let raw = value?.as_str()?;
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|parsed| parsed.with_timezone(&Utc))
}

// ── Automatic lifecycle transitions (pure, no LLM) ──────────────────────────────────────────

pub fn apply_automatic_transitions(
    profile: &Path,
    now: Option<DateTime<Utc>>,
) -> Map<String, Value> {
    let now = now.unwrap_or_else(Utc::now);
    let stale_cutoff = now - ChronoDuration::days(stale_after_days(profile));
    let archive_cutoff = now - ChronoDuration::days(archive_after_days(profile));
    let protected = referenced_skill_names(profile);
    let locked: BTreeSet<String> = skill_usage::locked_skill_names(profile, false)
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut counts = Map::new();
    for key in [
        "marked_stale",
        "archived",
        "reactivated",
        "checked",
        "seeded",
    ] {
        counts.insert(key.into(), json!(0));
    }
    let bump_count = |counts: &mut Map<String, Value>, key: &str| {
        let next = counts.get(key).and_then(Value::as_i64).unwrap_or(0) + 1;
        counts.insert(key.into(), json!(next));
    };
    for row in skill_usage::curated_report(profile) {
        bump_count(&mut counts, "checked");
        let Some(name) = row.get("name").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        let pinned = row.get("pinned").and_then(Value::as_bool) == Some(true);
        let row_locked = row.get("locked").and_then(Value::as_bool) == Some(true);
        if pinned || protected.contains(&name) || row_locked || locked.contains(&name) {
            continue;
        }
        if row.get("_persisted").and_then(Value::as_bool) == Some(false) {
            if skill_usage::seed_record_if_missing(profile, &name) {
                bump_count(&mut counts, "seeded");
            }
            continue;
        }
        if row.get("provenance").and_then(Value::as_str) == Some("bundled")
            && row.get("use_count").and_then(Value::as_i64).unwrap_or(0) == 0
            && parse_iso(row.get("last_activity_at")).is_none()
            && row.get("first_seen_at").is_none_or(Value::is_null)
        {
            skill_usage::reanchor_clock(profile, &name);
            bump_count(&mut counts, "seeded");
            continue;
        }
        let anchor = parse_iso(row.get("last_activity_at"))
            .or_else(|| parse_iso(row.get("created_at")))
            .unwrap_or(now);
        let current = row
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or(skill_usage::STATE_ACTIVE)
            .to_owned();
        let use_count = row.get("use_count").and_then(Value::as_i64).unwrap_or(0);
        if use_count == 0 && anchor > stale_cutoff {
            if current == skill_usage::STATE_STALE
                && skill_usage::set_state(profile, &name, skill_usage::STATE_ACTIVE)
            {
                bump_count(&mut counts, "reactivated");
            }
            continue;
        }
        if anchor <= archive_cutoff && current != skill_usage::STATE_ARCHIVED {
            let (ok, _) =
                skill_ledger::with_actor("curator", || skill_usage::archive_skill(profile, &name));
            if ok {
                bump_count(&mut counts, "archived");
            }
        } else if anchor <= stale_cutoff && current == skill_usage::STATE_ACTIVE {
            if skill_usage::set_state(profile, &name, skill_usage::STATE_STALE) {
                bump_count(&mut counts, "marked_stale");
            }
        } else if anchor > stale_cutoff
            && current == skill_usage::STATE_STALE
            && skill_usage::set_state(profile, &name, skill_usage::STATE_ACTIVE)
        {
            bump_count(&mut counts, "reactivated");
        }
    }
    counts
}

// ── Review prompt + injectable runner ────────────────────────────────────────────────────────

/// One recorded skill tool call from the review pass (`{"name": ..., "arguments": ...}` in JSON).
#[derive(Clone, Debug, Default)]
pub struct ToolCallRecord {
    pub name: String,
    pub arguments: Value,
}

impl ToolCallRecord {
    pub fn to_json(&self) -> Value {
        json!({"name": self.name, "arguments": self.arguments})
    }
}

#[derive(Clone, Debug)]
pub struct CuratorReviewRequest {
    pub profile: PathBuf,
    pub prompt: String,
    pub candidates: Vec<Value>,
    pub dry_run: bool,
}

#[derive(Clone, Debug, Default)]
pub struct LlmReviewMeta {
    pub final_response: String,
    pub summary: String,
    pub model: String,
    pub provider: String,
    pub tool_calls: Vec<ToolCallRecord>,
    pub error: Option<String>,
}

impl LlmReviewMeta {
    pub fn skipped(summary: &str) -> Self {
        Self {
            summary: summary.to_owned(),
            ..Self::default()
        }
    }

    pub fn failed(error: &str) -> Self {
        Self {
            summary: format!("error ({error})"),
            error: Some(error.to_owned()),
            ..Self::default()
        }
    }
}

/// Injectable auxiliary-model review pass. A runner receives the built prompt + candidate list
/// and returns its final text plus the `skill_manage` tool calls it made (mutations happen
/// through the normal ledgered `skill_manage` paths while the runner executes).
pub trait CuratorReviewRunner: Send + Sync {
    fn run_review(&self, request: &CuratorReviewRequest) -> LlmReviewMeta;
}

/// Injectable executor for the asynchronous `curator run --background` LLM/report phase.
/// Production spawns a detached thread; tests capture the closure and run it deterministically.
pub trait CuratorBackgroundSpawner: Send + Sync {
    fn spawn(&self, name: &str, task: Box<dyn FnOnce() + Send + 'static>);
}

/// Default spawner: one named detached background thread (upstream `threading.Thread(daemon=True)`).
pub struct ThreadCuratorSpawner;

impl CuratorBackgroundSpawner for ThreadCuratorSpawner {
    fn spawn(&self, name: &str, task: Box<dyn FnOnce() + Send + 'static>) {
        let _ = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(task);
    }
}

fn disabled_names(profile: &Path) -> std::collections::HashSet<String> {
    let source = crate::profile_config::read_config(profile).unwrap_or_default();
    crate::skills_list::disabled_skill_names(
        &source,
        crate::skills_list::selected_platform().as_deref(),
    )
}

/// Candidate rows for the review pass: curator-managed, non-bundled, not disabled.
pub fn candidate_report(profile: &Path) -> Vec<Map<String, Value>> {
    let disabled = disabled_names(profile);
    skill_usage::curated_report(profile)
        .into_iter()
        .filter(|row| {
            let Some(name) = row.get("name").and_then(Value::as_str) else {
                return false;
            };
            !skill_usage::is_bundled(profile, name) && !disabled.contains(name)
        })
        .collect()
}

pub fn render_candidate_list(profile: &Path) -> String {
    let rows = candidate_report(profile);
    if rows.is_empty() {
        return "No agent-created skills to review.".to_owned();
    }
    let cron = referenced_skill_names(profile);
    let mut lines = vec![format!("Agent-created skills ({}):", rows.len())];
    for row in rows {
        let name = row.get("name").and_then(Value::as_str).unwrap_or("?");
        lines.push(format!(
            "- {name}  provenance={}  state={}  pinned={}  cron={}  activity={}  use={}  view={}  patches={}  last_activity={}",
            row.get("provenance").and_then(Value::as_str).unwrap_or("agent"),
            row.get("state").and_then(Value::as_str).unwrap_or("active"),
            if row.get("pinned").and_then(Value::as_bool) == Some(true) { "yes" } else { "no" },
            if cron.contains(name) { "yes" } else { "no" },
            row.get("activity_count").and_then(Value::as_i64).unwrap_or(0),
            row.get("use_count").and_then(Value::as_i64).unwrap_or(0),
            row.get("view_count").and_then(Value::as_i64).unwrap_or(0),
            row.get("patch_count").and_then(Value::as_i64).unwrap_or(0),
            row.get("last_activity_at").and_then(Value::as_str).unwrap_or("never"),
        ));
    }
    lines.join("\n")
}

fn skill_desc_limit(profile: &Path) -> usize {
    let cfg = config(profile);
    let raw = cfg
        .get("skills")
        .and_then(|skills| skills.get("index_desc_limit"));
    let parsed = match raw {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    parsed.map_or(DEFAULT_SKILL_DESC_LIMIT, |value| {
        usize::try_from(value)
            .unwrap_or(0)
            .clamp(DEFAULT_SKILL_DESC_LIMIT, 1024)
    })
}

// ── Classification ───────────────────────────────────────────────────────────────────────────

fn skill_manage_args(tool_call: &Value, raw_fallback: bool) -> Option<Map<String, Value>> {
    let object = tool_call.as_object()?;
    if object.get("name").and_then(Value::as_str) != Some("skill_manage") {
        return None;
    }
    match object.get("arguments") {
        Some(Value::String(raw)) => match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(map)) => Some(map),
            Ok(_) => None,
            Err(_) if raw_fallback => {
                let mut map = Map::new();
                map.insert("_raw".into(), json!(raw));
                Some(map)
            }
            Err(_) => None,
        },
        Some(Value::Object(map)) => Some(map.clone()),
        _ => None,
    }
}

fn needle_in_path_component(needle: &str, path: &str) -> bool {
    let normalized = needle.replace('-', "_");
    path.replace('\\', "/").split('/').any(|part| {
        let stem = part.split('.').next().unwrap_or(part);
        !stem.is_empty() && stem.replace('-', "_") == normalized
    })
}

fn find_reference(args: &Map<String, Value>, needles: &BTreeSet<String>) -> Option<String> {
    for key in ["file_path", "file_content", "content", "new_string", "_raw"] {
        let Some(hay) = args.get(key).and_then(Value::as_str) else {
            continue;
        };
        for needle in needles {
            if needle.is_empty() {
                continue;
            }
            let matched = if key == "file_path" {
                needle_in_path_component(needle, hay)
            } else {
                let pattern = format!(r"(?i)\b{}\b", regex::escape(needle));
                Regex::new(&pattern)
                    .map(|regex| regex.is_match(hay))
                    .unwrap_or(false)
            };
            if matched {
                return Some(hay.to_owned());
            }
        }
    }
    None
}

/// Split removed skills into consolidated vs pruned using `skill_manage` tool-call evidence.
pub fn classify_removed_skills(
    removed: &[String],
    added: &[String],
    after_names: &BTreeSet<String>,
    tool_calls: &[Value],
) -> Value {
    let parsed_calls: Vec<Map<String, Value>> = tool_calls
        .iter()
        .filter_map(|call| skill_manage_args(call, true))
        .collect();
    let mut destinations: BTreeSet<String> = after_names.clone();
    destinations.extend(added.iter().cloned());
    let mut consolidated = Vec::new();
    let mut pruned = Vec::new();
    for name in removed {
        if name.is_empty() {
            continue;
        }
        let needles: BTreeSet<String> =
            [name.clone(), name.replace('-', "_"), name.replace('_', "-")]
                .into_iter()
                .collect();
        let mut found = false;
        for args in &parsed_calls {
            let Some(target) = args.get("name").and_then(Value::as_str) else {
                continue;
            };
            if target.is_empty() || target == name || !destinations.contains(target) {
                continue;
            }
            if let Some(hay) = find_reference(args, &needles) {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("?");
                let excerpt: String = hay.chars().take(80).collect();
                consolidated.push(json!({
                    "name": name,
                    "into": target,
                    "evidence": format!("skill_manage action={action} on '{target}' referenced '{name}' in {excerpt}"),
                }));
                found = true;
                break;
            }
        }
        if !found {
            pruned.push(json!({"name": name}));
        }
    }
    json!({"consolidated": consolidated, "pruned": pruned})
}

/// Extract the fenced ```yaml structured summary block (`consolidations` / `prunings`).
pub fn parse_structured_summary(llm_final: &str) -> Value {
    static FENCE: OnceLock<Regex> = OnceLock::new();
    let fence = FENCE.get_or_init(|| Regex::new(r"(?is)```ya?ml\s*\n(.*?)\n```").unwrap());
    let Some(caps) = fence.captures(llm_final) else {
        return json!({"consolidations": [], "prunings": []});
    };
    let parsed = crate::skills_tool::yaml_to_json(&caps[1]);
    let Some(Value::Object(data)) = parsed else {
        return json!({"consolidations": [], "prunings": []});
    };
    let entries = |key: &str, fields: &[&str]| -> Vec<Value> {
        let Some(items) = data.get(key).and_then(Value::as_array) else {
            return Vec::new();
        };
        items
            .iter()
            .filter_map(Value::as_object)
            .filter_map(|object| {
                let clean = |field: &str| {
                    object
                        .get(field)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("")
                        .to_owned()
                };
                let values: Vec<String> = fields.iter().map(|field| clean(field)).collect();
                if values.iter().any(|value| value.is_empty()) {
                    return None;
                }
                let mut entry = Map::new();
                for (field, value) in fields.iter().zip(values) {
                    entry.insert((*field).to_owned(), json!(value));
                }
                entry.insert("reason".into(), json!(clean("reason")));
                Some(Value::Object(entry))
            })
            .collect()
    };
    json!({
        "consolidations": entries("consolidations", &["from", "into"]),
        "prunings": entries("prunings", &["name"]),
    })
}

pub fn extract_absorbed_into_declarations(tool_calls: &[Value]) -> Map<String, Value> {
    let mut out = Map::new();
    for call in tool_calls {
        let Some(args) = skill_manage_args(call, false) else {
            continue;
        };
        if args.get("action").and_then(Value::as_str) != Some("delete") {
            continue;
        }
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let target = args.get("absorbed_into").and_then(Value::as_str);
        if let (Some(name), Some(target)) = (name, target) {
            out.insert(
                name.to_owned(),
                json!({"into": target.trim(), "declared": true}),
            );
        }
    }
    out
}

pub fn reconcile_classification(
    removed: &[String],
    heuristic: &Value,
    model_block: &Value,
    destinations: &BTreeSet<String>,
    absorbed_declarations: Option<&Map<String, Value>>,
) -> Value {
    let heuristic_consolidated: BTreeMap<String, Value> = heuristic
        .get("consolidated")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some((entry.get("name")?.as_str()?.to_owned(), entry.clone())))
        .collect();
    let model_consolidated: BTreeMap<String, Value> = model_block
        .get("consolidations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some((entry.get("from")?.as_str()?.to_owned(), entry.clone())))
        .collect();
    let model_pruned: BTreeMap<String, Value> = model_block
        .get("prunings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some((entry.get("name")?.as_str()?.to_owned(), entry.clone())))
        .collect();
    let mut consolidated = Vec::new();
    let mut pruned = Vec::new();
    for name in removed {
        let mc = model_consolidated.get(name);
        let mp = model_pruned.get(name);
        let hc = heuristic_consolidated.get(name);
        let declaration = absorbed_declarations.and_then(|map| map.get(name));
        let mc_reason = mc
            .and_then(|entry| entry.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let hc_evidence = hc
            .and_then(|entry| entry.get("evidence"))
            .and_then(Value::as_str)
            .filter(|evidence| !evidence.is_empty());
        let into_claim = declaration
            .and_then(|entry| entry.get("into"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut push_consolidated =
            |into: &str, source: &str, reason: String, claimed: Option<&str>| {
                let mut entry = Map::new();
                entry.insert("name".into(), json!(name));
                entry.insert("into".into(), json!(into));
                entry.insert("source".into(), json!(source));
                entry.insert("reason".into(), json!(reason));
                if let Some(evidence) = hc_evidence {
                    entry.insert("evidence".into(), json!(evidence));
                }
                if let Some(claimed) = claimed {
                    entry.insert("model_claimed_into".into(), json!(claimed));
                }
                consolidated.push(Value::Object(entry));
            };
        if let Some(into) = into_claim
            .as_deref()
            .filter(|into| !into.is_empty() && destinations.contains(*into))
        {
            push_consolidated(
                into,
                "absorbed_into (model-declared at delete)",
                mc_reason,
                None,
            );
        } else if into_claim.as_deref() == Some("") {
            pruned.push(json!({
                "name": name,
                "source": "absorbed_into=\"\" (model-declared prune)",
                "reason": mp.and_then(|entry| entry.get("reason")).and_then(Value::as_str).unwrap_or(""),
            }));
        } else if let Some(mc) = mc
            && mc
                .get("into")
                .and_then(Value::as_str)
                .is_some_and(|into| destinations.contains(into))
        {
            let into = mc["into"].as_str().unwrap_or("");
            push_consolidated(
                into,
                if hc.is_some() { "model+audit" } else { "model" },
                mc_reason,
                None,
            );
        } else if let (Some(mc), Some(hc)) = (mc, hc) {
            let claimed = mc.get("into").and_then(Value::as_str).unwrap_or("");
            let into = hc.get("into").and_then(Value::as_str).unwrap_or("");
            push_consolidated(
                into,
                "tool-call audit (model named missing umbrella)",
                String::new(),
                Some(claimed),
            );
        } else if mc.is_some() {
            pruned.push(json!({
                "name": name,
                "source": "fallback (model named missing umbrella, no tool-call evidence)",
                "reason": "",
            }));
        } else if let Some(hc) = hc {
            let into = hc.get("into").and_then(Value::as_str).unwrap_or("");
            push_consolidated(
                into,
                "tool-call audit (model omitted from structured block)",
                String::new(),
                None,
            );
        } else {
            let (source, reason) = if let Some(mp) = mp {
                (
                    "model",
                    mp.get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                )
            } else {
                ("no-evidence fallback", String::new())
            };
            pruned.push(json!({"name": name, "source": source, "reason": reason}));
        }
    }
    json!({"consolidated": consolidated, "pruned": pruned})
}

#[derive(Clone, Debug)]
pub struct RunDiff {
    pub after_names: BTreeSet<String>,
    pub removed: Vec<String>,
    pub added: Vec<String>,
    pub consolidated: Vec<Value>,
    pub pruned: Vec<Value>,
}

pub fn diff_and_classify(
    before_names: &BTreeSet<String>,
    after_names: &BTreeSet<String>,
    tool_calls: &[Value],
    model_final: &str,
) -> RunDiff {
    let mut removed: Vec<String> = before_names.difference(after_names).cloned().collect();
    let mut added: Vec<String> = after_names.difference(before_names).cloned().collect();
    removed.sort();
    added.sort();
    let heuristic = classify_removed_skills(&removed, &added, after_names, tool_calls);
    let model_block = parse_structured_summary(model_final);
    let mut destinations = after_names.clone();
    destinations.extend(added.iter().cloned());
    let declarations = extract_absorbed_into_declarations(tool_calls);
    let classification = reconcile_classification(
        &removed,
        &heuristic,
        &model_block,
        &destinations,
        Some(&declarations),
    );
    RunDiff {
        after_names: after_names.clone(),
        removed,
        added,
        consolidated: classification
            .get("consolidated")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        pruned: classification
            .get("pruned")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    }
}

// ── Cron skill-reference rewrite ─────────────────────────────────────────────────────────────

pub fn rewrite_cron_refs(profile: &Path, consolidated: &[Value], pruned: &[Value]) -> Value {
    let consolidated_map: BTreeMap<String, String> = consolidated
        .iter()
        .filter_map(|entry| {
            Some((
                entry.get("name")?.as_str()?.to_owned(),
                entry.get("into")?.as_str()?.to_owned(),
            ))
        })
        .collect();
    let pruned_names: BTreeSet<String> = pruned
        .iter()
        .filter_map(|entry| entry.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();
    if consolidated_map.is_empty() && pruned_names.is_empty() {
        return json!({"rewrites": [], "jobs_updated": 0, "jobs_scanned": 0});
    }
    let Some(mut document) = read_jobs_document(profile) else {
        return json!({"rewrites": [], "jobs_updated": 0, "jobs_scanned": 0});
    };
    let mut rewrites = Vec::new();
    let mut jobs_scanned = 0usize;
    let mut jobs_updated = 0usize;
    let jobs_mut: &mut Vec<Value> = match &mut document {
        Value::Object(map) => {
            let entry = map.entry("jobs".to_owned()).or_insert_with(|| json!([]));
            if !entry.is_array() {
                *entry = json!([]);
            }
            match entry {
                Value::Array(items) => items,
                _ => unreachable!(),
            }
        }
        Value::Array(items) => items,
        _ => return json!({"rewrites": [], "jobs_updated": 0, "jobs_scanned": 0}),
    };
    for job in jobs_mut.iter_mut() {
        let Some(object) = job.as_object_mut() else {
            continue;
        };
        jobs_scanned += 1;
        let job_id = object
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let job_name = object
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&job_id)
            .to_owned();
        let before_skills: Vec<String> = object
            .get("skills")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let had_skills_field = object.get("skills").is_some();
        let legacy_skill = object
            .get("skill")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let mut after_skills = Vec::new();
        let mut mapped = Map::new();
        let mut dropped = Vec::new();
        for name in &before_skills {
            if let Some(into) = consolidated_map.get(name) {
                mapped.insert(name.clone(), json!(into));
                if !after_skills.contains(into) {
                    after_skills.push(into.clone());
                }
            } else if pruned_names.contains(name) {
                dropped.push(json!(name));
            } else if !after_skills.contains(name) {
                after_skills.push(name.clone());
            }
        }
        let mut after_legacy = legacy_skill.clone();
        if let Some(skill) = legacy_skill.as_deref() {
            if let Some(into) = consolidated_map.get(skill) {
                mapped.insert(skill.to_owned(), json!(into));
                after_legacy = Some(into.clone());
            } else if pruned_names.contains(skill) {
                dropped.push(json!(skill));
                after_legacy = None;
            }
        }
        let changed = after_skills != before_skills || after_legacy != legacy_skill;
        if !changed {
            continue;
        }
        if had_skills_field {
            object.insert("skills".into(), json!(after_skills));
        }
        match after_legacy {
            Some(skill) => {
                object.insert("skill".into(), json!(skill));
            }
            None => {
                object.remove("skill");
            }
        }
        rewrites.push(json!({
            "job_id": job_id,
            "job_name": job_name,
            "before": before_skills,
            "after": after_skills,
            "mapped": Value::Object(mapped),
            "dropped": dropped,
        }));
        jobs_updated += 1;
    }
    if jobs_updated > 0 {
        write_jobs_document(profile, &document);
    }
    json!({
        "rewrites": rewrites,
        "jobs_updated": jobs_updated,
        "jobs_scanned": jobs_scanned,
    })
}

// ── Per-run reports ──────────────────────────────────────────────────────────────────────────

pub fn reports_root(profile: &Path) -> PathBuf {
    profile.join("logs").join("curator")
}

fn by_name(report: &[Map<String, Value>]) -> BTreeMap<String, Map<String, Value>> {
    report
        .iter()
        .filter_map(|row| Some((row.get("name")?.as_str()?.to_owned(), row.clone())))
        .collect()
}

fn write_file_best_effort(path: &Path, content: &str) -> bool {
    if fs::write(path, content).is_ok() {
        true
    } else {
        let _ = fs::remove_file(path);
        false
    }
}

fn reason_suffix(entry: &Value) -> String {
    entry
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map(|reason| format!(" — {reason}"))
        .unwrap_or_default()
}

fn render_report_markdown(payload: &Value) -> String {
    let counts = payload.get("counts").cloned().unwrap_or(Value::Null);
    let auto = payload
        .get("auto_transitions")
        .cloned()
        .unwrap_or(Value::Null);
    let tool_counts = payload
        .get("tool_call_counts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let duration = payload
        .get("duration_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(0.0) as i64;
    let mins = duration / 60;
    let secs = duration % 60;
    let duration_label = if mins > 0 {
        format!("{mins}m {secs}s")
    } else {
        format!("{secs}s")
    };
    let mut lines = vec![
        format!(
            "# Curator run — {}\n",
            payload
                .get("started_at")
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
        format!(
            "Model: `{}` via `{}`  ·  Duration: {}  ·  Agent-created skills: {} → {} ({:+})\n",
            payload
                .get("model")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("(not resolved)"),
            payload
                .get("provider")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("(not resolved)"),
            duration_label,
            counts.get("before").and_then(Value::as_i64).unwrap_or(0),
            counts.get("after").and_then(Value::as_i64).unwrap_or(0),
            counts.get("delta").and_then(Value::as_i64).unwrap_or(0),
        ),
    ];
    if let Some(error) = payload
        .get("llm_error")
        .and_then(Value::as_str)
        .filter(|error| !error.is_empty())
    {
        lines.push(format!("> ⚠ LLM pass error: `{error}`\n"));
    }
    lines.extend([
        "## Auto-transitions (pure, no LLM)\n".to_owned(),
        format!(
            "- checked: {}",
            auto.get("checked").and_then(Value::as_i64).unwrap_or(0)
        ),
        format!(
            "- marked stale: {}",
            auto.get("marked_stale")
                .and_then(Value::as_i64)
                .unwrap_or(0)
        ),
        format!(
            "- archived (no LLM, pure time-based staleness): {}",
            auto.get("archived").and_then(Value::as_i64).unwrap_or(0)
        ),
        format!(
            "- reactivated: {}",
            auto.get("reactivated").and_then(Value::as_i64).unwrap_or(0)
        ),
        String::new(),
        "## LLM consolidation pass\n".to_owned(),
        format!(
            "- tool calls: **{}** (by name: {})",
            counts
                .get("tool_calls_total")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            if tool_counts.is_empty() {
                "none".to_owned()
            } else {
                tool_counts
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ),
        format!(
            "- consolidated into umbrellas: **{}**",
            counts
                .get("consolidated_this_run")
                .and_then(Value::as_i64)
                .unwrap_or(0)
        ),
        format!(
            "- pruned (archived for staleness): **{}**",
            counts
                .get("pruned_this_run")
                .and_then(Value::as_i64)
                .unwrap_or(0)
        ),
        format!(
            "- new skills this run: **{}**",
            counts
                .get("added_this_run")
                .and_then(Value::as_i64)
                .unwrap_or(0)
        ),
        format!(
            "- state transitions (active ↔ stale ↔ archived): **{}**\n",
            counts
                .get("state_transitions")
                .and_then(Value::as_i64)
                .unwrap_or(0)
        ),
    ]);
    if let Some(items) = payload
        .get("consolidated")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
    {
        lines.push(format!(
            "### Consolidated into umbrella skills ({})\n",
            items.len()
        ));
        lines.push("_These skills were **absorbed into another skill** during this run — their content still lives, just under a different name. The original directory was moved to `~/.hermes/skills/.archive/` for safety and can be restored via `hermes curator restore <name>` if the consolidation was wrong._\n".to_owned());
        for entry in items.iter().take(50) {
            let mut line = format!(
                "- `{}` → merged into `{}`{}",
                entry.get("name").and_then(Value::as_str).unwrap_or("?"),
                entry.get("into").and_then(Value::as_str).unwrap_or("?"),
                reason_suffix(entry)
            );
            if let Some(claimed) = entry.get("model_claimed_into").and_then(Value::as_str) {
                line.push_str(&format!(
                    "\n  ⚠ The curator's summary named `{claimed}` as the umbrella but that skill doesn't exist post-run; showing the tool-call audit's finding instead."
                ));
            }
            lines.push(line);
        }
        if items.len() > 50 {
            lines.push(format!(
                "- … and {} more (see `run.json`)",
                items.len() - 50
            ));
        }
        lines.push(String::new());
    }
    if let Some(items) = payload
        .get("pruned")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
    {
        lines.push(format!(
            "### Pruned — archived for staleness ({})\n",
            items.len()
        ));
        lines.push("_These skills were archived without being merged into an umbrella (e.g. stale, unused, or judged irrelevant). Directories live under `~/.hermes/skills/.archive/`. Restore any via `hermes curator restore <name>`._\n".to_owned());
        for entry in items.iter().take(50) {
            lines.push(format!(
                "- `{}`{}",
                entry.get("name").and_then(Value::as_str).unwrap_or("?"),
                reason_suffix(entry)
            ));
        }
        if items.len() > 50 {
            lines.push(format!(
                "- … and {} more (see `run.json`)",
                items.len() - 50
            ));
        }
        lines.push(String::new());
    }
    if let Some(items) = payload
        .get("added")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
    {
        lines.push(format!("### New skills this run ({})\n", items.len()));
        lines.push("_Usually these are new class-level umbrellas created via `skill_manage action=create`._\n".to_owned());
        for item in items {
            if let Some(name) = item.as_str() {
                lines.push(format!("- `{name}`"));
            }
        }
        lines.push(String::new());
    }
    if let Some(items) = payload
        .get("state_transitions")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
    {
        lines.push(format!("### State transitions ({})\n", items.len()));
        for transition in items {
            lines.push(format!(
                "- `{}`: {} → {}",
                transition
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("?"),
                transition
                    .get("from")
                    .and_then(Value::as_str)
                    .unwrap_or("?"),
                transition.get("to").and_then(Value::as_str).unwrap_or("?"),
            ));
        }
        lines.push(String::new());
    }
    if let Some(rewrites) = payload
        .get("cron_rewrites")
        .and_then(|value| value.get("rewrites"))
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
    {
        lines.push(format!(
            "### Cron job skill references rewritten ({})\n",
            rewrites.len()
        ));
        for entry in rewrites.iter().take(25) {
            let name = entry
                .get("job_name")
                .or_else(|| entry.get("job_id"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            lines.push(format!(
                "- `{name}`: {} → {}",
                entry
                    .get("before")
                    .and_then(Value::as_array)
                    .map(|items| items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", "))
                    .unwrap_or_default(),
                entry
                    .get("after")
                    .and_then(Value::as_array)
                    .map(|items| items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", "))
                    .unwrap_or_default(),
            ));
        }
        if rewrites.len() > 25 {
            lines.push(format!(
                "- … and {} more (see `cron_rewrites.json`)",
                rewrites.len() - 25
            ));
        }
        lines.push(String::new());
    }
    let final_text = payload
        .get("llm_final")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !final_text.is_empty() {
        lines.push("## LLM final summary\n".to_owned());
        lines.push(final_text.to_owned());
        lines.push(String::new());
    } else if payload
        .get("llm_error")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
        && let Some(summary) = payload
            .get("llm_summary")
            .and_then(Value::as_str)
            .filter(|summary| !summary.is_empty())
    {
        lines.push("## LLM summary\n".to_owned());
        lines.push(summary.to_owned());
        lines.push(String::new());
    }
    lines.extend([
        "## Recovery\n".to_owned(),
        "- Restore an archived skill: `hermes curator restore <name>`".to_owned(),
        "- All archives live under `~/.hermes/skills/.archive/` and are recoverable by `mv`"
            .to_owned(),
        "- See `run.json` in this directory for the full machine-readable record.".to_owned(),
        String::new(),
    ]);
    lines.join("\n")
}

#[allow(clippy::too_many_arguments)]
pub fn write_run_report(
    profile: &Path,
    started_at: DateTime<Utc>,
    elapsed_seconds: f64,
    auto_counts: &Map<String, Value>,
    before_report: &[Map<String, Value>],
    before_names: &BTreeSet<String>,
    after_report: &[Map<String, Value>],
    llm_meta: &LlmReviewMeta,
) -> Option<PathBuf> {
    let root = reports_root(profile);
    if fs::create_dir_all(&root).is_err() {
        return None;
    }
    let stamp = started_at.format("%Y%m%d-%H%M%S").to_string();
    let mut run_dir = root.join(&stamp);
    let mut suffix = 1usize;
    while run_dir.exists() {
        suffix += 1;
        run_dir = root.join(format!("{stamp}-{suffix}"));
    }
    if fs::create_dir(&run_dir).is_err() {
        return None;
    }
    let tool_calls: Vec<Value> = llm_meta
        .tool_calls
        .iter()
        .map(|call| json!({"name": call.name, "arguments": call.arguments}))
        .collect();
    let after_by_name = by_name(after_report);
    let before_by_name = by_name(before_report);
    let after_names: BTreeSet<String> = after_by_name.keys().cloned().collect();
    let diff = diff_and_classify(
        before_names,
        &after_names,
        &tool_calls,
        &llm_meta.final_response,
    );
    let mut transitions = Vec::new();
    for name in diff.after_names.intersection(before_names) {
        let before_state = before_by_name
            .get(name)
            .and_then(|row| row.get("state"))
            .and_then(Value::as_str);
        let after_state = after_by_name
            .get(name)
            .and_then(|row| row.get("state"))
            .and_then(Value::as_str);
        if let (Some(from), Some(to)) = (before_state, after_state)
            && from != to
        {
            transitions.push(json!({"name": name, "from": from, "to": to}));
        }
    }
    let mut tool_call_counts = Map::new();
    for call in &llm_meta.tool_calls {
        let name = if call.name.is_empty() {
            "unknown"
        } else {
            &call.name
        };
        let next = tool_call_counts
            .get(name)
            .and_then(Value::as_i64)
            .unwrap_or(0)
            + 1;
        tool_call_counts.insert(name.to_owned(), json!(next));
    }
    let cron_rewrites = rewrite_cron_refs(profile, &diff.consolidated, &diff.pruned);
    let jobs_updated = cron_rewrites
        .get("jobs_updated")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tool_calls_total = llm_meta.tool_calls.len() as i64;
    let payload = json!({
        "started_at": started_at.to_rfc3339_opts(SecondsFormat::Micros, true),
        "duration_seconds": (elapsed_seconds * 100.0).round() / 100.0,
        "model": llm_meta.model,
        "provider": llm_meta.provider,
        "auto_transitions": Value::Object(auto_counts.clone()),
        "counts": {
            "before": before_names.len() as i64,
            "after": diff.after_names.len() as i64,
            "delta": diff.after_names.len() as i64 - before_names.len() as i64,
            "archived_this_run": diff.removed.len() as i64,
            "added_this_run": diff.added.len() as i64,
            "consolidated_this_run": diff.consolidated.len() as i64,
            "pruned_this_run": diff.pruned.len() as i64,
            "state_transitions": transitions.len() as i64,
            "cron_jobs_rewritten": jobs_updated,
            "tool_calls_total": tool_calls_total,
        },
        "tool_call_counts": Value::Object(tool_call_counts),
        "archived": diff.removed,
        "consolidated": diff.consolidated,
        "pruned": diff.pruned,
        "pruned_names": diff.pruned.iter().filter_map(|entry| entry.get("name").cloned()).collect::<Vec<_>>(),
        "added": diff.added,
        "state_transitions": transitions,
        "cron_rewrites": cron_rewrites,
        "llm_final": llm_meta.final_response,
        "llm_summary": llm_meta.summary,
        "llm_error": llm_meta.error,
        "tool_calls": tool_calls,
    });
    let run_json = serde_json::to_string_pretty(&payload).ok()?;
    if !write_file_best_effort(&run_dir.join("run.json"), &format!("{run_json}\n")) {
        let _ = fs::remove_dir_all(&run_dir);
        return None;
    }
    let markdown = render_report_markdown(&payload);
    if !write_file_best_effort(&run_dir.join("REPORT.md"), &markdown) {
        let _ = fs::remove_dir_all(&run_dir);
        return None;
    }
    if jobs_updated > 0
        && let Ok(rendered) = serde_json::to_string_pretty(&cron_rewrites)
    {
        let _ = write_file_best_effort(
            &run_dir.join("cron_rewrites.json"),
            &format!("{rendered}\n"),
        );
    }
    Some(run_dir)
}

// ── Orchestrator ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default)]
pub struct CuratorRunOptions {
    pub dry_run: bool,
    /// `None` reads `curator.consolidate` (off by default: prune-only).
    pub consolidate: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct CuratorRunResult {
    pub started_at: String,
    pub auto_transitions: Map<String, Value>,
    pub summary_so_far: String,
    pub final_summary: String,
    pub llm_meta: LlmReviewMeta,
    pub report_dir: Option<PathBuf>,
    pub snapshot: Option<PathBuf>,
    /// True when the LLM/report phase was handed to a background spawner; `final_summary` and
    /// `report_dir` stay empty until that phase finishes and writes `.curator_state`.
    pub background: bool,
}

fn rename_summary(
    before_names: &BTreeSet<String>,
    after_report: &[Map<String, Value>],
    tool_calls: &[Value],
    model_final: &str,
) -> String {
    let after_names: BTreeSet<String> = by_name(after_report).keys().cloned().collect();
    if before_names.difference(&after_names).next().is_none() {
        return String::new();
    }
    let diff = diff_and_classify(before_names, &after_names, tool_calls, model_final);
    let total = diff.consolidated.len() + diff.pruned.len();
    let mut lines = vec![format!("archived {total} skill(s):")];
    let mut entries: Vec<String> = diff
        .consolidated
        .iter()
        .map(|entry| {
            format!(
                "  • {} → {}",
                entry.get("name").and_then(Value::as_str).unwrap_or("?"),
                entry.get("into").and_then(Value::as_str).unwrap_or("?")
            )
        })
        .collect();
    entries.extend(diff.pruned.iter().map(|entry| {
        format!(
            "  • {} — pruned (stale)",
            entry.get("name").and_then(Value::as_str).unwrap_or("?")
        )
    }));
    lines.extend(entries.iter().take(10).cloned());
    if total > 10 {
        lines.push(format!("  … and {} more", total - 10));
    }
    lines.push("full report: hermes curator status".to_owned());
    let mut umbrellas: Vec<String> = diff
        .consolidated
        .iter()
        .filter_map(|entry| entry.get("into").and_then(Value::as_str).map(str::to_owned))
        .collect();
    umbrellas.sort();
    umbrellas.dedup();
    if let Some(first) = umbrellas.first() {
        lines.push(format!(
            "keep an umbrella stable: hermes curator pin {first}"
        ));
    }
    lines.join("\n")
}

fn run_runner(runner: &dyn CuratorReviewRunner, request: &CuratorReviewRequest) -> LlmReviewMeta {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runner.run_review(request))) {
        Ok(meta) => meta,
        Err(_) => LlmReviewMeta::failed("review runner panicked"),
    }
}

struct PreparedCuratorRun {
    start: DateTime<Utc>,
    dry_run: bool,
    consolidate: bool,
    counts: Map<String, Value>,
    auto_summary: String,
    prefix: &'static str,
    before_report: Vec<Map<String, Value>>,
    before_names: BTreeSet<String>,
    snapshot: Option<PathBuf>,
}

fn prepare_curator_run(profile: &Path, options: &CuratorRunOptions) -> PreparedCuratorRun {
    let consolidate = options
        .consolidate
        .unwrap_or_else(|| get_consolidate(profile));
    let start = Utc::now();
    let snapshot = if options.dry_run {
        None
    } else if consolidate {
        curator_backup::snapshot_skills(profile, "pre-curator-run")
    } else {
        let _ = curator_backup::prune_old_snapshots(profile);
        None
    };
    let counts = if options.dry_run {
        let mut counts = Map::new();
        counts.insert(
            "checked".into(),
            json!(skill_usage::curated_report(profile).len()),
        );
        counts.insert("marked_stale".into(), json!(0));
        counts.insert("archived".into(), json!(0));
        counts.insert("reactivated".into(), json!(0));
        counts
    } else {
        apply_automatic_transitions(profile, Some(start))
    };
    let auto_summary = [
        ("marked_stale", "marked stale"),
        ("archived", "archived"),
        ("reactivated", "reactivated"),
    ]
    .into_iter()
    .filter_map(|(key, label)| {
        let count = counts.get(key).and_then(Value::as_i64).unwrap_or(0);
        (count > 0).then(|| format!("{count} {label}"))
    })
    .collect::<Vec<_>>();
    let auto_summary = if auto_summary.is_empty() {
        "no changes".to_owned()
    } else {
        auto_summary.join(", ")
    };
    let prefix = if options.dry_run {
        "dry-run auto: "
    } else {
        "auto: "
    };
    let mut state = load_state(profile);
    if let Some(object) = state.as_object_mut() {
        object.insert(
            "last_run_summary".into(),
            json!(format!("{prefix}{auto_summary}")),
        );
        if !options.dry_run {
            object.insert(
                "last_run_at".into(),
                json!(start.to_rfc3339_opts(SecondsFormat::Micros, true)),
            );
            let run_count = object.get("run_count").and_then(Value::as_i64).unwrap_or(0) + 1;
            object.insert("run_count".into(), json!(run_count));
        }
    }
    save_state(profile, &state);
    let before_report = skill_usage::curated_report(profile);
    let before_names: BTreeSet<String> = by_name(&before_report).keys().cloned().collect();
    PreparedCuratorRun {
        start,
        dry_run: options.dry_run,
        consolidate,
        counts,
        auto_summary,
        prefix,
        before_report,
        before_names,
        snapshot,
    }
}

fn finish_curator_run(
    profile: &Path,
    prepared: PreparedCuratorRun,
    runner: Option<&dyn CuratorReviewRunner>,
) -> CuratorRunResult {
    let PreparedCuratorRun {
        start,
        dry_run,
        consolidate,
        counts,
        auto_summary,
        prefix,
        before_report,
        before_names,
        snapshot,
    } = prepared;
    let (final_summary, llm_meta) = if consolidate {
        let candidates = candidate_report(profile);
        let candidate_list = render_candidate_list(profile);
        if candidate_list.contains("No agent-created skills") {
            (
                format!("{prefix}{auto_summary}; llm: skipped (no candidates)"),
                LlmReviewMeta::skipped("skipped (no candidates)"),
            )
        } else {
            let prompt = format!(
                "{}\n\n{candidate_list}",
                CURATOR_REVIEW_PROMPT
                    .replace("{desc_limit}", &skill_desc_limit(profile).to_string())
            );
            let prompt = if dry_run {
                format!("{CURATOR_DRY_RUN_BANNER}\n\n{prompt}")
            } else {
                prompt
            };
            let meta = match runner {
                Some(runner) => run_runner(
                    runner,
                    &CuratorReviewRequest {
                        profile: profile.to_path_buf(),
                        prompt,
                        candidates: candidates.into_iter().map(Value::Object).collect(),
                        dry_run,
                    },
                ),
                None => LlmReviewMeta::failed("no curator review runner configured"),
            };
            (
                format!("{prefix}{auto_summary}; llm: {}", meta.summary),
                meta,
            )
        }
    } else {
        (
            format!("{prefix}{auto_summary}; llm: skipped (consolidation off)"),
            LlmReviewMeta::skipped("skipped (consolidation off)"),
        )
    };
    let elapsed = (Utc::now() - start).num_milliseconds() as f64 / 1000.0;
    let after_report = skill_usage::curated_report(profile);
    let report_dir = write_run_report(
        profile,
        start,
        elapsed,
        &counts,
        &before_report,
        &before_names,
        &after_report,
        &llm_meta,
    );
    let mut final_summary = final_summary;
    let tool_calls: Vec<Value> = llm_meta
        .tool_calls
        .iter()
        .map(ToolCallRecord::to_json)
        .collect();
    let rename = rename_summary(
        &before_names,
        &after_report,
        &tool_calls,
        &llm_meta.final_response,
    );
    if !rename.is_empty() {
        final_summary = format!("{final_summary}\n{rename}");
    }
    let mut state = load_state(profile);
    if let Some(object) = state.as_object_mut() {
        object.insert("last_run_duration_seconds".into(), json!(elapsed));
        object.insert("last_run_summary".into(), json!(final_summary));
        if let Some(report_dir) = &report_dir {
            object.insert(
                "last_report_path".into(),
                json!(report_dir.display().to_string()),
            );
        }
    }
    save_state(profile, &state);
    CuratorRunResult {
        started_at: start.to_rfc3339_opts(SecondsFormat::Micros, true),
        auto_transitions: counts,
        summary_so_far: auto_summary,
        final_summary,
        llm_meta,
        report_dir,
        snapshot,
        background: false,
    }
}

/// Execute one curator review pass: automatic transitions (no LLM), optional consolidation pass
/// through the injected runner, `.curator_state` update and per-run report files.
pub fn run_curator_review(
    profile: &Path,
    options: &CuratorRunOptions,
    runner: Option<&dyn CuratorReviewRunner>,
) -> CuratorRunResult {
    let prepared = prepare_curator_run(profile, options);
    finish_curator_run(profile, prepared, runner)
}

/// Execute the deterministic half of a curator pass synchronously, then hand the LLM/report
/// phase to `spawner` and return immediately (upstream `run_curator_review(synchronous=False)`).
/// `.curator_state` already records the automatic transitions + `run_count`; the background phase
/// writes the report and final summary when it finishes.
pub fn run_curator_review_background(
    profile: &Path,
    options: &CuratorRunOptions,
    runner: Option<Arc<dyn CuratorReviewRunner>>,
    spawner: &dyn CuratorBackgroundSpawner,
) -> CuratorRunResult {
    let prepared = prepare_curator_run(profile, options);
    let started_at = prepared.start.to_rfc3339_opts(SecondsFormat::Micros, true);
    let counts = prepared.counts.clone();
    let summary_so_far = prepared.auto_summary.clone();
    let snapshot = prepared.snapshot.clone();
    let profile = profile.to_path_buf();
    spawner.spawn(
        "curator-review",
        Box::new(move || {
            let _ = finish_curator_run(&profile, prepared, runner.as_deref());
        }),
    );
    CuratorRunResult {
        started_at,
        auto_transitions: counts,
        summary_so_far,
        final_summary: String::new(),
        llm_meta: LlmReviewMeta::skipped("running in background"),
        report_dir: None,
        snapshot,
        background: true,
    }
}
