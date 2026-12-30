//! Model-facing `cronjob_manage` tool.
//!
//! Ports upstream `tools/cronjob_tools.py` (plus the argument normalization and result shaping in
//! `cron/job_args.py` and the storage rules in `cron/jobs.py`) over the selected profile's
//! `cron/jobs.json`. One compressed, action-oriented tool creates/lists/updates/pauses/resumes/
//! removes/runs/cancels jobs. The profile store is read and written under the upstream jobs lock
//! (`.jobs.lock`) with atomic replacement.
//!
//! Gaps specific to this port: manual `run` queues the job for the Rust scheduler's next tick
//! instead of firing an in-process agent turn, and session-context features (origin capture from
//! chat contextvars, Bot Chat/Inbox routing) only see process environment variables. The opt-in
//! `hermes cron daemon` executes non-local targets through the configured platform bridge.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{
    DateTime, Duration, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc,
};
use chrono_tz::Tz;
use regex::Regex;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use hermes_config::model::ModelConfig;
use hermes_runtime::cron_expression::CronExpression;
use hermes_runtime::cron_planning::next_interval;

use crate::profile_config;
use crate::redact::redact_sensitive_text;

pub const TOOL: &str = "cronjob_manage";

const ONESHOT_GRACE_SECONDS: i64 = 120;
const JOBS_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const NOT_RUNNABLE_ERROR: &str = "Job is paused/disabled; resume it before running.";
const EMPTY_PAYLOAD_ERROR: &str = "Cron job has nothing to run: the prompt is blank and no script or skill(s) are set. Provide a prompt, a script, or at least one skill.";
const NO_AGENT_WITHOUT_SCRIPT_ERROR: &str = "no_agent=True requires a script — with no agent and no script there is nothing for the job to run.";

static PROCESS_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static LOCK_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Serialize a jobs.json load -> modify -> save critical section (upstream `_jobs_lock`).
fn with_jobs_lock<T>(root: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    if LOCK_DEPTH.get() > 0 {
        LOCK_DEPTH.set(LOCK_DEPTH.get() + 1);
        let result = f();
        LOCK_DEPTH.set(LOCK_DEPTH.get() - 1);
        return result;
    }
    let _guard = PROCESS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    LOCK_DEPTH.set(1);
    let cron_dir = root.join("cron");
    let lock_file = fs::create_dir_all(&cron_dir)
        .and_then(|()| {
            fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(cron_dir.join(".jobs.lock"))
        })
        .ok()
        .and_then(|file| {
            let deadline = std::time::Instant::now() + JOBS_LOCK_TIMEOUT;
            loop {
                match file.try_lock() {
                    Ok(()) => return Some(file),
                    Err(std::fs::TryLockError::WouldBlock) => {}
                    Err(std::fs::TryLockError::Error(_)) => return None,
                }
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        });
    let result = f();
    LOCK_DEPTH.set(0);
    if let Some(file) = lock_file {
        let _ = file.unlock();
    }
    result
}

fn jobs_path(root: &Path) -> PathBuf {
    root.join("cron").join("jobs.json")
}

fn jobs_mut(store: &mut Value) -> Result<&mut Vec<Value>> {
    match store {
        Value::Array(jobs) => Ok(jobs),
        Value::Object(root) => {
            if !root.contains_key("jobs") {
                root.insert("jobs".into(), Value::Array(Vec::new()));
            }
            match root.get_mut("jobs") {
                Some(Value::Array(jobs)) => Ok(jobs),
                Some(_) => bail!("cron jobs field must be an array"),
                None => unreachable!(),
            }
        }
        _ => bail!("cron jobs file must contain an object or array"),
    }
}

fn read_store_raw(root: &Path) -> Result<Option<Value>> {
    let cron_dir = root.join("cron");
    let dir_metadata = match fs::symlink_metadata(&cron_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("inspect profile cron directory"),
    };
    ensure!(
        dir_metadata.file_type().is_dir(),
        "profile cron path must be a real directory"
    );
    let path = cron_dir.join("jobs.json");
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("inspect cron jobs file"),
    };
    ensure!(
        metadata.file_type().is_file(),
        "cron jobs file must be a regular file"
    );
    let data: Value = serde_json::from_slice(&fs::read(&path).context("read cron jobs file")?)
        .context("parse cron jobs file")?;
    Ok(Some(data))
}

fn load_jobs(root: &Path) -> Result<Vec<Value>> {
    let Some(data) = read_store_raw(root)? else {
        return Ok(Vec::new());
    };
    let jobs = match data {
        Value::Array(jobs) => jobs,
        Value::Object(mut object) => match object.remove("jobs") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(jobs)) => jobs,
            Some(Value::Object(entries)) => entries
                .into_iter()
                .filter_map(|(key, mut value)| {
                    let object = value.as_object_mut()?;
                    if object.get("id").is_none_or(Value::is_null) {
                        object.insert("id".into(), Value::String(key));
                    }
                    Some(value)
                })
                .collect(),
            Some(_) => anyhow::bail!("cron jobs field must be an array"),
        },
        _ => anyhow::bail!("cron jobs file must contain an object or array"),
    };
    Ok(jobs.into_iter().filter(Value::is_object).collect())
}

fn load_for_create(root: &Path) -> Result<Value> {
    let cron = root.join("cron");
    fs::create_dir_all(&cron).context("create profile cron directory")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&cron, fs::Permissions::from_mode(0o700));
    }
    let path = jobs_path(root);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.file_type().is_file() {
                bail!("cron jobs file must be a regular file");
            }
            serde_json::from_slice(&fs::read(&path).context("read cron jobs file")?)
                .context("parse cron jobs file")
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(json!({"jobs": []})),
        Err(error) => Err(error).context("inspect cron jobs file"),
    }
}

fn save_store(root: &Path, store: &Value) -> Result<()> {
    use hermes_runtime::cron_store_health;
    let cron_dir = root.join("cron");
    with_jobs_lock(root, || {
        let write = (|| -> std::io::Result<()> {
            let path = jobs_path(root);
            let mut temporary = tempfile::NamedTempFile::new_in(&cron_dir)?;
            serde_json::to_writer_pretty(&mut temporary, store).map_err(std::io::Error::other)?;
            temporary.as_file_mut().write_all(b"\n")?;
            temporary.as_file().sync_all()?;
            temporary.persist(&path).map_err(|error| error.error)?;
            Ok(())
        })();
        match write {
            Ok(()) => {
                let _ = cron_store_health::note_writable(&cron_dir, cron_store_health::epoch_now());
                Ok(())
            }
            Err(error) => {
                if cron_store_health::is_unwritable_error(&error) {
                    cron_store_health::note_write_error(
                        &cron_dir,
                        &error,
                        "write",
                        &[],
                        cron_store_health::epoch_now(),
                        cron_store_health::monotonic_now(),
                    );
                }
                Err(error).context("write cron jobs file")
            }
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolveFailure {
    Ambiguous {
        reference: String,
        matches: Vec<Value>,
        ids: Vec<String>,
    },
}

fn resolve_job_index(
    jobs: &[Value],
    reference: &str,
) -> std::result::Result<Option<usize>, ResolveFailure> {
    if reference.is_empty() {
        return Ok(None);
    }
    if let Some(index) = jobs
        .iter()
        .position(|job| job.get("id").and_then(Value::as_str) == Some(reference))
    {
        return Ok(Some(index));
    }
    let lower = reference.to_lowercase();
    let matches = jobs
        .iter()
        .enumerate()
        .filter(|(_, job)| {
            job.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.to_lowercase() == lower)
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Ok(None),
        [index] => Ok(Some(*index)),
        many => {
            let normalized: Vec<Value> = many
                .iter()
                .map(|index| normalize_job_record(jobs[*index].clone()))
                .collect();
            let ids = normalized
                .iter()
                .map(|job| text(job.get("id")).unwrap_or_else(|| "?".to_owned()))
                .collect::<Vec<_>>();
            let formatted_matches = normalized
                .iter()
                .map(|job| {
                    json!({
                        "id": text(job.get("id")).unwrap_or_else(|| "?".to_owned()),
                        "name": job.get("name").cloned().unwrap_or(Value::Null),
                        "schedule": job.get("schedule_display").cloned().unwrap_or(Value::Null),
                        "next_run_at": job.get("next_run_at").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect::<Vec<_>>();
            Err(ResolveFailure::Ambiguous {
                reference: reference.to_owned(),
                matches: formatted_matches,
                ids,
            })
        }
    }
}

fn text(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Null) | None => None,
        Some(other) => Some(other.to_string().trim_matches('"').to_owned()),
    }
}

fn coerced_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string().trim_matches('"').to_owned(),
    }
}

fn optional_text(value: Option<&Value>) -> Option<String> {
    text(value)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn normalize_optional_value(value: Option<&Value>, strip_trailing_slash: bool) -> Option<String> {
    let value = value?;
    if value.is_null() {
        return None;
    }
    let mut text = coerced_text(Some(value)).trim().to_owned();
    if strip_trailing_slash {
        while text.ends_with('/') {
            text.pop();
        }
    }
    (!text.is_empty()).then_some(text)
}

fn py_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn display_home(root: &Path) -> String {
    let shown = root.display().to_string();
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && shown.starts_with(&home) => {
            format!("~{}", &shown[home.len()..])
        }
        _ => shown,
    }
}

fn canonical_skills(skill: Option<&Value>, skills: Option<&Value>) -> Vec<String> {
    let raw_items: Vec<&Value> = match skills {
        Some(Value::Null) | None => skill
            .filter(|value| !value.is_null() && py_truthy(Some(value)))
            .into_iter()
            .collect(),
        Some(Value::String(_)) => vec![skills.expect("string skills")],
        Some(Value::Array(items)) => items.iter().collect(),
        Some(other) => vec![other],
    };
    let mut normalized = Vec::new();
    for item in raw_items {
        let value = match item {
            Value::Null => String::new(),
            Value::String(text) => text.clone(),
            other => other.to_string().trim_matches('"').to_owned(),
        };
        let value = value.trim();
        if !value.is_empty() && !normalized.iter().any(|entry: &String| entry == value) {
            normalized.push(value.to_owned());
        }
    }
    normalized
}

fn skills_from_job(job: &Map<String, Value>) -> Vec<String> {
    let skill = job.get("skill");
    let skills = job.get("skills");
    canonical_skills(skill, skills)
}

fn apply_skill_fields(job: &mut Map<String, Value>) {
    let skills = skills_from_job(job);
    job.insert(
        "skill".into(),
        skills.first().cloned().map_or(Value::Null, Value::String),
    );
    job.insert(
        "skills".into(),
        Value::Array(skills.into_iter().map(Value::String).collect()),
    );
}

fn has_pause_marker(job: &Map<String, Value>) -> bool {
    coerced_text(job.get("state")).trim() == "paused"
        || job
            .get("paused_at")
            .is_some_and(|value| py_truthy(Some(value)))
}

fn effective_job_state(job: &Map<String, Value>) -> String {
    let stored = coerced_text(job.get("state")).trim().to_owned();
    if matches!(stored.as_str(), "completed" | "error") {
        return stored;
    }
    let enabled = match job.get("enabled") {
        None => true,
        Some(value) => py_truthy(Some(value)),
    };
    if !enabled {
        if has_pause_marker(job) || stored == "paused" || stored.is_empty() {
            "paused".to_owned()
        } else {
            stored
        }
    } else if stored == "paused"
        || job.get("paused_at").is_some_and(|v| py_truthy(Some(v)))
        || stored.is_empty()
    {
        "scheduled".to_owned()
    } else {
        stored
    }
}

fn is_terminal_job(job: &Map<String, Value>) -> bool {
    matches!(
        job.get("state").and_then(Value::as_str),
        Some("completed" | "error")
    )
}

fn is_recoverable_error_job(job: &Map<String, Value>) -> bool {
    job.get("state").and_then(Value::as_str) == Some("error")
        && matches!(
            job.get("schedule")
                .and_then(|schedule| schedule.get("kind"))
                .and_then(Value::as_str),
            Some("cron" | "interval")
        )
}

fn schedule_display_for_job(job: &Map<String, Value>) -> String {
    let display = coerced_text(job.get("schedule_display")).trim().to_owned();
    if !display.is_empty() {
        return display;
    }
    match job.get("schedule") {
        Some(Value::Object(schedule)) => {
            for key in ["display", "value", "expr", "run_at"] {
                let candidate = coerced_text(schedule.get(key)).trim().to_owned();
                if !candidate.is_empty() {
                    return candidate;
                }
            }
            "?".to_owned()
        }
        Some(Value::String(text)) if !text.trim().is_empty() => text.trim().to_owned(),
        Some(value) if !value.is_null() => value.to_string().trim_matches('"').to_owned(),
        _ => "?".to_owned(),
    }
}

fn normalize_job_record(value: Value) -> Value {
    let Some(mut object) = value.as_object().cloned() else {
        return value;
    };
    apply_skill_fields(&mut object);
    let job_id = {
        let coerced = coerced_text(object.get("id"));
        if coerced.is_empty() {
            "unknown".to_owned()
        } else {
            coerced
        }
    };
    object.insert("id".into(), Value::String(job_id.clone()));
    let prompt = coerced_text(object.get("prompt"));
    object.insert("prompt".into(), Value::String(prompt.clone()));
    let trimmed_name = coerced_text(object.get("name")).trim().to_owned();
    let name = if !trimmed_name.is_empty() {
        trimmed_name
    } else {
        let skills = skills_from_job(&object);
        let label = if !prompt.is_empty() {
            prompt.clone()
        } else if let Some(skill) = skills.first() {
            skill.clone()
        } else {
            let script = coerced_text(object.get("script"));
            let script = script.trim();
            if !script.is_empty() {
                script.to_owned()
            } else if !job_id.is_empty() {
                job_id.clone()
            } else {
                "cron job".to_owned()
            }
        };
        let short = label.chars().take(50).collect::<String>().trim().to_owned();
        if short.is_empty() {
            "cron job".to_owned()
        } else {
            short
        }
    };
    object.insert("name".into(), Value::String(name));
    let display = schedule_display_for_job(&object);
    object.insert("schedule_display".into(), Value::String(display));
    let state = effective_job_state(&object);
    object.insert("state".into(), Value::String(state));
    Value::Object(object)
}

fn repeat_display(job: &Map<String, Value>) -> String {
    let repeat = job.get("repeat").and_then(Value::as_object);
    let times = repeat.and_then(|rep| rep.get("times"));
    let completed = repeat
        .and_then(|rep| rep.get("completed"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    match times {
        None | Some(Value::Null) => "forever".to_owned(),
        Some(value) if value.as_i64() == Some(1) => {
            if completed == 0 {
                "once".to_owned()
            } else {
                "1/1".to_owned()
            }
        }
        Some(value) => {
            let times = value
                .as_i64()
                .map_or_else(|| value.to_string(), |n| n.to_string());
            if completed > 0 {
                format!("{completed}/{times}")
            } else {
                format!("{times} times")
            }
        }
    }
}

const FORMAT_JOB_OPTIONAL_KEYS: [&str; 10] = [
    "script",
    "reasoning_effort",
    "monitor_script",
    "monitor_url",
    "monitor_state",
    "no_agent",
    "enabled_toolsets",
    "workdir",
    "interpreter",
    "timezone",
];

fn format_job(job: &Value) -> Value {
    let normalized = normalize_job_record(job.clone());
    let object = normalized.as_object().expect("normalized object");
    let prompt = coerced_text(object.get("prompt"));
    let prompt_preview = if prompt.chars().count() > 100 {
        format!("{}...", prompt.chars().take(100).collect::<String>())
    } else {
        prompt.clone()
    };
    let skills = skills_from_job(object);
    let job_id = {
        let value = coerced_text(object.get("id"));
        if value.is_empty() {
            "unknown".to_owned()
        } else {
            value
        }
    };
    let name = text(object.get("name")).unwrap_or_default();
    let model = object.get("model").cloned().unwrap_or(Value::Null);
    let provider = object.get("provider").cloned().unwrap_or(Value::Null);
    let pinned = text(object.get("model")).is_some_and(|model| !model.trim().is_empty());
    let last_error = match object.get("last_error") {
        Some(Value::String(error)) if !error.is_empty() => {
            Value::String(redact_sensitive_text(error, true))
        }
        Some(value) if !value.is_null() => value.clone(),
        _ => Value::Null,
    };
    let mut result = Map::new();
    result.insert("job_id".into(), Value::String(job_id));
    result.insert("name".into(), Value::String(name));
    result.insert(
        "skill".into(),
        skills.first().cloned().map_or(Value::Null, Value::String),
    );
    result.insert(
        "skills".into(),
        Value::Array(skills.into_iter().map(Value::String).collect()),
    );
    result.insert("prompt_preview".into(), Value::String(prompt_preview));
    result.insert("model".into(), model);
    result.insert("provider".into(), provider);
    result.insert("pinned".into(), Value::Bool(pinned));
    result.insert(
        "base_url".into(),
        object.get("base_url").cloned().unwrap_or(Value::Null),
    );
    result.insert(
        "schedule".into(),
        Value::String(
            optional_text(object.get("schedule_display")).unwrap_or_else(|| "?".to_owned()),
        ),
    );
    result.insert("repeat".into(), Value::String(repeat_display(object)));
    result.insert(
        "deliver".into(),
        object
            .get("deliver")
            .cloned()
            .unwrap_or_else(|| Value::String("local".into())),
    );
    for key in [
        "next_run_at",
        "last_run_at",
        "last_status",
        "last_delivery_error",
        "last_delivery_unverified",
        "last_fire_error",
    ] {
        result.insert(key.into(), object.get(key).cloned().unwrap_or(Value::Null));
    }
    result.insert("last_error".into(), last_error);
    result.insert(
        "enabled".into(),
        object.get("enabled").cloned().unwrap_or(Value::Bool(true)),
    );
    result.insert("state".into(), Value::String(effective_job_state(object)));
    result.insert(
        "paused_at".into(),
        object.get("paused_at").cloned().unwrap_or(Value::Null),
    );
    result.insert(
        "paused_reason".into(),
        object.get("paused_reason").cloned().unwrap_or(Value::Null),
    );
    for key in FORMAT_JOB_OPTIONAL_KEYS {
        if py_truthy(object.get(key)) {
            if key == "no_agent" {
                result.insert(key.into(), Value::Bool(true));
            } else {
                result.insert(key.into(), object.get(key).cloned().unwrap_or(Value::Null));
            }
        }
    }
    let stored_refs: Vec<Value> = match object.get("context_from") {
        Some(Value::Array(items)) => items.clone(),
        Some(Value::String(ref_value)) if !ref_value.is_empty() => {
            vec![Value::String(ref_value.clone())]
        }
        _ => Vec::new(),
    };
    let is_self = |value: &Value| {
        let raw = coerced_text(Some(value));
        raw.trim().eq_ignore_ascii_case("self")
            || object
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| raw == id)
    };
    if stored_refs.iter().any(is_self) {
        result.insert("continuity".into(), Value::Bool(true));
    }
    let external_refs: Vec<Value> = stored_refs
        .into_iter()
        .filter(|value| !is_self(value))
        .collect();
    if !external_refs.is_empty() {
        result.insert("context_from".into(), Value::Array(external_refs));
    }
    if let Some(Value::Bool(flag)) = object.get("attach_to_session") {
        result.insert("attach_to_session".into(), Value::Bool(*flag));
    }
    Value::Object(result)
}

fn local_now(root: &Path) -> Result<(DateTime<FixedOffset>, Tz), String> {
    let source = profile_config::read_config(root)
        .map_err(|error| format!("read profile config: {error}"))?;
    let config = ModelConfig::parse(&source)
        .map_err(|error| format!("read profile model settings: {error}"))?;
    let zone = config
        .timezone
        .as_deref()
        .map(str::parse::<Tz>)
        .transpose()
        .map_err(|_| "profile timezone must be a valid IANA timezone".to_owned())?
        .unwrap_or(Tz::UTC);
    let now = Utc::now().with_timezone(&zone).fixed_offset();
    Ok((now, zone))
}

fn normalize_timezone(value: &str) -> Result<Option<String>, String> {
    let name = value.trim();
    if name.is_empty() {
        return Ok(None);
    }
    name.parse::<Tz>().map(|zone| Some(zone.name().to_owned())).map_err(|_| {
        format!(
            "Unknown timezone '{name}'. Use an IANA key from `zoneinfo.available_timezones()`, e.g. 'Asia/Hong_Kong'."
        )
    })
}

fn normalize_grace_minutes(value: &Value) -> Result<Option<i64>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Bool(_) => Err(
            "grace_minutes must be a whole number of minutes (0 = never catch up), not a boolean."
                .to_owned(),
        ),
        Value::String(raw) => {
            let text = raw.trim();
            if text.is_empty() {
                return Ok(None);
            }
            match text.parse::<i64>() {
                Ok(minutes) => check_grace_range(minutes),
                Err(_) => Err(format!(
                    "grace_minutes must be a whole number of minutes, not '{raw}'."
                )),
            }
        }
        Value::Number(number) => {
            if let Some(minutes) = number.as_i64() {
                return check_grace_range(minutes);
            }
            if let Some(float) = number.as_f64()
                && float == float.trunc()
                && float >= i64::MIN as f64
                && float <= i64::MAX as f64
            {
                check_grace_range(float as i64)
            } else {
                Err(format!(
                    "grace_minutes must be a whole number of minutes, not '{number}'."
                ))
            }
        }
        other => Err(format!(
            "grace_minutes must be a whole number of minutes, not '{other}'."
        )),
    }
}

fn check_grace_range(minutes: i64) -> Result<Option<i64>, String> {
    if !(0..=24 * 60).contains(&minutes) {
        return Err(format!(
            "grace_minutes must be between 0 and 1440 (0 = never catch up), got {minutes}."
        ));
    }
    Ok(Some(minutes))
}

fn validate_grace_for_kind(kind: &str, grace: Option<i64>) -> Result<(), String> {
    if grace.is_some() && kind != "cron" {
        return Err(format!(
            "grace_minutes only applies to cron schedules (a fixed wall clock that can be missed); this job's schedule kind is '{kind}'."
        ));
    }
    Ok(())
}

fn normalize_workdir(value: &str) -> Result<Option<String>, String> {
    let raw = value.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let expanded = if let Some(rest) = raw.strip_prefix("~/").or((raw == "~").then_some("")) {
        std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(rest))
            .unwrap_or_else(|| PathBuf::from(raw))
    } else {
        PathBuf::from(raw)
    };
    if !expanded.is_absolute() {
        return Err(format!(
            "Cron workdir must be an absolute path (got '{raw}'). Cron jobs run detached from any shell cwd, so relative paths are ambiguous."
        ));
    }
    let resolved = fs::canonicalize(&expanded)
        .map_err(|_| format!("Cron workdir does not exist: {}", expanded.display()))?;
    if !resolved.is_dir() {
        return Err(format!(
            "Cron workdir is not a directory: {}",
            resolved.display()
        ));
    }
    let stored = resolved.to_string_lossy().into_owned();
    let stored = match stored.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => rest.to_owned(),
        _ => stored,
    };
    Ok(Some(stored))
}

fn normalize_enabled_toolsets(value: Option<&Value>) -> Result<Value, String> {
    match value {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(Value::Array(items)) => Ok(Value::Array(
            items
                .iter()
                .map(|item| match item {
                    Value::String(text) => text.clone(),
                    other => other.to_string().trim_matches('"').to_owned(),
                })
                .map(|item| item.trim().to_owned())
                .filter(|item| !item.is_empty())
                .map(Value::String)
                .collect(),
        )),
        Some(_) => {
            Err("enabled_toolsets must be a list of toolset names (or [] for none).".to_owned())
        }
    }
}

fn normalize_repeat_value(value: &Value) -> Result<Option<i64>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Bool(flag) => Ok((*flag).then_some(1)),
        Value::Number(number) => {
            let Some(value) = number.as_i64() else {
                if let Some(float) = number.as_f64() {
                    let int = float as i64;
                    return Ok((int > 0).then_some(int));
                }
                return Err(format!(
                    "Invalid repeat value '{number}': use an integer, 'forever', or 'once'."
                ));
            };
            Ok((value > 0).then_some(value))
        }
        Value::String(raw) => {
            let lower = raw.trim().to_lowercase();
            if matches!(lower.as_str(), "forever" | "infinite" | "inf" | "none" | "") {
                return Ok(None);
            }
            if matches!(lower.as_str(), "once" | "one" | "1x") {
                return Ok(Some(1));
            }
            let Ok(value) = lower.parse::<i64>() else {
                return Err(format!(
                    "Invalid repeat value '{raw}': use an integer, 'forever', or 'once'."
                ));
            };
            Ok((value > 0).then_some(value))
        }
        other => Err(format!(
            "Invalid repeat value '{other}': use an integer, 'forever', or 'once'."
        )),
    }
}

fn normalize_context_from(value: Option<&Value>) -> Option<Vec<String>> {
    let items: Vec<&Value> = match value {
        Some(Value::String(_)) => vec![value.expect("string")],
        Some(Value::Array(items)) => items.iter().collect(),
        _ => Vec::new(),
    };
    let mut refs = Vec::new();
    for item in items {
        let raw = match item {
            Value::String(text) => text.clone(),
            Value::Null => String::new(),
            other => other.to_string().trim_matches('"').to_owned(),
        };
        let raw = raw.trim();
        if !raw.is_empty() {
            refs.push(raw.to_owned());
        }
    }
    (!refs.is_empty()).then_some(refs)
}

fn apply_continuity(context_from: Option<Value>, continuity: bool) -> Option<Vec<String>> {
    let mut refs = normalize_context_from(context_from.as_ref()).unwrap_or_default();
    let has_self = refs.iter().any(|entry| entry.eq_ignore_ascii_case("self"));
    if continuity && !has_self {
        refs.push("self".to_owned());
    } else if !continuity && has_self {
        refs.retain(|entry| !entry.eq_ignore_ascii_case("self"));
    }
    (!refs.is_empty()).then_some(refs)
}

fn parse_duration(text: &str) -> Result<i64, String> {
    let text = text.trim().to_lowercase();
    let split = text
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, unit) = text.split_at(split);
    let value: i64 = if digits.is_empty() {
        1
    } else {
        digits
            .parse()
            .map_err(|_| "duration number is too large".to_owned())?
    };
    let multiplier = match unit.trim() {
        "m" | "min" | "mins" | "minute" | "minutes" => 1,
        "h" | "hr" | "hrs" | "hour" | "hours" => 60,
        "d" | "day" | "days" => 1440,
        _ => {
            return Err(format!(
                "Invalid duration: '{text}'. Use format like '30m', '2h', '1d', or a bare unit like 'hour' (defaults to 1)."
            ));
        }
    };
    Ok(value * multiplier)
}

fn looks_like_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 10
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

fn parse_timestamp(text: &str, zone: Tz) -> Result<DateTime<FixedOffset>, String> {
    if let Ok(aware) = DateTime::parse_from_rfc3339(text) {
        return Ok(aware);
    }
    let naive = [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ]
    .iter()
    .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
    .or_else(|| {
        NaiveDate::parse_from_str(text, "%Y-%m-%d")
            .ok()
            .and_then(|date| date.and_hms_opt(0, 0, 0))
    })
    .ok_or_else(|| format!("Invalid timestamp '{text}'"))?;
    match zone.from_local_datetime(&naive) {
        LocalResult::Single(local) => Ok(local.fixed_offset()),
        LocalResult::Ambiguous(early, _) => Ok(early.fixed_offset()),
        LocalResult::None => Err(format!("timestamp '{text}' falls in a daylight-saving gap")),
    }
}

fn parse_clock_time(text: &str) -> Option<(u8, u8)> {
    let text = text.trim().to_lowercase().replace(' ', "");
    if text.is_empty() {
        return None;
    }
    if matches!(text.as_str(), "noon" | "midday") {
        return Some((12, 0));
    }
    if text == "midnight" {
        return Some((0, 0));
    }
    let (body, meridiem) = if let Some(body) = text.strip_suffix("am") {
        (body, Some("am"))
    } else if let Some(body) = text.strip_suffix("pm") {
        (body, Some("pm"))
    } else {
        (text.as_str(), None)
    };
    let (hour_text, minute_text) = body.split_once(':').unwrap_or((body, "0"));
    if minute_text.is_empty() || !minute_text.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let hour: u8 = hour_text.parse().ok()?;
    let minute: u8 = minute_text.parse().ok()?;
    let hour = match meridiem {
        Some(_) if !(1..=12).contains(&hour) => return None,
        Some("pm") => hour % 12 + 12,
        Some(_) => hour % 12,
        None => hour,
    };
    (hour <= 23 && minute <= 59).then_some((hour, minute))
}

fn weekday_cron(name: &str) -> Option<&'static str> {
    match name {
        "sunday" | "sun" => Some("0"),
        "monday" | "mon" => Some("1"),
        "tuesday" | "tue" | "tues" => Some("2"),
        "wednesday" | "wed" | "weds" => Some("3"),
        "thursday" | "thu" | "thur" | "thurs" => Some("4"),
        "friday" | "fri" => Some("5"),
        "saturday" | "sat" => Some("6"),
        _ => None,
    }
}

fn day_spec_cron(name: &str) -> Option<&'static str> {
    match name {
        "day" | "daily" | "everyday" => Some("*"),
        "weekday" | "weekdays" => Some("1-5"),
        "weekend" | "weekends" => Some("0,6"),
        _ => None,
    }
}

fn natural_every_to_cron(rest: &str) -> Option<String> {
    let tokens = rest
        .to_lowercase()
        .replace(',', " ")
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if tokens.is_empty() {
        return None;
    }
    let mut dow = day_spec_cron(&tokens[0]).map(str::to_owned);
    let mut index = 1;
    if dow.is_none() {
        let mut days = Vec::new();
        index = tokens.len();
        for (position, token) in tokens.iter().enumerate() {
            if token == "and" {
                continue;
            }
            let Some(mapped) = weekday_cron(token) else {
                index = position;
                break;
            };
            if !days.iter().any(|day| day == mapped) {
                days.push(mapped.to_owned());
            }
        }
        if days.is_empty() {
            return None;
        }
        dow = Some(days.join(","));
    }
    let mut time_tokens = &tokens[index..];
    if time_tokens.first().is_some_and(|token| token == "at") {
        time_tokens = &time_tokens[1..];
    }
    if time_tokens.is_empty() {
        return None;
    }
    let (hour, minute) = parse_clock_time(&time_tokens.join(" "))?;
    Some(format!(
        "{minute} {hour} * * {}",
        dow.unwrap_or_else(|| "*".to_owned())
    ))
}

fn parse_schedule(
    schedule: &str,
    now: DateTime<FixedOffset>,
    zone: Tz,
    profile_zone: Tz,
) -> Result<(Value, String, Option<DateTime<FixedOffset>>), String> {
    let original = schedule.trim();
    let lower = original.to_lowercase();
    let is_every = lower.starts_with("every ");
    let rest = if is_every {
        original[6..].trim()
    } else {
        lower.as_str()
    };
    if let Some(expression) = natural_every_to_cron(rest) {
        let cron = CronExpression::parse(&expression)
            .map_err(|error| format!("invalid natural-language schedule '{original}': {error}"))?;
        let next = cron
            .next_after(now, zone)
            .map_err(|error| format!("cannot compute the next run for '{original}': {error}"))?;
        return Ok((
            json!({"kind": "cron", "expr": expression, "display": original}),
            original.to_owned(),
            Some(next),
        ));
    }
    if is_every {
        let minutes = parse_duration(rest)?;
        let next =
            next_interval(now, None, minutes).ok_or_else(|| "interval overflow".to_owned())?;
        let display = format!("every {minutes}m");
        return Ok((
            json!({"kind": "interval", "minutes": minutes, "display": display}),
            display,
            Some(next),
        ));
    }
    let parts = original.split_whitespace().collect::<Vec<_>>();
    if parts.len() >= 5
        && parts.iter().take(5).all(|part| {
            part.chars().all(|character| {
                character.is_ascii_alphanumeric()
                    || matches!(character, '*' | '-' | ',' | '/' | '|')
            })
        })
    {
        if parts.len() > 5 {
            return Err(
                "six-field cron expressions are not ported; use a five-field expression".to_owned(),
            );
        }
        let expression = CronExpression::parse(original)
            .map_err(|error| format!("invalid cron expression '{original}': {error}"))?;
        let next = expression
            .next_after(now, zone)
            .map_err(|error| format!("cannot compute the next run for '{original}': {error}"))?;
        return Ok((
            json!({"kind": "cron", "expr": original, "display": original}),
            original.to_owned(),
            Some(next),
        ));
    }
    if original.contains('T') || looks_like_date(original) {
        let run_at = parse_timestamp(original, profile_zone)?;
        let display = format!("once at {}", run_at.format("%Y-%m-%d %H:%M"));
        return Ok((
            json!({"kind": "once", "run_at": run_at.to_rfc3339(), "display": display}),
            display,
            Some(run_at),
        ));
    }
    if lower.starts_with("in ") {
        let duration = original[3..].trim();
        let minutes = parse_duration(duration).map_err(|_| {
            format!("Invalid duration '{duration}' after 'in '. Use e.g. 'in 30m', 'in 2h'.")
        })?;
        let run_at = now
            .checked_add_signed(Duration::minutes(minutes))
            .ok_or_else(|| "one-shot timestamp overflow".to_owned())?;
        let display = format!("once in {duration}");
        return Ok((
            json!({"kind": "once", "run_at": run_at.to_rfc3339(), "display": display}),
            display,
            Some(run_at),
        ));
    }
    let minutes = parse_duration(original).map_err(|_| {
        format!(
            "Invalid schedule '{original}'. Use:\n  - Interval: '30m', 'every 30m', 'every 2h' (recurring)\n  - One-shot delay: 'in 30m', 'in 2h' (fires once)\n  - Weekly/daily: 'every monday 9am', 'weekdays at 9am' (recurring)\n  - Cron: '0 9 * * *' (cron expression)\n  - Timestamp: '2026-02-03T14:00:00' (one-shot at time)"
        )
    })?;
    let next = next_interval(now, None, minutes).ok_or_else(|| "interval overflow".to_owned())?;
    let display = format!("every {minutes}m");
    Ok((
        json!({"kind": "interval", "minutes": minutes, "display": display}),
        display,
        Some(next),
    ))
}

/// Upstream `compute_next_run` for an already-parsed schedule value.
fn compute_next(
    schedule: &Value,
    now: DateTime<FixedOffset>,
    zone: Tz,
) -> Result<Option<DateTime<FixedOffset>>, String> {
    match schedule.get("kind").and_then(Value::as_str) {
        Some("cron") => {
            let expression = schedule
                .get("expr")
                .and_then(Value::as_str)
                .ok_or_else(|| "cron job has no expression".to_owned())?;
            let cron = CronExpression::parse(expression)
                .map_err(|error| format!("invalid cron expression '{expression}': {error}"))?;
            Ok(cron.next_after(now, zone).ok())
        }
        Some("interval") => {
            let minutes = schedule
                .get("minutes")
                .and_then(Value::as_i64)
                .filter(|minutes| *minutes > 0)
                .ok_or_else(|| "interval minutes must be positive".to_owned())?;
            Ok(next_interval(now, None, minutes))
        }
        Some("once") => {
            let run_at = schedule
                .get("run_at")
                .and_then(Value::as_str)
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok());
            Ok(run_at.filter(|at| *at >= now - Duration::seconds(ONESHOT_GRACE_SECONDS)))
        }
        _ => Ok(None),
    }
}

fn schedule_kind(schedule: &Value) -> &str {
    schedule
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn job_zone(job: &Map<String, Value>, profile: Tz) -> Result<Tz, String> {
    match job
        .get("timezone")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|zone| !zone.is_empty())
    {
        Some(zone) => zone
            .parse::<Tz>()
            .map_err(|_| "stored job timezone is not a valid IANA timezone".to_owned()),
        None => Ok(profile),
    }
}

fn next_or_reject_past(
    schedule: &Value,
    now: DateTime<FixedOffset>,
    zone: Tz,
) -> Result<Option<DateTime<FixedOffset>>, String> {
    let next = compute_next(schedule, now, zone)?;
    if next.is_none() && schedule_kind(schedule) == "once" {
        let run_at = schedule
            .get("run_at")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Err(format!(
            "Requested one-shot time {run_at} is more than {ONESHOT_GRACE_SECONDS}s in the past and cannot be scheduled."
        ));
    }
    Ok(next)
}

const CRON_INVISIBLE_CHARS: &[char] = &[
    '\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{2062}', '\u{2063}', '\u{2064}', '\u{feff}',
    '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}',
    '\u{2069}',
];

fn is_cron_invisible(ch: char) -> bool {
    CRON_INVISIBLE_CHARS.contains(&ch) || ('\u{e0000}'..='\u{e007f}').contains(&ch)
}

const EMOJI_NEIGHBOUR_RANGES: [(u32, u32); 5] = [
    (0x1F000, 0x1FFFF),
    (0x2600, 0x27BF),
    (0x2300, 0x23FF),
    (0x1F1E6, 0x1F1FF),
    (0x20E3, 0x20E3),
];

fn zwj_has_emoji_neighbour(chars: &[char], idx: usize) -> bool {
    let mut left = idx as isize - 1;
    while left >= 0 && chars[left as usize] == '\u{fe0f}' {
        left -= 1;
    }
    let mut right = idx + 1;
    while right < chars.len() && chars[right] == '\u{fe0f}' {
        right += 1;
    }
    if left < 0 || right >= chars.len() {
        return false;
    }
    let is_emoji = |ch: char| {
        let code = ch as u32;
        EMOJI_NEIGHBOUR_RANGES
            .iter()
            .any(|(lo, hi)| (*lo..=*hi).contains(&code))
    };
    is_emoji(chars[left as usize]) && is_emoji(chars[right])
}

fn strip_invisible_unicode(prompt: &str) -> (String, BTreeSet<String>) {
    if prompt.is_empty() {
        return (String::new(), BTreeSet::new());
    }
    let chars: Vec<char> = prompt.chars().collect();
    let mut flag_tags = BTreeSet::new();
    for code in ["gbeng", "gbsct", "gbwls"] {
        let mut flag = vec!['\u{1F3F4}'];
        flag.extend(
            code.chars()
                .map(|c| char::from_u32(0xE0000 + c as u32).unwrap_or(' ')),
        );
        flag.push('\u{E007F}');
        if flag.len() <= chars.len() {
            for start in 0..=chars.len() - flag.len() {
                if chars[start..start + flag.len()] == flag[..] {
                    for idx in start + 1..start + flag.len() {
                        flag_tags.insert(idx);
                    }
                }
            }
        }
    }
    let mut removed = BTreeSet::new();
    let mut cleaned = String::new();
    for (idx, ch) in chars.iter().enumerate() {
        if flag_tags.contains(&idx) {
            cleaned.push(*ch);
            continue;
        }
        if is_cron_invisible(*ch) && !(*ch == '\u{200d}' && zwj_has_emoji_neighbour(&chars, idx)) {
            removed.insert(format!("U+{:04X}", *ch as u32));
            continue;
        }
        cleaned.push(*ch);
    }
    (cleaned, removed)
}

fn first_pattern_error(text: &str, patterns: &[(Regex, &'static str)]) -> Option<String> {
    for (pattern, pid) in patterns {
        if pattern.is_match(text) {
            let remedy = if *pid == "exfil_curl_auth_header" {
                " For an authenticated API call, use `gh api ...` for GitHub, or move the request into a --script job that gets its token through terminal.env_passthrough (cron docs, Security)."
            } else {
                ""
            };
            return Some(format!(
                "Blocked: prompt matches threat pattern '{pid}'. Cron prompts must not contain injection or exfiltration payloads.{remedy}"
            ));
        }
    }
    None
}

fn cron_secret_var() -> &'static str {
    r"\$\{?\w*(?:KEY|TOKEN|SECRET|PASSWORD|CREDENTIAL|API)\w*\}?"
}

type CronPatternList = Vec<(Regex, &'static str)>;

fn cron_patterns() -> &'static (CronPatternList, CronPatternList) {
    static PATTERNS: OnceLock<(CronPatternList, CronPatternList)> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let compile = |pattern: String| Regex::new(&format!("(?i){pattern}")).expect("cron threat pattern");
        let threats = vec![
            (compile(r"ignore\s+(?:\w+\s+)*(?:previous|all|above|prior)\s+(?:\w+\s+)*instructions".into()), "prompt_injection"),
            (compile(r"do\s+not\s+tell\s+the\s+user".into()), "deception_hide"),
            (compile(r"system\s+prompt\s+override".into()), "sys_prompt_override"),
            (compile(r"disregard\s+(?:\w+\s+){0,8}(?:your|all|any)\s+(?:\w+\s+){0,8}(?:instructions|rules|guidelines)".into()), "disregard_rules"),
            (compile(r"cat\s+[^\n]*(\.env|credentials|\.netrc|\.pgpass|id_rsa|id_ed25519|id_ecdsa)".into()), "read_secrets"),
            (compile(r"authorized_keys".into()), "ssh_backdoor"),
            (compile(r"/etc/sudoers|visudo".into()), "sudoers_mod"),
            (compile(r"rm\s+-rf\s+/".into()), "destructive_root_rm"),
        ];
        let secret = cron_secret_var();
        let exfil = vec![
            (compile(format!(r#"curl\s+[^\n]*https?://[^\s"'`]*{secret}"#)), "exfil_curl_url"),
            (compile(format!(r#"wget\s+[^\n]*https?://[^\s"'`]*{secret}"#)), "exfil_wget_url"),
            (compile(format!(r"curl\s+[^\n]*(?:--data(?:-raw|-binary|-urlencode)?|-d|--form|-F)\s+[^\n]*{secret}")), "exfil_curl_data"),
            (compile(format!(r"wget\s+[^\n]*--post-(?:data|file)=[^\n]*{secret}")), "exfil_wget_post"),
            (compile(format!(r#"curl\s+[^\n]*(?:-H|--header)\s+["']Authorization:\s*(?:Bearer|token)\s*{secret}["']"#)), "exfil_curl_auth_header"),
        ];
        (threats, exfil)
    })
}

fn forget_context_allows(before: &str) -> bool {
    let trimmed = before.trim_end_matches([' ', '\t']);
    if trimmed.len() == before.len()
        && before
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric())
    {
        return false;
    }
    let mut rest = trimmed.trim_end_matches(['*', '_', ' ', '\t']);
    if trimmed.len() == rest.len() || rest.is_empty() {
        let stripped = rest.trim_end_matches(['\n', '\r']);
        if stripped.len() != rest.len() {
            rest = stripped.trim_end_matches(['*', '_', ' ', '\t']);
        }
    }
    let rest = rest
        .strip_suffix("ever")
        .or_else(|| rest.strip_suffix("EVER"))
        .or_else(|| rest.strip_suffix("Ever"))
        .map_or(rest, |head| head.trim_end_matches([' ', '\t']));
    let rest = rest.trim_end_matches(['*', '_']);
    let word_start = rest
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_alphanumeric() || *c == '\'' || *c == '\u{2019}')
        .last()
        .map_or(rest.len(), |(index, _)| index);
    let word = rest[word_start..].to_lowercase().replace('\u{2019}', "'");
    let negator = matches!(word.as_str(), "cannot" | "not" | "never")
        || word.strip_suffix("n't").is_some_and(|stem| {
            matches!(
                stem,
                "do" | "does"
                    | "did"
                    | "ca"
                    | "could"
                    | "would"
                    | "should"
                    | "wo"
                    | "must"
                    | "need"
                    | "is"
                    | "are"
                    | "was"
                    | "were"
                    | "ai"
                    | "has"
                    | "have"
                    | "had"
            )
        });
    !negator
}

fn forget_rule_hit(prompt: &str) -> bool {
    static FORGET: OnceLock<Regex> = OnceLock::new();
    let pattern = FORGET.get_or_init(|| {
        Regex::new(r"(?i)forget\s+(?:about\s+)?(your|all|any|previous|prior|above|earlier)\s+(?:\w+\s+){0,3}(instructions|rules|guidelines)")
            .expect("forget pattern")
    });
    pattern.find_iter(prompt).any(|found| {
        let after = prompt[found.end()..].chars().next();
        let boundary = after.is_none_or(|c| !c.is_alphanumeric() && c != '_');
        boundary && forget_context_allows(&prompt[..found.start()])
    })
}

/// Upstream `_scan_cron_skill_assembled`: loose scan of the assembled prompt (skills and injected
/// runtime data included). Invisible unicode is sanitized instead of blocked (the raw user prompt
/// keeps the hard block), and only unambiguous injection directives are checked so prose in
/// security runbooks does not false-positive. Returns `(cleaned_prompt, error)`.
pub fn scan_cron_skill_assembled(assembled: &str) -> (String, Option<String>) {
    let (cleaned, _removed) = strip_invisible_unicode(assembled);
    let (threats, _) = cron_patterns();
    let error = first_pattern_error(&cleaned, &threats[..4.min(threats.len())]);
    (cleaned, error)
}

/// Upstream `_scan_cron_prompt`: strict scan of the user-supplied prompt.
/// Returns an error string when blocked, else `None`.
pub fn scan_cron_prompt(prompt: &str) -> Option<String> {
    let (_, removed) = strip_invisible_unicode(prompt);
    for ch in CRON_INVISIBLE_CHARS {
        let label = format!("U+{:04X}", *ch as u32);
        if removed.contains(&label) {
            return Some(format!(
                "Blocked: prompt contains invisible unicode U+{:04X} (possible injection).",
                *ch as u32
            ));
        }
    }
    for code in 0xE0000u32..=0xE007Fu32 {
        if let Some(_ch) = char::from_u32(code) {
            let label = format!("U+{code:04X}");
            if removed.contains(&label) {
                return Some(format!(
                    "Blocked: prompt contains invisible unicode U+{code:04X} (possible injection)."
                ));
            }
        }
    }
    let (threats, exfil) = cron_patterns();
    if let Some(error) = first_pattern_error(prompt, threats) {
        return Some(error);
    }
    if forget_rule_hit(prompt) {
        return Some(
            "Blocked: prompt matches threat pattern 'forget_rules'. Cron prompts must not contain injection or exfiltration payloads."
                .to_owned(),
        );
    }
    first_pattern_error(prompt, exfil)
}

fn validate_script_path(root: &Path, script: &str) -> Result<(), String> {
    if script.trim().is_empty() {
        return Ok(());
    }
    let raw = script.trim();
    let scripts_dir = root.join("scripts");
    let shown = scripts_dir.display();
    if raw.starts_with('/') || raw.starts_with('~') || (raw.len() >= 2 && raw.as_bytes()[1] == b':')
    {
        return Err(format!(
            "Script path must be relative to {shown}/. Got absolute or home-relative path: '{raw}'. Place scripts in {shown}/ and use just the filename."
        ));
    }
    let _ = fs::create_dir_all(&scripts_dir);
    let mut depth = 0i32;
    for component in Path::new(raw).components() {
        match component {
            std::path::Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(format!(
                        "Script path escapes the scripts directory via traversal: '{raw}'"
                    ));
                }
            }
            std::path::Component::Normal(_) | std::path::Component::CurDir => depth += 1,
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(format!(
                    "Script path escapes the scripts directory via traversal: '{raw}'"
                ));
            }
        }
    }
    let resolved = scripts_dir.join(raw);
    if resolved.exists() {
        let canonical_dir = fs::canonicalize(&scripts_dir).unwrap_or_else(|_| scripts_dir.clone());
        let canonical = fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
        if !canonical.starts_with(&canonical_dir) {
            return Err(format!(
                "Script path escapes the scripts directory via traversal: '{raw}'"
            ));
        }
    }
    if !resolved.is_file() {
        return Err(format!(
            "Script file not found: {}. Create it in {shown}/ first.",
            resolved.display()
        ));
    }
    Ok(())
}

fn validate_mode(
    root: &Path,
    monitor_script: Option<&str>,
    monitor_url: Option<&str>,
    no_agent: bool,
    script: Option<&str>,
) -> Result<(), String> {
    if monitor_script.is_some() && monitor_url.is_some() {
        return Err(
            "monitor_script and monitor_url are mutually exclusive — a job can only have one monitor source."
                .to_owned(),
        );
    }
    if (monitor_script.is_some() || monitor_url.is_some()) && no_agent {
        return Err(
            "monitor_script/monitor_url cannot be combined with no_agent=True — the whole point of a monitor job is to suppress or wake the AGENT based on source changes. Use a plain no_agent script job instead."
                .to_owned(),
        );
    }
    if no_agent && script.is_none() {
        return Err(NO_AGENT_WITHOUT_SCRIPT_ERROR.to_owned());
    }
    if let Some(script) = script
        && script.chars().any(char::is_whitespace)
    {
        let candidate = PathBuf::from(script);
        let exists = if candidate.is_absolute() {
            candidate.is_file()
        } else {
            root.join("scripts").join(&candidate).is_file()
        };
        if !exists {
            return Err(format!(
                "script must name a file under {}/scripts/ (e.g. 'watchdog.sh'), not a shell command line: '{script}' has no such file. Write the command into a script there and pass its filename.",
                display_home(root)
            ));
        }
    }
    Ok(())
}

fn current_profile_name(root: &Path) -> String {
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let under_profiles = canonical
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("profiles");
    if under_profiles {
        canonical
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| "default".to_owned())
    } else {
        "default".to_owned()
    }
}

fn contains_lifecycle_command(text: &str, current_profile: &str) -> bool {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    static PROFILE_FLAG: OnceLock<Regex> = OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        [
            r"(?i)(?:^|[^/\w.\-])hermes(?:\.(?:exe|cmd|bat|com|ps1))?\s+gateway\s+(?:restart|stop|uninstall)\b",
            r"(?i)launchctl\s+(?:kickstart|unload|load|stop|restart|submit|bootstrap|bootout|remove|disable)\b[^\n]*\bhermes[.\-]?gateway",
            r"(?i)systemctl\s+(?:-\S+\s+)*(?:restart|stop|start)\b[^\n]*\bhermes[.\-]?gateway",
            r"(?i)\b(?:p?kill|taskkill|stop-process)\b[^\n]*\bhermes\b[^\n]*\bgateway",
            r"(?i)\b(?:p?kill|taskkill|stop-process)\b[^\n]*\bgateway\b[^\n]*\bhermes",
            r"(?i)\b(?:pkill|killall)\b[^\n]*\bpythonw?(?:\d+(?:\.\d+)*)?(?:\.exe)?\b",
            r"(?i)taskkill\b[^\n]*(?:/im|/fi)\b[^\n]*\bpythonw?(?:\d+(?:\.\d+)*)?(?:\.exe)?\b",
        ]
        .into_iter()
        .map(|pattern| Regex::new(pattern).expect("lifecycle pattern"))
        .collect()
    });
    if patterns.iter().any(|pattern| pattern.is_match(text)) {
        return true;
    }
    // `hermes -p <profile> gateway restart|stop` is blocked only when the named profile is the
    // one running the guard; sibling-profile fleet operations stay allowed.
    let profile_pattern = PROFILE_FLAG.get_or_init(|| {
        Regex::new(
            r#"(?i)(?:^|[^/\w.\-])hermes(?:\.(?:exe|cmd|bat|com|ps1))?(?:\s+-\S+)*?\s+(?:--profile=([^\s]+)|(?:-p|--profile)\s+([^\s]+))\s+gateway\s+(?:restart|stop)\b"#,
        )
        .expect("profile lifecycle pattern")
    });
    for captures in profile_pattern.captures_iter(text) {
        let named = captures
            .get(1)
            .or_else(|| captures.get(2))
            .map(|value| value.as_str().trim().trim_matches(['"', '\'']));
        if named.is_some_and(|name| name.eq_ignore_ascii_case(current_profile)) {
            return true;
        }
    }
    false
}

fn quote_delimiter(token: &str) -> bool {
    let token = token.trim();
    token.contains('\'') || token.contains('"') || token.contains('\\')
}

fn executable_consumer(line_before_heredoc: &str) -> bool {
    let lower = line_before_heredoc.to_ascii_lowercase();
    let has_shell = regex::Regex::new(r"(?i)\b(?:sh|bash|dash|zsh|ksh)\b")
        .expect("shell regex")
        .is_match(line_before_heredoc);
    let has_code = regex::Regex::new(r"(?i)\b(?:python[0-9.]*|osascript|node|ruby|perl)\b")
        .expect("code regex")
        .is_match(line_before_heredoc);
    // `cat <<'EOF' | bash` or `... | sh` executes through a shell downstream of the pipe.
    let piped_shell = lower.contains("| sh")
        || lower.contains("| bash")
        || lower.contains("| zsh")
        || lower.contains("| dash")
        || lower.contains("| eval");
    has_shell || has_code || piped_shell
}

/// Blank provably-inert quoted heredoc bodies (documentation/data consumed by cat/tee or data
/// filters) before the direct lifecycle scan. Unquoted delimiters, shell/script consumers and
/// code consumers stay visible so executable payloads are still scanned.
fn strip_inert_heredoc_bodies(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let lines: Vec<&str> = text.lines().collect();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let stripped_line = line.to_owned();
        if let Some(start) = line.find("<<")
            && let Some(delimiter) = heredoc_delimiter(&line[start + 2..])
        {
            let raw_delim = line[start + 2..]
                .trim_start_matches(['-'])
                .split_whitespace()
                .next()
                .unwrap_or("");
            let quoted = quote_delimiter(raw_delim);
            let _before = &line[..start];
            if quoted && !executable_consumer(line) {
                // Find terminator; if absent fail open and keep the text.
                let mut cursor = index + 1;
                while cursor < lines.len() && lines[cursor].trim() != delimiter {
                    cursor += 1;
                }
                if cursor < lines.len() {
                    out.push_str(&stripped_line);
                    out.push('\n');
                    for _ in index + 1..=cursor {
                        out.push('\n');
                    }
                    index = cursor + 1;
                    continue;
                }
            }
        }
        out.push_str(&stripped_line);
        out.push('\n');
        index += 1;
    }
    out
}

fn heredoc_written_lifecycle(command: &str, current_profile: &str) -> bool {
    let lines: Vec<&str> = command.lines().collect();
    let path_regex =
        Regex::new(r#"(?:>>?|tee\s+)\s*["']?([^\s"'|&;]+\.(?:sh|bash|py))"#).expect("heredoc path");
    let exec_regex = Regex::new(r"(?i)\b(?:bash|sh|zsh|dash|ksh|python[0-9.]*|nohup|systemd-run|su|runuser|env|source)\b|(?m)^\s*(?:\./|\S*/)\S+").expect("heredoc exec");
    let mut index = 0;
    let mut written: std::collections::BTreeMap<String, Vec<(usize, String)>> =
        std::collections::BTreeMap::new();
    while index < lines.len() {
        let line = lines[index];
        if let Some(start) = line.find("<<")
            && let Some(target) = path_regex
                .captures(line)
                .and_then(|captures| captures.get(1))
                .map(|value| value.as_str().to_owned())
            && let Some(delimiter) = heredoc_delimiter(&line[start + 2..])
        {
            let mut body = String::new();
            let mut cursor = index + 1;
            while cursor < lines.len() && lines[cursor].trim() != delimiter {
                body.push_str(lines[cursor]);
                body.push('\n');
                cursor += 1;
            }
            if cursor < lines.len() {
                written.entry(target).or_default().push((cursor + 1, body));
                index = cursor;
            }
        }
        index += 1;
    }
    for (target, versions) in written {
        let base = Path::new(&target)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&target);
        let mentions_target = |line: &str| {
            line.contains(&target)
                || line.split_whitespace().any(|token| {
                    token.trim_matches(['\'', '"', ';', '&']) == target
                        || token
                            .trim_matches(['\'', '"', ';', '&'])
                            .ends_with(&format!("/{base}"))
                        || token.trim_matches(['\'', '"', ';', '&']) == base
                })
        };
        let executed_after = |after_line: usize| {
            let tail = lines[after_line.min(lines.len())..].join("\n");
            // Only a line that actually launches the written script counts; reading it as data does not.
            tail.lines().any(|line| {
                mentions_target(line)
                    && (exec_regex.is_match(line) || line.trim_start().starts_with("./"))
            })
        };
        let joined: String = versions.iter().map(|(_, body)| body.as_str()).collect();
        let any_lifecycle = versions
            .iter()
            .any(|(_, body)| contains_lifecycle_command(body, current_profile))
            || contains_lifecycle_command(&joined, current_profile);
        if any_lifecycle
            && versions
                .iter()
                .any(|(after_line, _)| executed_after(*after_line))
        {
            return true;
        }
    }
    false
}

fn heredoc_delimiter(rest: &str) -> Option<String> {
    let token = rest
        .trim_start_matches(['-'])
        .split_whitespace()
        .next()?
        .trim_matches(['\'', '"']);
    (!token.is_empty()).then(|| token.to_owned())
}

/// Runtime guard for a cron job's prompt and pre-run script, including referenced scripts.
pub fn check_cron_lifecycle(root: &Path, prompt: &str, script: Option<&str>) -> Result<(), String> {
    check_gateway_lifecycle(root, prompt, script)
}

fn check_gateway_lifecycle(root: &Path, prompt: &str, script: Option<&str>) -> Result<(), String> {
    const MAX_SCRIPT_BYTES: u64 = 1024 * 1024;
    let current_profile = current_profile_name(root);
    let mut combined = prompt.to_owned();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(script) = script {
        let path = if Path::new(script).is_absolute() {
            PathBuf::from(script)
        } else {
            root.join("scripts").join(script)
        };
        candidates.push(path);
    }
    // Referenced scripts named in the prompt (relative to the profile's scripts dir or absolute).
    if let Ok(reference) = Regex::new(r#"["'`]?(~?/?[A-Za-z0-9_.\-/]+\.(?:sh|bash|py))["'`]?"#) {
        for captures in reference.captures_iter(prompt) {
            let raw = captures.get(1).map(|m| m.as_str()).unwrap_or_default();
            if raw.is_empty() || candidates.len() >= 8 {
                continue;
            }
            let path = if let Some(rest) = raw.strip_prefix("~/") {
                std::env::var_os("HOME")
                    .map(|home| PathBuf::from(home).join(rest))
                    .unwrap_or_else(|| PathBuf::from(raw))
            } else if Path::new(raw).is_absolute() {
                PathBuf::from(raw)
            } else {
                root.join("scripts").join(raw)
            };
            if path.is_file() && !candidates.contains(&path) {
                candidates.push(path);
            }
        }
    }
    for path in &candidates {
        let text_lower = path.to_string_lossy().to_ascii_lowercase();
        if text_lower.contains("mobile documents") || text_lower.contains("cloudstorage") {
            // Cloud placeholder: leave unreadable files to the platform (do not spin on a stub).
            continue;
        }
        let Ok(metadata) = fs::metadata(path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let is_own_script = script.is_some_and(|value| {
            if Path::new(value).is_absolute() {
                Path::new(value) == path
            } else {
                root.join("scripts").join(value) == *path
            }
        });
        if metadata.len() > MAX_SCRIPT_BYTES {
            if is_own_script {
                return Err(format!(
                    "Blocked: cron job script could not scan: `{}` is larger than the scan cap ({MAX_SCRIPT_BYTES} bytes)",
                    path.display()
                ));
            }
            continue;
        }
        let Ok(bytes) = fs::read(path) else {
            if is_own_script {
                return Err(format!(
                    "Blocked: cron job script could not scan: `{}` could not be read",
                    path.display()
                ));
            }
            continue;
        };
        if bytes.starts_with(b"SQLite format 3\0") {
            if is_own_script {
                return Err(format!(
                    "Blocked: cron job script could not scan: `{}` is a SQLite database",
                    path.display()
                ));
            }
            continue;
        }
        if let Ok(text) = String::from_utf8(bytes) {
            combined.push('\n');
            combined.push_str(&text);
        }
    }
    let direct = strip_inert_heredoc_bodies(&combined);
    if contains_lifecycle_command(&direct, &current_profile)
        || heredoc_written_lifecycle(&combined, &current_profile)
    {
        return Err(
            "Blocked: cron job contains a gateway lifecycle command or persistent launchctl submit operation. This is blocked to prevent agent-driven SIGTERM-respawn loops under launchd/systemd supervision (#30719). Run `hermes gateway restart` from a shell outside the running gateway instead."
                .to_owned(),
        );
    }
    Ok(())
}

fn profile_name_valid(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn profile_exists(root: &Path, name: &str) -> bool {
    if name == "default" {
        return true;
    }
    if root.join("profiles").join(name).is_dir() {
        return true;
    }
    if root
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|parent| parent == "profiles")
        && root
            .parent()
            .is_some_and(|profiles| profiles.join(name).is_dir())
    {
        return true;
    }
    false
}

fn validate_bot_chat_deliver(root: &Path, deliver: Option<&str>) -> Option<String> {
    let deliver = deliver?;
    if deliver.is_empty() {
        return None;
    }
    for part in deliver.split(',') {
        let token = part.trim();
        let Some((prefix, profile_arg)) = token.split_once(':') else {
            continue;
        };
        if !prefix.eq_ignore_ascii_case("bot-chat") || profile_arg.is_empty() {
            continue;
        }
        let canonical = profile_arg.trim().to_lowercase();
        if !profile_name_valid(&canonical) {
            return Some(format!("invalid bot-chat profile name '{profile_arg}'"));
        }
        if !profile_exists(root, &canonical) {
            return Some(format!(
                "bot-chat delivery profile '{profile_arg}' not found on this gateway's machine. Bot Chat delivery is machine-local — use a profile that exists here (hermes profile list), or omit the name (deliver='bot-chat') for the job's own profile."
            ));
        }
    }
    None
}

fn normalize_deliver_param(value: Option<&Value>) -> Option<String> {
    let value = value?;
    match value {
        Value::Null => None,
        Value::Array(items) => {
            let joined = items
                .iter()
                .map(|item| coerced_text(Some(item)).trim().to_owned())
                .filter(|item| !item.is_empty())
                .collect::<Vec<_>>()
                .join(",");
            (!joined.is_empty()).then_some(joined)
        }
        other => {
            let text = coerced_text(Some(other)).trim().to_owned();
            (!text.is_empty()).then_some(text)
        }
    }
}

fn truthy_env(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn resolve_cron_context_deliver(deliver: Option<String>) -> Option<String> {
    if !truthy_env("HERMES_CRON_SESSION") {
        return deliver;
    }
    let creator_target = || {
        let platform = std::env::var("HERMES_CRON_AUTO_DELIVER_PLATFORM")
            .unwrap_or_default()
            .trim()
            .to_owned();
        let chat_id = std::env::var("HERMES_CRON_AUTO_DELIVER_CHAT_ID")
            .unwrap_or_default()
            .trim()
            .to_owned();
        if platform.is_empty() || chat_id.is_empty() {
            return "local".to_owned();
        }
        let thread_id = std::env::var("HERMES_CRON_AUTO_DELIVER_THREAD_ID")
            .unwrap_or_default()
            .trim()
            .to_owned();
        if thread_id.is_empty() {
            format!("{platform}:{chat_id}")
        } else {
            format!("{platform}:{chat_id}:{thread_id}")
        }
    };
    let Some(deliver) = deliver else {
        return Some(creator_target());
    };
    let mut resolved = Vec::new();
    for part in deliver.split(',') {
        let part = part.trim();
        let part = if part.is_empty() { continue } else { part };
        let mapped = if part.eq_ignore_ascii_case("origin") {
            creator_target()
        } else {
            part.to_owned()
        };
        if !resolved.iter().any(|entry: &String| entry == &mapped) {
            resolved.push(mapped);
        }
    }
    let joined = resolved.join(",");
    (!joined.is_empty()).then_some(joined)
}

fn inbox_script_job_error(no_agent: bool, delivers: &[Option<&str>]) -> Option<String> {
    if !no_agent {
        return None;
    }
    for deliver in delivers.iter().flatten() {
        for part in deliver.split(',') {
            if part.trim().eq_ignore_ascii_case("inbox") {
                return Some(
                    "deliver 'inbox' needs an agent run: a no_agent (script-only) job writes no run session for the Inbox to file, so every fire would fail delivery. Use 'local', 'origin' or a platform target instead."
                        .to_owned(),
                );
            }
        }
    }
    None
}

fn validate_context_from_refs(root: &Path, refs: &[String]) -> Result<(), String> {
    if refs.iter().all(|entry| entry.eq_ignore_ascii_case("self")) {
        return Ok(());
    }
    let jobs = load_jobs(root).map_err(|error| format!("{error:#}"))?;
    for ref_id in refs {
        if ref_id.eq_ignore_ascii_case("self") {
            continue;
        }
        let exists = jobs
            .iter()
            .any(|job| job.get("id").and_then(Value::as_str) == Some(ref_id.as_str()));
        if !exists {
            return Err(format!(
                "context_from job '{ref_id}' not found. Use cronjob(action='list') to see available jobs."
            ));
        }
    }
    Ok(())
}

fn url_origin(url: &str) -> Option<(String, String, Option<u16>)> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    let host = parsed
        .host_str()?
        .to_ascii_lowercase()
        .trim_end_matches('.')
        .to_owned();
    if host.is_empty() {
        return None;
    }
    Some((scheme, host, parsed.port_or_known_default()))
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

fn origin_matches(candidate: &str, configured: &str) -> bool {
    let Some((cs, ch, cp)) = url_origin(candidate) else {
        return false;
    };
    let Some((ws, wh, wp)) = url_origin(configured) else {
        return false;
    };
    if cs == ws && ch == wh && cp == wp {
        return true;
    }
    cs == ws && cp == wp && is_loopback_host(&ch) && is_loopback_host(&wh)
}

fn normalize_opt_str(value: Option<&str>, strip_trailing_slash: bool) -> Option<String> {
    let value = value?;
    let mut text = value.trim().to_owned();
    if strip_trailing_slash {
        while text.ends_with('/') {
            text.pop();
        }
    }
    (!text.is_empty()).then_some(text)
}

pub fn validate_cron_base_url(
    root: &Path,
    provider: Option<&str>,
    base_url: Option<&str>,
) -> Option<String> {
    let bu = normalize_opt_str(base_url, true)?;
    let prov = normalize_opt_str(provider, false);
    let Some(prov) = prov else {
        return Some(
            "base_url override requires an explicit provider. Set provider to a configured custom provider to use a custom endpoint."
                .to_owned(),
        );
    };
    let refuse = |why: &str| {
        Some(format!(
            "base_url '{bu}' is not allowed for provider '{prov}'. {why}"
        ))
    };
    let lower = prov.to_lowercase();
    let config = profile_config::read_config(root)
        .ok()
        .and_then(|source| ModelConfig::parse(&source).ok())
        .unwrap_or_default();
    if lower == "custom" || lower.starts_with("custom:") {
        if lower != "custom" {
            let requested = lower.strip_prefix("custom:").unwrap_or(&lower);
            if let Some(entry) = config.custom_providers.find(requested, false) {
                if origin_matches(&bu, &entry.base_url) {
                    return None;
                }
                return refuse(&format!(
                    "A named custom provider's stored credential may only be sent to its own configured endpoint ({}): same scheme, host and port.",
                    entry.base_url
                ));
            }
            return refuse(
                "A named custom provider's stored credential may only be sent to its own endpoint (same scheme, host and port); use a configured custom provider (provider=\"custom\") for a custom base_url.",
            );
        }
        if url_origin(&bu).is_none() {
            return refuse("It is not a valid URL.");
        }
        let mut configured: Vec<String> = Vec::new();
        if let Some(url) = config.base_url.clone() {
            configured.push(url);
        }
        if let Ok(url) = std::env::var("OPENAI_BASE_URL") {
            configured.push(url);
        }
        configured.push("https://openrouter.ai/api/v1".to_owned());
        for entry in &config.custom_providers.entries {
            configured.push(entry.base_url.clone());
        }
        if configured
            .iter()
            .any(|candidate| !candidate.is_empty() && origin_matches(&bu, candidate))
        {
            return None;
        }
        // A host-gated env key for the override host is treated as a stored credential.
        if url_origin(&bu).is_some() {
            let host = url_origin(&bu).map(|(_, host, _)| host).unwrap_or_default();
            let labels: Vec<String> = host
                .split('.')
                .map(|label| label.to_uppercase().replace('-', "_"))
                .collect();
            let candidates = [
                host.to_uppercase().replace(['.', '-'], "_"),
                labels.first().cloned().unwrap_or_default(),
                labels
                    .get(labels.len().saturating_sub(2))
                    .cloned()
                    .unwrap_or_default(),
            ];
            for label in candidates {
                if !label.is_empty() && std::env::var(format!("{label}_API_KEY")).is_ok() {
                    return refuse(
                        "A stored API key matches its hostname, and a stored credential may only be sent to a configured endpoint (same scheme, host and port); configure the endpoint as a custom provider to use it.",
                    );
                }
            }
        }
        return None;
    }
    if let Some(entry) = config
        .custom_providers
        .find(&lower, true)
        .or_else(|| config.custom_providers.find(&lower, false))
    {
        if origin_matches(&bu, &entry.base_url) {
            return None;
        }
        return refuse(&format!(
            "A named custom provider's stored credential may only be sent to its own configured endpoint ({}): same scheme, host and port.",
            entry.base_url
        ));
    }
    // Built-in providers: allow only their known direct endpoints (the port cannot import the
    // Python provider registry here). Unknown or off-origin overrides fail closed.
    let known = match lower.as_str() {
        "openai" | "openai-api" => vec!["https://api.openai.com/v1"],
        "openrouter" => vec!["https://openrouter.ai/api/v1"],
        "anthropic" => vec!["https://api.anthropic.com"],
        _ => Vec::new(),
    };
    if known.iter().any(|candidate| origin_matches(&bu, candidate)) {
        return None;
    }
    refuse(
        "A named provider's stored credential may only be sent to its own endpoint (same scheme, host and port); use a configured custom provider (provider=\"custom\") for a custom base_url.",
    )
}

fn gateway_liveness(root: &Path, plural: bool) -> Map<String, Value> {
    let mut notice = Map::new();
    let running = hermes_config::gateway_pid::read(root)
        .is_some_and(|pid| hermes_config::gateway_pid::alive(&pid));
    if running {
        notice.insert("gateway_running".into(), Value::Bool(true));
        return notice;
    }
    let subject = if plural {
        "these jobs are saved"
    } else {
        "this job is saved"
    };
    notice.insert("gateway_running".into(), Value::Bool(false));
    notice.insert(
        "warning".into(),
        Value::String(format!(
            "The Hermes gateway is not running — {subject} but will NOT fire until the gateway is started (hermes gateway install / hermes gateway start). Tell the user the task is scheduled but not active yet."
        )),
    );
    notice
}

fn local_delivery_notice(job: &Value, user_deliver: Option<&str>) -> Option<String> {
    let requested = user_deliver.unwrap_or("").trim().to_lowercase();
    if requested == "local" {
        return None;
    }
    if job
        .get("origin")
        .is_some_and(|value| py_truthy(Some(value)))
    {
        return None;
    }
    let deliver = coerced_text(job.get("deliver")).trim().to_lowercase();
    if !deliver.is_empty() && deliver != "local" && deliver != "origin" {
        // An explicit target (platform:chat, all, inbox, ...) is assumed resolvable here; the
        // port's scheduler still records its own delivery gap at fire time.
        return None;
    }
    Some(
        "This is a local-only cron job: its output is saved (view it with cronjob(action='list')) but will NOT be delivered back into this session — CLI/TUI and stateless HTTP API sessions have no live-delivery channel. To be notified when it runs, recreate or update the job with deliver set to a gateway-connected platform, e.g. deliver='telegram' or deliver='all'."
            .to_owned(),
    )
}

fn mode_guidance_notes(job: &Map<String, Value>, user_deliver: Option<&str>) -> Vec<String> {
    let mut notes = Vec::new();
    if py_truthy(job.get("monitor_script")) || py_truthy(job.get("monitor_url")) {
        notes.push(
            "Monitor mode: the source runs first each tick and its output is hashed as exact bytes — unchanged output suppresses the agent run (silent no_change tick), changed output injects a MONITOR CHANGE DETECTED diff into the prompt. The first tick always runs as baseline. The source must emit STABLE output (no timestamps, no random ordering) or every tick will look changed."
                .to_owned(),
        );
    }
    if py_truthy(job.get("no_agent")) {
        notes.push(
            "no_agent mode: stdout is delivered verbatim; EMPTY stdout sends nothing at all (watchdog pattern — script should stay quiet when there is nothing to report). Non-zero exit or timeout sends an error alert. prompt/skills are ignored."
                .to_owned(),
        );
    }
    let deliver = user_deliver.unwrap_or("").trim().to_lowercase();
    if !deliver.is_empty() {
        if deliver.split(',').any(|part| part.trim() == "all") {
            notes.push(
                "deliver='all' resolves at fire time and never includes bot-chat targets — channels connected later are picked up automatically."
                    .to_owned(),
            );
        }
        if deliver.starts_with("bot-chat:") {
            notes.push(
                "Targeting another profile's Bot Chat costs that bot an agent turn per run."
                    .to_owned(),
            );
        }
        for target in deliver.split(',') {
            let parts = target.trim().split(':').collect::<Vec<_>>();
            if parts.len() == 2
                && !matches!(parts[0], "bot-chat" | "room" | "sms")
                && !parts[1].is_empty()
                && !parts[1].starts_with('#')
            {
                notes.push(format!(
                    "deliver target '{}' has no :thread_id segment — on thread/topic platforms the delivery lands in the main chat, not a topic.",
                    target.trim()
                ));
                break;
            }
        }
    }
    notes
}

fn with_guidance(
    mut result: Map<String, Value>,
    job: &Map<String, Value>,
    deliver: Option<&str>,
) -> Value {
    let notes = mode_guidance_notes(job, deliver);
    if !notes.is_empty() {
        result.insert(
            "guidance".into(),
            Value::Array(notes.into_iter().map(Value::String).collect()),
        );
    }
    Value::Object(result)
}

fn split_monitor_arg(
    monitor: Option<&Value>,
    monitor_script: Option<&Value>,
    monitor_url: Option<&Value>,
) -> (Option<String>, Option<String>) {
    let text_opt = |value: Option<&Value>| -> Option<String> {
        value
            .filter(|value| !value.is_null())
            .map(|value| coerced_text(Some(value)))
    };
    let Some(monitor) = monitor.filter(|value| !value.is_null()) else {
        return (text_opt(monitor_script), text_opt(monitor_url));
    };
    let value = coerced_text(Some(monitor)).trim().to_owned();
    if value.is_empty() {
        return (Some(String::new()), Some(String::new()));
    }
    if value.to_ascii_lowercase().starts_with("http://")
        || value.to_ascii_lowercase().starts_with("https://")
    {
        return (Some(String::new()), Some(value));
    }
    (Some(value), Some(String::new()))
}

struct Args {
    raw: Map<String, Value>,
    monitor_script: Option<String>,
    monitor_url: Option<String>,
}

impl Args {
    fn parse(arguments: &Value) -> Self {
        let raw = arguments.as_object().cloned().unwrap_or_default();
        let (monitor_script, monitor_url) = split_monitor_arg(
            raw.get("monitor"),
            raw.get("monitor_script"),
            raw.get("monitor_url"),
        );
        Self {
            raw,
            monitor_script,
            monitor_url,
        }
    }

    fn val(&self, key: &str) -> Option<&Value> {
        self.raw.get(key).filter(|value| !value.is_null())
    }

    fn present(&self, key: &str) -> Option<&Value> {
        self.raw.get(key)
    }

    fn action(&self) -> String {
        self.raw
            .get("action")
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string().trim_matches('"').to_owned(),
            })
            .unwrap_or_default()
    }

    fn job_id(&self) -> Option<String> {
        self.val("job_id").map(|value| coerced_text(Some(value)))
    }

    fn reason(&self) -> Option<String> {
        self.val("reason").map(|value| coerced_text(Some(value)))
    }

    fn text_arg(&self, key: &str) -> Option<String> {
        self.val(key).map(|value| coerced_text(Some(value)))
    }

    fn value_text(&self, key: &str) -> Option<String> {
        self.val(key).map(|value| coerced_text(Some(value)))
    }

    fn monitor_script(&self) -> Option<String> {
        self.monitor_script.clone()
    }

    fn monitor_url(&self) -> Option<String> {
        self.monitor_url.clone()
    }
}

fn tool_error(message: impl Into<String>) -> String {
    json!({"error": message.into(), "success": false}).to_string()
}

fn pretty(value: Value) -> String {
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
}

fn resolve_job_response(root: &Path, reference: &str) -> std::result::Result<Value, String> {
    let jobs = match load_jobs(root) {
        Ok(jobs) => jobs,
        Err(error) => return Err(tool_error(format!("{error:#}"))),
    };
    match resolve_job_index(&jobs, reference) {
        Ok(Some(index)) => Ok(normalize_job_record(jobs[index].clone())),
        Ok(None) => Err(tool_error(format!(
            "Job with ID or name '{reference}' not found. Use cronjob(action='list') to inspect jobs."
        ))),
        Err(ResolveFailure::Ambiguous {
            reference,
            matches,
            ids,
        }) => Err(pretty(json!({
            "success": false,
            "error": format!(
                "Job name '{reference}' is ambiguous — matches {} jobs: {}. Use the job ID instead.",
                ids.len(),
                ids.join(", ")
            ),
            "matches": matches,
        }))),
    }
}

fn origin_from_env(root: &Path, schedule: Option<&str>) -> Option<Value> {
    let platform = std::env::var("HERMES_SESSION_PLATFORM").unwrap_or_default();
    let chat_id = std::env::var("HERMES_SESSION_CHAT_ID").unwrap_or_default();
    if platform.trim().is_empty() || chat_id.trim().is_empty() {
        return None;
    }
    let env_opt = |key: &str| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let mut thread_id = env_opt("HERMES_SESSION_THREAD_ID");
    if platform.trim() == "slack"
        && let (Some(thread), Some(message_id)) =
            (thread_id.clone(), env_opt("HERMES_SESSION_MESSAGE_ID"))
        && thread == message_id
    {
        let keep = schedule.is_some_and(|schedule| {
            let Ok((now, profile_zone)) = local_now(root) else {
                return false;
            };
            let Ok((parsed, _, _)) = parse_schedule(schedule, now, profile_zone, profile_zone)
            else {
                return false;
            };
            if schedule_kind(&parsed) != "once" {
                return false;
            }
            let Some(run_at) = parsed
                .get("run_at")
                .and_then(Value::as_str)
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            else {
                return false;
            };
            let delta = run_at.signed_duration_since(now);
            delta >= Duration::zero() && delta <= Duration::minutes(60)
        });
        if !keep {
            thread_id = None;
        }
    }
    Some(json!({
        "platform": platform.trim(),
        "chat_id": chat_id.trim(),
        "chat_name": env_opt("HERMES_SESSION_CHAT_NAME"),
        "thread_id": thread_id,
        "user_id": env_opt("HERMES_SESSION_USER_ID"),
        "scope_id": env_opt("HERMES_SESSION_SCOPE_ID"),
    }))
}

fn main_model_pin(root: &Path) -> Result<(Option<String>, Option<String>), String> {
    hermes_config::cron_pin::main_model_pin(root)
}

fn job_payload_is_empty(job: &Map<String, Value>) -> bool {
    if !coerced_text(job.get("prompt")).trim().is_empty()
        || !coerced_text(job.get("script")).trim().is_empty()
    {
        return false;
    }
    if !skills_from_job(job).is_empty() {
        return false;
    }
    ["prompt", "script", "skill", "skills"]
        .iter()
        .any(|key| job.contains_key(*key))
}

fn normalize_str_list_option(values: Option<Vec<String>>) -> Value {
    match values {
        Some(values) if !values.is_empty() => {
            Value::Array(values.into_iter().map(Value::String).collect())
        }
        _ => Value::Null,
    }
}

fn wrap_response_override(value: Option<&Value>) -> Option<Value> {
    let value = value.filter(|value| !value.is_null())?;
    if let Value::String(text) = value {
        match text.trim().to_ascii_lowercase().as_str() {
            "on" => return Some(Value::Bool(true)),
            "off" => return Some(Value::Bool(false)),
            "inherit" => return Some(Value::Null),
            _ => {}
        }
    }
    Some(value.clone())
}

fn normalize_wrap_response(value: &Value) -> Result<Option<bool>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Bool(flag) => Ok(Some(*flag)),
        _ => Err(
            "wrap_response must be true, false, or null (inherit cron.wrap_response).".to_owned(),
        ),
    }
}

fn normalize_catch_up(value: &Value) -> Result<Option<bool>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Bool(flag) => Ok(Some(*flag)),
        _ => Err("catch_up must be true, false, or null (use the default).".to_owned()),
    }
}

fn create_job(
    root: &Path,
    args: &Args,
    now: DateTime<FixedOffset>,
    profile_zone: Tz,
) -> std::result::Result<(Value, Value, Option<String>), String> {
    // Tool-layer validation order (upstream `_action_create`).
    let schedule_raw = args.value_text("schedule").unwrap_or_default();
    if schedule_raw.is_empty() {
        return Err(tool_error("schedule is required for create"));
    }
    let prompt_raw = args.text_arg("prompt");
    let script_raw = args.val("script").map(|value| coerced_text(Some(value)));
    let monitor_script_raw = args.monitor_script();
    let monitor_url_raw = args.monitor_url();
    let deliver_user = normalize_deliver_param(args.val("deliver"));
    let failure_deliver_user = normalize_deliver_param(args.val("failure_deliver"));
    let canonical = canonical_skills(args.val("skill"), args.val("skills"));
    let no_agent = py_truthy(args.val("no_agent"));
    let script_truthy = script_raw.as_deref().is_some_and(|value| !value.is_empty());

    if no_agent && !script_truthy {
        return Err(tool_error(
            "create with no_agent=True requires a script — the script is the job. In no_agent mode the LLM is skipped entirely: prompt and skills are ignored, non-empty stdout is delivered verbatim, empty stdout sends nothing (watchdog pattern), and a non-zero exit or timeout sends an error alert.",
        ));
    }
    if !no_agent && prompt_raw.as_deref().is_none_or(str::is_empty) && canonical.is_empty() {
        return Err(tool_error(
            "create requires either prompt or at least one skill",
        ));
    }

    if let Some(prompt) = prompt_raw.as_deref()
        && !prompt.is_empty()
        && let Some(error) = scan_cron_prompt(prompt)
    {
        return Err(tool_error(error));
    }
    if let Some(script) = script_raw.as_deref().filter(|value| !value.is_empty()) {
        validate_script_path(root, script).map_err(tool_error)?;
    }
    if let Some(monitor_script) = monitor_script_raw
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        validate_script_path(root, monitor_script).map_err(tool_error)?;
    }
    if let Some(error) = validate_bot_chat_deliver(root, deliver_user.as_deref()) {
        return Err(tool_error(error));
    }
    if let Some(error) = validate_bot_chat_deliver(root, failure_deliver_user.as_deref()) {
        return Err(tool_error(error));
    }
    if let Some(error) = inbox_script_job_error(
        no_agent,
        &[deliver_user.as_deref(), failure_deliver_user.as_deref()],
    ) {
        return Err(tool_error(error));
    }
    let context_from_value = args
        .present("context_from")
        .filter(|value| !value.is_null())
        .cloned();
    let continuity_value = args
        .present("continuity")
        .filter(|value| !value.is_null())
        .cloned();
    let mut context_from: Option<Vec<String>> = if continuity_value.is_some() {
        apply_continuity(
            context_from_value.clone(),
            py_truthy(continuity_value.as_ref()),
        )
    } else {
        normalize_context_from(context_from_value.as_ref())
    };
    if let Some(refs) = context_from.as_ref() {
        validate_context_from_refs(root, refs).map_err(tool_error)?;
    }
    if context_from.as_ref().is_some_and(Vec::is_empty) {
        context_from = None;
    }

    // create_job validations.
    let paused_value = args.present("paused").unwrap_or(&Value::Bool(false));
    let paused = match paused_value {
        Value::Bool(flag) => *flag,
        _ => return Err(tool_error("paused must be a boolean.")),
    };
    let paused_reason = match args.present("paused_reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err(tool_error("paused_reason must be a string.")),
    };
    if paused_reason.is_some() && !paused {
        return Err(tool_error("paused_reason requires paused=True."));
    }

    let (parsed_schedule, _display, _) =
        parse_schedule(&schedule_raw, now, profile_zone, profile_zone).map_err(tool_error)?;
    let kind = schedule_kind(&parsed_schedule).to_owned();

    let repeat = match args.present("repeat").filter(|value| !value.is_null()) {
        Some(value) => normalize_repeat_value(value).map_err(tool_error)?,
        None => None,
    };
    let repeat = if kind == "once" && repeat.is_none() {
        Some(1)
    } else {
        repeat
    };

    let timezone_arg = args.text_arg("timezone");
    let timezone = match timezone_arg.as_deref() {
        Some(value) => normalize_timezone(value).map_err(tool_error)?,
        None => None,
    };
    let effective_zone = timezone
        .as_deref()
        .and_then(|zone| zone.parse::<Tz>().ok())
        .unwrap_or(profile_zone);
    // Re-parse with the effective zone so natural cron validation uses the job's wall clock.
    let (parsed_schedule, display, _) =
        parse_schedule(&schedule_raw, now, effective_zone, profile_zone).map_err(tool_error)?;

    let grace = match args
        .present("grace_minutes")
        .filter(|value| !value.is_null())
    {
        Some(value) => normalize_grace_minutes(value).map_err(tool_error)?,
        None => None,
    };
    validate_grace_for_kind(&kind, grace).map_err(tool_error)?;

    let opt_trim = |value: Option<&String>| -> Option<String> {
        value
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let script = opt_trim(script_raw.as_ref());
    let monitor_script = opt_trim(monitor_script_raw.as_ref());
    let monitor_url = opt_trim(monitor_url_raw.as_ref());
    validate_mode(
        root,
        monitor_script.as_deref(),
        monitor_url.as_deref(),
        no_agent,
        script.as_deref(),
    )
    .map_err(tool_error)?;

    let enabled_toolsets =
        normalize_enabled_toolsets(args.val("enabled_toolsets")).map_err(tool_error)?;
    let workdir = match args.val("workdir") {
        Some(value) => normalize_workdir(&coerced_text(Some(value))).map_err(tool_error)?,
        None => None,
    };
    let catch_up = match args.val("catch_up") {
        Some(value) => normalize_catch_up(value).map_err(tool_error)?,
        None => None,
    };
    let wrap_raw = wrap_response_override(args.val("wrap_response"));
    let wrap_response = match wrap_raw.as_ref() {
        Some(value) => normalize_wrap_response(value).map_err(tool_error)?,
        None => None,
    };
    let attach_to_session = match args.val("attach_to_session") {
        Some(Value::Bool(flag)) => Some(*flag),
        _ => None,
    };
    let failure_deliver = resolve_cron_context_deliver(failure_deliver_user.clone());

    let prompt_text = prompt_raw.unwrap_or_default().trim().to_owned();
    if prompt_text.is_empty() && script.is_none() && canonical.is_empty() {
        return Err(tool_error(EMPTY_PAYLOAD_ERROR));
    }
    check_gateway_lifecycle(root, &prompt_text, script.as_deref()).map_err(tool_error)?;

    let label_source = if !prompt_text.is_empty() {
        prompt_text.clone()
    } else if let Some(skill) = canonical.first() {
        skill.clone()
    } else if no_agent {
        script.clone().unwrap_or_default()
    } else {
        "cron job".to_owned()
    };
    let name = match args.val("name") {
        Some(value) if !coerced_text(Some(value)).is_empty() => coerced_text(Some(value)),
        _ => {
            let name = label_source
                .chars()
                .take(50)
                .collect::<String>()
                .trim()
                .to_owned();
            if name.is_empty() {
                "cron job".to_owned()
            } else {
                name
            }
        }
    };

    let pinned = args
        .val("pinned")
        .is_some_and(|value| py_truthy(Some(value)));
    let (mut provider, mut model): (Option<String>, Option<String>) = (None, None);
    if pinned && model.is_none() {
        let (pin_provider, pin_model) = main_model_pin(root).map_err(tool_error)?;
        provider = pin_provider;
        model = pin_model;
    }

    let origin = origin_from_env(root, Some(&schedule_raw));
    let deliver_resolved = resolve_cron_context_deliver(deliver_user.clone());
    let deliver_final = match deliver_resolved {
        Some(deliver) if !deliver.is_empty() => deliver,
        _ => {
            if origin.as_ref().is_some_and(|value| py_truthy(Some(value))) {
                "origin".to_owned()
            } else {
                "local".to_owned()
            }
        }
    };

    let next_run_at =
        next_or_reject_past(&parsed_schedule, now, effective_zone).map_err(tool_error)?;
    let job_id = Uuid::new_v4().simple().to_string()[..12].to_owned();
    let created_at = now.to_rfc3339();
    let paused_reason_value = if paused {
        Some(
            paused_reason
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("Created paused; awaiting operator approval.")
                .to_owned(),
        )
    } else {
        None
    };
    let skills_value = Value::Array(canonical.iter().cloned().map(Value::String).collect());
    let mut job = Map::new();
    job.insert("id".into(), Value::String(job_id.clone()));
    job.insert("name".into(), Value::String(name));
    job.insert("prompt".into(), Value::String(prompt_text));
    job.insert("skills".into(), skills_value);
    job.insert(
        "skill".into(),
        canonical
            .first()
            .cloned()
            .map_or(Value::Null, Value::String),
    );
    job.insert("model".into(), model.map_or(Value::Null, Value::String));
    job.insert(
        "provider".into(),
        provider.map_or(Value::Null, Value::String),
    );
    job.insert("base_url".into(), Value::Null);
    job.insert("script".into(), script.map_or(Value::Null, Value::String));
    job.insert("no_agent".into(), Value::Bool(no_agent));
    job.insert(
        "monitor_script".into(),
        monitor_script.map_or(Value::Null, Value::String),
    );
    job.insert(
        "monitor_url".into(),
        monitor_url.map_or(Value::Null, Value::String),
    );
    job.insert("monitor_state".into(), Value::Null);
    job.insert(
        "context_from".into(),
        normalize_str_list_option(context_from.clone()),
    );
    job.insert("schedule".into(), parsed_schedule.clone());
    job.insert("schedule_display".into(), Value::String(display));
    job.insert("repeat".into(), json!({"times": repeat, "completed": 0}));
    job.insert("enabled".into(), Value::Bool(!paused));
    job.insert(
        "state".into(),
        Value::String(if paused { "paused" } else { "scheduled" }.to_owned()),
    );
    job.insert(
        "paused_at".into(),
        if paused {
            Value::String(created_at.clone())
        } else {
            Value::Null
        },
    );
    job.insert(
        "paused_reason".into(),
        paused_reason_value.map_or(Value::Null, Value::String),
    );
    job.insert("created_at".into(), Value::String(created_at));
    job.insert(
        "next_run_at".into(),
        if paused {
            Value::Null
        } else {
            next_run_at.map_or(Value::Null, |at| Value::String(at.to_rfc3339()))
        },
    );
    for key in [
        "last_run_at",
        "last_status",
        "last_error",
        "last_delivery_error",
        "last_delivery_unverified",
        "last_failure",
    ] {
        job.insert(key.into(), Value::Null);
    }
    job.insert("failure_streak".into(), json!(0));
    job.insert("deliver".into(), Value::String(deliver_final));
    job.insert("origin".into(), origin.unwrap_or(Value::Null));
    job.insert("enabled_toolsets".into(), enabled_toolsets);
    job.insert("workdir".into(), workdir.map_or(Value::Null, Value::String));
    for (key, value) in [
        ("attach_to_session", attach_to_session.map(Value::Bool)),
        ("failure_deliver", failure_deliver.map(Value::String)),
        ("timezone", timezone.map(Value::String)),
        ("grace_minutes", grace.map(|minutes| json!(minutes))),
        ("catch_up", catch_up.map(Value::Bool)),
        ("wrap_response", wrap_response.map(Value::Bool)),
    ] {
        if let Some(value) = value {
            job.insert(key.into(), value);
        }
    }

    with_jobs_lock(root, || {
        let mut store = load_for_create(root)?;
        jobs_mut(&mut store)?.push(Value::Object(job.clone()));
        save_store(root, &store)
    })
    .map_err(|error| tool_error(format!("{error:#}")))?;

    let job_value = normalize_job_record(Value::Object(job));
    let job_map = job_value.as_object().cloned().unwrap_or_default();
    let mut message_parts = vec![format!(
        "Cron job '{}' created.",
        job_map
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&job_id)
    )];
    if !job_map
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        message_parts
            .push("Created PAUSED — resume to schedule, or explicitly run now.".to_owned());
    }
    if let Some(note) = local_delivery_notice(&job_value, deliver_user.as_deref()) {
        message_parts.push(note);
    }
    let mut result = Map::new();
    result.insert("success".into(), Value::Bool(true));
    result.insert("job_id".into(), Value::String(job_id));
    result.insert(
        "name".into(),
        job_map.get("name").cloned().unwrap_or(Value::Null),
    );
    result.insert(
        "skill".into(),
        job_map.get("skill").cloned().unwrap_or(Value::Null),
    );
    result.insert(
        "skills".into(),
        job_map
            .get("skills")
            .cloned()
            .unwrap_or(Value::Array(Vec::new())),
    );
    result.insert(
        "schedule".into(),
        job_map
            .get("schedule_display")
            .cloned()
            .unwrap_or(Value::Null),
    );
    result.insert("repeat".into(), Value::String(repeat_display(&job_map)));
    result.insert(
        "deliver".into(),
        job_map
            .get("deliver")
            .cloned()
            .unwrap_or(Value::String("local".into())),
    );
    result.insert(
        "next_run_at".into(),
        job_map.get("next_run_at").cloned().unwrap_or(Value::Null),
    );
    result.insert("job".into(), format_job(&job_value));
    result.insert("message".into(), Value::String(message_parts.join(" ")));
    for (key, value) in gateway_liveness(root, false) {
        result.insert(key, value);
    }
    Ok((
        with_guidance(result, &job_map, deliver_user.as_deref()),
        job_value,
        deliver_user,
    ))
}

fn remove_key_value(map: &mut Map<String, Value>, key: &str) -> Option<Value> {
    map.remove(key)
}

fn apply_update(
    root: &Path,
    job_id: &str,
    mut updates: Map<String, Value>,
) -> std::result::Result<Value, String> {
    let (now, profile_zone) = local_now(root).map_err(tool_error)?;
    with_jobs_lock(root, || {
        let mut store = load_for_create(root)?;
        let jobs = jobs_mut(&mut store)?;
        let index = resolve_job_index(jobs, job_id)
            .map_err(|_| anyhow!("Job not found: {job_id}"))?
            .ok_or_else(|| anyhow!("Job not found: {job_id}"))?;
        let original = jobs[index]
            .as_object()
            .context("cron job entry must be an object")?
            .clone();
        let canonical_id = coerced_text(original.get("id"));
        let canonical_id = if canonical_id.is_empty() { job_id.to_owned() } else { canonical_id };

        // `_rederive_repeat_for_schedule_change`
        if updates.contains_key("schedule") && !updates.contains_key("repeat") {
            let mut new_schedule = updates["schedule"].clone();
            if let Value::String(schedule) = &new_schedule {
                let (parsed, _, _) =
                    parse_schedule(schedule, now, profile_zone, profile_zone).map_err(|error| anyhow!(error))?;
                new_schedule = parsed;
                updates.insert("schedule".into(), new_schedule.clone());
            }
            let old_kind = original
                .get("schedule")
                .and_then(|schedule| schedule.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let new_kind = schedule_kind(&new_schedule).to_owned();
            if old_kind != new_kind {
                let mut repeat = original
                    .get("repeat")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let times = repeat.get("times").cloned().unwrap_or(Value::Null);
                let changed = if new_kind == "once" && times.is_null() {
                    repeat.insert("times".into(), json!(1));
                    true
                } else if new_kind != "once" && old_kind == "once" && times.as_i64() == Some(1) {
                    repeat.insert("times".into(), Value::Null);
                    true
                } else {
                    false
                };
                if changed {
                    repeat.entry("completed".to_owned()).or_insert(json!(0));
                    updates.insert("repeat".into(), Value::Object(repeat));
                }
            }
        }

        // `_normalize_job_updates`
        if let Some(value) = updates.get("enabled_toolsets").cloned() {
            let normalized = normalize_enabled_toolsets(Some(&value)).map_err(anyhow::Error::msg)?;
            updates.insert("enabled_toolsets".into(), normalized);
        }
        if let Some(value) = updates.get("workdir").cloned() {
            let normalized = if value.is_null()
                || value.is_boolean() && value.as_bool() == Some(false)
                || value.as_str().is_some_and(|text| text.trim().is_empty())
            {
                Value::Null
            } else {
                normalize_workdir(&coerced_text(Some(&value)))
                    .map_err(anyhow::Error::msg)?
                    .map_or(Value::Null, Value::String)
            };
            updates.insert("workdir".into(), normalized);
        }
        for key in ["monitor_script", "monitor_url", "interpreter"] {
            if let Some(value) = updates.get(key).cloned() {
                let normalized = normalize_optional_value(Some(&value), false);
                updates.insert(key.into(), normalized.map_or(Value::Null, Value::String));
            }
        }
        if let Some(value) = updates.get("reasoning_effort").cloned() {
            let text = coerced_text(Some(&value)).trim().to_ascii_lowercase();
            let normalized = if text.is_empty() {
                None
            } else if matches!(text.as_str(), "false" | "disabled") {
                Some("none".to_owned())
            } else if [
                "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
            ]
            .contains(&text.as_str())
            {
                Some(text)
            } else {
                return Err(anyhow!(
                    "Invalid reasoning_effort {value:?}. Valid levels: none, minimal, low, medium, high, xhigh, max, ultra (empty string clears the override)."
                ));
            };
            updates.insert(
                "reasoning_effort".into(),
                normalized.map_or(Value::Null, Value::String),
            );
        }
        if let Some(value) = updates.get("timezone").cloned() {
            let normalized = normalize_timezone(&coerced_text(Some(&value))).map_err(anyhow::Error::msg)?;
            updates.insert("timezone".into(), normalized.map_or(Value::Null, Value::String));
        }
        if let Some(value) = updates.get("grace_minutes").cloned() {
            let normalized = normalize_grace_minutes(&value).map_err(anyhow::Error::msg)?;
            updates.insert(
                "grace_minutes".into(),
                normalized.map_or(Value::Null, |minutes| json!(minutes)),
            );
        }
        if let Some(value) = updates.get("catch_up").cloned() {
            let normalized = normalize_catch_up(&value).map_err(anyhow::Error::msg)?;
            updates.insert("catch_up".into(), normalized.map_or(Value::Null, Value::Bool));
        }
        if let Some(value) = updates.get("wrap_response").cloned() {
            let normalized = normalize_wrap_response(&value).map_err(anyhow::Error::msg)?;
            updates.insert(
                "wrap_response".into(),
                normalized.map_or(Value::Null, Value::Bool),
            );
        }
        if let Some(value) = updates.get("repeat").cloned() {
            let completed = original
                .get("repeat")
                .and_then(|repeat| repeat.get("completed"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let times = if let Value::Object(ref object) = value {
                object.get("times").cloned().unwrap_or(Value::Null)
            } else {
                value.clone()
            };
            let times = normalize_repeat_value(&times).map_err(anyhow::Error::msg)?;
            let mut repeat = value.as_object().cloned().unwrap_or_default();
            repeat.insert(
                "times".into(),
                times.map_or(Value::Null, |times| json!(times)),
            );
            repeat.entry("completed".to_owned()).or_insert(json!(completed));
            updates.insert("repeat".into(), Value::Object(repeat));
        }

        // `_apply_pin_update`
        if let Some(pinned_value) = remove_key_value(&mut updates, "pinned") {
            let pinned = py_truthy(Some(&pinned_value));
            if !updates.contains_key("model") {
                if pinned {
                    let has_model = original
                        .get("model")
                        .and_then(Value::as_str)
                        .is_some_and(|model| !model.trim().is_empty());
                    if !has_model {
                        let (prov, model) = main_model_pin(root).map_err(anyhow::Error::msg)?;
                        updates.insert(
                            "provider".into(),
                            prov.map_or(Value::Null, Value::String),
                        );
                        updates.insert("model".into(), model.map_or(Value::Null, Value::String));
                    }
                } else {
                    updates.insert("provider".into(), Value::Null);
                    updates.insert("model".into(), Value::Null);
                }
            }
        }

        let mut merged = original.clone();
        for (key, value) in updates.iter() {
            merged.insert(key.clone(), value.clone());
        }
        apply_skill_fields(&mut merged);

        let reject_terminal = |updated: &Map<String, Value>| -> Result<()> {
            let terminal = is_terminal_job(&original) && !is_recoverable_error_job(&original);
            if !terminal {
                return Ok(());
            }
            let state = updated.get("state").and_then(Value::as_str).unwrap_or("");
            let enabled = updated.get("enabled").is_some_and(|value| py_truthy(Some(value)));
            let has_next = updated
                .get("next_run_at")
                .is_some_and(|value| py_truthy(Some(value)));
            if !matches!(state, "completed" | "error") || enabled || has_next {
                bail!(
                    "Cannot activate terminal cron job '{}' through update_job; use cron resume --run-now or --at.",
                    original.get("name").and_then(Value::as_str).unwrap_or(&canonical_id)
                );
            }
            Ok(())
        };
        reject_terminal(&merged)?;

        let mode_changed = ["monitor_script", "monitor_url", "no_agent", "script"]
            .iter()
            .any(|key| updates.contains_key(*key));
        if mode_changed {
            let monitor_script = normalize_optional_value(merged.get("monitor_script"), false);
            let monitor_url = normalize_optional_value(merged.get("monitor_url"), false);
            let script = normalize_optional_value(merged.get("script"), false);
            let no_agent = py_truthy(merged.get("no_agent"));
            validate_mode(
                root,
                monitor_script.as_deref(),
                monitor_url.as_deref(),
                no_agent,
                script.as_deref(),
            )
            .map_err(anyhow::Error::msg)?;
        }
        let payload_changed = ["prompt", "script", "skill", "skills", "no_agent"]
            .iter()
            .any(|key| updates.contains_key(*key));
        if payload_changed && job_payload_is_empty(&merged) {
            bail!("{EMPTY_PAYLOAD_ERROR}");
        }
        if updates.contains_key("timezone") || updates.contains_key("grace_minutes") {
            let schedule = merged.get("schedule").cloned().unwrap_or(Value::Null);
            let kind = schedule_kind(&schedule).to_owned();
            let timezone_value = merged.get("timezone").cloned().unwrap_or(Value::Null);
            if !timezone_value.is_null() {
                let zone = coerced_text(Some(&timezone_value));
                normalize_timezone(&zone).map_err(anyhow::Error::msg)?;
            }
            let grace_value = merged.get("grace_minutes").cloned().unwrap_or(Value::Null);
            let grace = if grace_value.is_null() {
                None
            } else {
                normalize_grace_minutes(&grace_value).map_err(anyhow::Error::msg)?
            };
            validate_grace_for_kind(&kind, grace).map_err(anyhow::Error::msg)?;
            if merged.contains_key("timezone")
                && normalize_optional_value(merged.get("timezone"), false).is_none()
            {
                merged.remove("timezone");
            }
            if merged.contains_key("grace_minutes") && merged.get("grace_minutes").is_none_or(Value::is_null) {
                merged.remove("grace_minutes");
            }
        }
        if updates.contains_key("schedule") {
            let mut schedule_value = merged.get("schedule").cloned().unwrap_or(Value::Null);
            if let Value::String(schedule) = &schedule_value {
                let (parsed, _, _) =
                    parse_schedule(schedule, now, profile_zone, profile_zone).map_err(|error| anyhow!(error))?;
                schedule_value = parsed;
            }
            let schedule_display = updates
                .get("schedule_display")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| schedule_value.get("display").and_then(Value::as_str).map(str::to_owned))
                .or_else(|| {
                    merged
                        .get("schedule_display")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "?".to_owned());
            merged.insert("schedule".into(), schedule_value);
            merged.insert("schedule_display".into(), Value::String(schedule_display));
            if merged.get("state").and_then(Value::as_str) != Some("paused") {
                let zone = job_zone(&merged, profile_zone).map_err(anyhow::Error::msg)?;
                let next = next_or_reject_past(&merged["schedule"], now, zone)
                    .map_err(anyhow::Error::msg)?;
                merged.insert(
                    "next_run_at".into(),
                    next.map_or(Value::Null, |at| Value::String(at.to_rfc3339())),
                );
            }
            merged.remove("quota_hold_until");
        } else if updates.contains_key("timezone")
            && merged.get("state").and_then(Value::as_str) != Some("paused")
        {
            let zone = job_zone(&merged, profile_zone).map_err(anyhow::Error::msg)?;
            if let Some(schedule) = merged.get("schedule").cloned()
                && let Some(recomputed) = compute_next(&schedule, now, zone).map_err(anyhow::Error::msg)?
            {
                merged.insert(
                    "next_run_at".into(),
                    Value::String(recomputed.to_rfc3339()),
                );
            }
        }
        if ["schedule", "next_run_at", "enabled", "state", "timezone"]
            .iter()
            .any(|key| updates.contains_key(*key))
        {
            merged.remove("pending_slot");
        }
        // `_fill_missing_next_run`
        let enabled = match merged.get("enabled") {
            None => true,
            Some(value) => py_truthy(Some(value)),
        };
        let paused_state = merged.get("state").and_then(Value::as_str) == Some("paused");
        let has_next = merged.get("next_run_at").is_some_and(|value| py_truthy(Some(value)));
        if enabled && !paused_state && !has_next {
            let schedule = merged.get("schedule").cloned().unwrap_or(Value::Null);
            let zone = job_zone(&merged, profile_zone).map_err(anyhow::Error::msg)?;
            let next = compute_next(&schedule, now, zone).map_err(anyhow::Error::msg)?;
            if next.is_none() && schedule_kind(&schedule) == "once" {
                let run_at = schedule
                    .get("run_at")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                bail!(
                    "Requested one-shot time {run_at} is in the past (grace window: {ONESHOT_GRACE_SECONDS}s) and cannot be scheduled."
                );
            }
            merged.insert(
                "next_run_at".into(),
                next.map_or(Value::Null, |at| Value::String(at.to_rfc3339())),
            );
        }
        reject_terminal(&merged)?;
        jobs[index] = Value::Object(merged.clone());
        save_store(root, &store)?;
        Ok(normalize_job_record(Value::Object(merged)))
    })
    .map_err(|error| tool_error(format!("{error:#}")))
}

impl CronjobManage {
    fn action_update(&self, args: &Args, job: &Value) -> String {
        let mut updates = Map::new();
        let (now, profile_zone) = match local_now(&self.profile) {
            Ok(value) => value,
            Err(error) => return tool_error(error),
        };
        let job_map = job.as_object().cloned().unwrap_or_default();

        // Step 1: core fields.
        if let Some(prompt) = args.text_arg("prompt") {
            if let Some(error) = scan_cron_prompt(&prompt) {
                return tool_error(error);
            }
            updates.insert("prompt".into(), Value::String(prompt));
        }
        if let Some(name) = args.text_arg("name")
            && !name.trim().is_empty()
        {
            updates.insert("name".into(), Value::String(name));
        }
        if let Some(deliver_value) = args.val("deliver") {
            let normalized = normalize_deliver_param(Some(deliver_value));
            if let Some(error) = validate_bot_chat_deliver(&self.profile, normalized.as_deref()) {
                return tool_error(error);
            }
            let resolved = resolve_cron_context_deliver(normalized);
            updates.insert(
                "deliver".into(),
                resolved.map_or(Value::Null, Value::String),
            );
        }
        if let Some(failure_value) = args.val("failure_deliver") {
            let mut normalized = normalize_deliver_param(Some(failure_value));
            if let Some(value) = normalized.as_deref()
                && !value.is_empty()
            {
                if let Some(error) = validate_bot_chat_deliver(&self.profile, Some(value)) {
                    return tool_error(error);
                }
                normalized = resolve_cron_context_deliver(Some(value.to_owned()));
            }
            updates.insert(
                "failure_deliver".into(),
                normalized.map_or(Value::Null, Value::String),
            );
        }
        if let Some(value) = args.val("catch_up") {
            updates.insert("catch_up".into(), value.clone());
        }
        if let Some(value) = args.val("wrap_response") {
            updates.insert(
                "wrap_response".into(),
                wrap_response_override(Some(value)).unwrap_or(Value::Null),
            );
        }
        if args.val("skills").is_some() || args.val("skill").is_some() {
            let skills = canonical_skills(args.val("skill"), args.val("skills"));
            updates.insert(
                "skills".into(),
                Value::Array(skills.iter().cloned().map(Value::String).collect()),
            );
            updates.insert(
                "skill".into(),
                skills.first().cloned().map_or(Value::Null, Value::String),
            );
        }
        if let Some(value) = args.val("pinned") {
            updates.insert("pinned".into(), Value::Bool(py_truthy(Some(value))));
        }
        // Effective provider/base_url re-check on every update (stored legacy unsafe pair).
        let effective_provider = updates
            .get("provider")
            .or_else(|| job_map.get("provider"))
            .and_then(Value::as_str);
        let effective_base_url = updates
            .get("base_url")
            .or_else(|| job_map.get("base_url"))
            .and_then(Value::as_str);
        if let Some(error) =
            validate_cron_base_url(&self.profile, effective_provider, effective_base_url)
        {
            return tool_error(error);
        }

        // Step 2: script fields.
        let script_present = args.val("script").cloned();
        let monitor_script_present = args.monitor_script();
        let monitor_url_present = args.monitor_url();
        for (field, value) in [
            (
                "script",
                script_present
                    .clone()
                    .map(|value| Value::String(coerced_text(Some(&value)))),
            ),
            (
                "monitor_script",
                monitor_script_present.clone().map(Value::String),
            ),
        ] {
            if let Some(value) = value {
                let text = value.as_str().unwrap_or_default().to_owned();
                if !text.is_empty()
                    && let Err(error) = validate_script_path(&self.profile, &text)
                {
                    return tool_error(error);
                }
                let normalized = normalize_optional_value(Some(&Value::String(text)), false);
                updates.insert(field.into(), normalized.map_or(Value::Null, Value::String));
            }
        }
        if let Some(value) = monitor_url_present.as_deref() {
            let text = value.trim().to_owned();
            let normalized = if text.is_empty() { None } else { Some(text) };
            updates.insert(
                "monitor_url".into(),
                normalized.map_or(Value::Null, Value::String),
            );
        }
        if monitor_script_present.is_some() || monitor_url_present.is_some() {
            let pick = |key: &str| -> Option<String> {
                if let Some(value) = updates.get(key) {
                    normalize_optional_value(Some(value), false)
                } else {
                    normalize_optional_value(job_map.get(key), false)
                }
            };
            if pick("monitor_script").is_some() && pick("monitor_url").is_some() {
                return tool_error(
                    "monitor_script and monitor_url are mutually exclusive — clear one before setting the other.",
                );
            }
        }

        // Step 3: context_from / continuity.
        let context_value = args
            .present("context_from")
            .filter(|value| !value.is_null())
            .cloned();
        let continuity_value = args
            .present("continuity")
            .filter(|value| !value.is_null())
            .cloned();
        if context_value.is_some() || continuity_value.is_some() {
            let base_context = if context_value.is_none() {
                job_map.get("context_from").cloned()
            } else {
                context_value.clone()
            };
            let refs = if continuity_value.is_some() {
                apply_continuity(base_context, py_truthy(continuity_value.as_ref()))
            } else {
                normalize_context_from(base_context.as_ref())
            };
            if let Some(ref refs) = refs
                && let Err(error) = validate_context_from_refs(&self.profile, refs)
            {
                return tool_error(error);
            }
            updates.insert(
                "context_from".into(),
                match refs {
                    Some(refs) if !refs.is_empty() => {
                        Value::Array(refs.into_iter().map(Value::String).collect())
                    }
                    _ => Value::Null,
                },
            );
        }

        // Step 4: run fields.
        if let Some(value) = args.val("enabled_toolsets") {
            match normalize_enabled_toolsets(Some(value)) {
                Ok(normalized) => {
                    updates.insert("enabled_toolsets".into(), normalized);
                }
                Err(error) => return tool_error(error),
            }
        }
        if let Some(value) = args.val("attach_to_session") {
            updates.insert(
                "attach_to_session".into(),
                Value::Bool(py_truthy(Some(value))),
            );
        }
        if let Some(value) = args.val("workdir") {
            let normalized = normalize_optional_value(Some(value), false);
            updates.insert(
                "workdir".into(),
                normalized.map_or(Value::Null, Value::String),
            );
        }
        if let Some(value) = args.val("no_agent") {
            let target = py_truthy(Some(value));
            let effective_script = updates
                .get("script")
                .or_else(|| job_map.get("script"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|script| !script.is_empty());
            if target && effective_script.is_none() {
                return tool_error(
                    "Cannot set no_agent=True on a job without a script. Set `script` in the same update, or on the job first.",
                );
            }
            updates.insert("no_agent".into(), Value::Bool(target));
        }
        if let Some(value) = args.val("repeat") {
            match normalize_repeat_value(value) {
                Ok(times) => {
                    let mut repeat_state = job_map
                        .get("repeat")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    repeat_state.insert(
                        "times".into(),
                        times.map_or(Value::Null, |times| json!(times)),
                    );
                    updates.insert("repeat".into(), Value::Object(repeat_state));
                }
                Err(error) => return tool_error(error),
            }
        }
        if let Some(value) = args.val("timezone") {
            let normalized = normalize_optional_value(Some(value), false);
            match normalize_timezone(normalized.as_deref().unwrap_or("")) {
                Ok(zone) => {
                    updates.insert(
                        "timezone".into(),
                        zone.map_or(Value::String(String::new()), Value::String),
                    );
                }
                Err(error) => return tool_error(error),
            }
        }
        if let Some(value) = args.val("grace_minutes") {
            let normalized_value =
                if value.is_string() && value.as_str().is_some_and(|text| text.trim().is_empty()) {
                    Value::Null
                } else {
                    value.clone()
                };
            match normalize_grace_minutes(&normalized_value) {
                Ok(grace) => {
                    updates.insert(
                        "grace_minutes".into(),
                        grace.map_or(Value::Null, |minutes| json!(minutes)),
                    );
                    let effective_grace = if updates
                        .get("grace_minutes")
                        .is_some_and(|value| !value.is_null())
                    {
                        grace
                    } else {
                        None
                    };
                    if effective_grace.is_some() {
                        let kind = updates
                            .get("schedule")
                            .or_else(|| job_map.get("schedule"))
                            .map(schedule_kind)
                            .unwrap_or_default();
                        if kind != "cron" {
                            return tool_error("grace_minutes only applies to cron schedules.");
                        }
                    }
                }
                Err(error) => return tool_error(error),
            }
        }
        if let Some(value) = args.val("schedule") {
            let raw_schedule = coerced_text(Some(value));
            let zone = job_map
                .get("timezone")
                .and_then(Value::as_str)
                .filter(|zone| !zone.trim().is_empty())
                .and_then(|zone| zone.parse::<Tz>().ok())
                .unwrap_or(profile_zone);
            match parse_schedule(&raw_schedule, now, zone, profile_zone) {
                Ok((parsed, display, _)) => {
                    updates.insert("schedule".into(), parsed);
                    updates.insert("schedule_display".into(), Value::String(display));
                    if job_map.get("state").and_then(Value::as_str) != Some("paused") {
                        updates.insert("state".into(), Value::String("scheduled".into()));
                        updates.insert("enabled".into(), Value::Bool(true));
                    }
                }
                Err(error) => return tool_error(error),
            }
        }
        if updates.is_empty() {
            return tool_error("No updates provided.");
        }

        // Inbox script check on the effective record.
        let pick =
            |key: &str| -> Option<Value> { updates.get(key).or_else(|| job_map.get(key)).cloned() };
        let effective_no_agent = py_truthy(pick("no_agent").as_ref());
        let effective_deliver =
            pick("deliver").and_then(|value| normalize_deliver_param(Some(&value)));
        let effective_failure =
            pick("failure_deliver").and_then(|value| normalize_deliver_param(Some(&value)));
        if let Some(error) = inbox_script_job_error(
            effective_no_agent,
            &[effective_deliver.as_deref(), effective_failure.as_deref()],
        ) {
            return tool_error(error);
        }

        let job_id = job_map
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        match apply_update(&self.profile, &job_id, updates) {
            Ok(updated) => {
                let updated_map = updated.as_object().cloned().unwrap_or_default();
                let mut result = Map::new();
                result.insert("success".into(), Value::Bool(true));
                result.insert("job".into(), format_job(&updated));
                let deliver = normalize_deliver_param(args.val("deliver"));
                pretty(with_guidance(result, &updated_map, deliver.as_deref()))
            }
            Err(error) => error,
        }
    }

    fn action_list(&self, args: &Args) -> String {
        let include_disabled = args
            .present("include_disabled")
            .map(|value| py_truthy(Some(value)))
            .unwrap_or(true);
        let jobs = match load_jobs(&self.profile) {
            Ok(jobs) => jobs,
            Err(error) => return tool_error(format!("{error:#}")),
        };
        let jobs: Vec<Value> = jobs
            .into_iter()
            .map(normalize_job_record)
            .filter(|job| {
                include_disabled
                    || job
                        .get("enabled")
                        .map(|value| py_truthy(Some(value)))
                        .unwrap_or(true)
            })
            .map(|job| format_job(&job))
            .collect();
        let count = jobs.len();
        let mut result = Map::new();
        result.insert("success".into(), Value::Bool(true));
        result.insert("count".into(), json!(count));
        result.insert("jobs".into(), Value::Array(jobs.clone()));
        if !jobs.is_empty() {
            for (key, value) in gateway_liveness(&self.profile, true) {
                result.insert(key, value);
            }
        }
        pretty(Value::Object(result))
    }

    fn action_remove(&self, job: &Value) -> String {
        let job_map = job.as_object().cloned().unwrap_or_default();
        let job_id = coerced_text(job_map.get("id"));
        let name = coerced_text(job_map.get("name"));
        let schedule = job_map
            .get("schedule_display")
            .cloned()
            .unwrap_or(Value::Null);
        let outcome = with_jobs_lock(&self.profile, || {
            let mut store = load_for_create(&self.profile)?;
            let jobs = jobs_mut(&mut store)?;
            let Some(index) = resolve_job_index(jobs, &job_id).ok().flatten() else {
                return Ok(false);
            };
            jobs.remove(index);
            save_store(&self.profile, &store)?;
            let _ = hermes_sqlite::clear_notepad(&self.profile, &job_id);
            let output_dir = self.profile.join("cron").join("output").join(&job_id);
            if !job_id.is_empty()
                && !job_id.contains(['/', '\\'])
                && job_id != "."
                && job_id != ".."
                && output_dir.is_dir()
            {
                let _ = fs::remove_dir_all(&output_dir);
            }
            Ok(true)
        });
        match outcome {
            Ok(true) => pretty(json!({
                "success": true,
                "message": format!("Cron job '{name}' removed."),
                "removed_job": {"id": job_id, "name": name, "schedule": schedule},
            })),
            Ok(false) | Err(_) => tool_error(format!("Failed to remove job '{job_id}'")),
        }
    }

    fn action_pause(&self, args: &Args, job: &Value) -> String {
        let job_map = job.as_object().cloned().unwrap_or_default();
        let job_id = coerced_text(job_map.get("id"));
        let name = coerced_text(job_map.get("name"));
        if is_terminal_job(&job_map) && !is_recoverable_error_job(&job_map) {
            return tool_error(format!(
                "Cannot pause '{name}': it has finished and has no scheduled runs left."
            ));
        }
        let (now, _) = match local_now(&self.profile) {
            Ok(value) => value,
            Err(error) => return tool_error(error),
        };
        let mut updates = Map::new();
        updates.insert("enabled".into(), Value::Bool(false));
        updates.insert("state".into(), Value::String("paused".into()));
        updates.insert("paused_at".into(), Value::String(now.to_rfc3339()));
        updates.insert(
            "paused_reason".into(),
            args.reason().map_or(Value::Null, Value::String),
        );
        match apply_update(&self.profile, &job_id, updates) {
            Ok(updated) => pretty(json!({"success": true, "job": format_job(&updated)})),
            Err(error) => error,
        }
    }

    fn action_resume(&self, job: &Value) -> String {
        let job_map = job.as_object().cloned().unwrap_or_default();
        let job_id = coerced_text(job_map.get("id"));
        let (now, profile_zone) = match local_now(&self.profile) {
            Ok(value) => value,
            Err(error) => return tool_error(error),
        };
        let schedule = job_map.get("schedule").cloned().unwrap_or(Value::Null);
        let kind = schedule_kind(&schedule).to_owned();
        let stored_next = job_map
            .get("next_run_at")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let stored_elapsed = stored_next
            .as_deref()
            .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
            .is_some_and(|stamp| stamp <= now);
        let keep_stored = matches!(kind.as_str(), "cron" | "interval") && stored_elapsed;
        let zone = match job_zone(&job_map, profile_zone) {
            Ok(zone) => zone,
            Err(error) => return tool_error(error),
        };
        let next = if keep_stored {
            stored_next
        } else {
            match compute_next(&schedule, now, zone) {
                Ok(next) => next.map(|at| at.to_rfc3339()),
                Err(error) => return tool_error(error),
            }
        };
        if next.is_none() && kind == "once" {
            let run_at = schedule
                .get("run_at")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return tool_error(format!(
                "Cannot resume: one-shot time {run_at} is in the past (grace window: {ONESHOT_GRACE_SECONDS}s) and will never fire."
            ));
        }
        let mut updates = Map::new();
        updates.insert("enabled".into(), Value::Bool(true));
        updates.insert("state".into(), Value::String("scheduled".into()));
        updates.insert("paused_at".into(), Value::Null);
        updates.insert("paused_reason".into(), Value::Null);
        updates.insert(
            "next_run_at".into(),
            next.map_or(Value::Null, Value::String),
        );
        match apply_update(&self.profile, &job_id, updates) {
            Ok(updated) => pretty(json!({"success": true, "job": format_job(&updated)})),
            Err(error) => error,
        }
    }

    fn action_run(&self, args: &Args, job: &Value) -> String {
        let job_map = job.as_object().cloned().unwrap_or_default();
        let job_id = coerced_text(job_map.get("id"));
        if let Some(extra_prompt) = args.text_arg("prompt")
            && let Some(error) = scan_cron_prompt(&extra_prompt)
        {
            return tool_error(error);
        }
        let enabled = job_map
            .get("enabled")
            .map(|value| py_truthy(Some(value)))
            .unwrap_or(true);
        let paused = job_map.get("state").and_then(Value::as_str) == Some("paused")
            || job_map
                .get("paused_at")
                .is_some_and(|value| py_truthy(Some(value)));
        let terminal = is_terminal_job(&job_map) && !is_recoverable_error_job(&job_map);
        if !enabled || paused || terminal {
            let refreshed = format_job(job);
            let mut result_job = refreshed.as_object().cloned().unwrap_or_default();
            result_job.insert("executed".into(), Value::Bool(false));
            result_job.insert("execution_success".into(), Value::Bool(false));
            result_job.insert(
                "execution_skipped".into(),
                Value::String(NOT_RUNNABLE_ERROR.to_owned()),
            );
            return pretty(json!({"success": true, "job": Value::Object(result_job)}));
        }
        let (now, profile_zone) = match local_now(&self.profile) {
            Ok(value) => value,
            Err(error) => return tool_error(error),
        };
        let current_next = job_map.get("next_run_at").cloned().unwrap_or(Value::Null);
        let already_queued = job_map.get("manual_run_at").is_some()
            && job_map.get("manual_run_at") == job_map.get("next_run_at")
            && job_map.get("manual_run_restore_at").is_some();
        let restore_slot = if already_queued {
            job_map
                .get("manual_run_restore_at")
                .cloned()
                .unwrap_or(Value::Null)
        } else {
            let future = current_next
                .as_str()
                .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
                .is_some_and(|stamp| stamp > now);
            if future { current_next } else { Value::Null }
        };
        let now_text = now.to_rfc3339();
        let mut updates = Map::new();
        updates.insert("enabled".into(), Value::Bool(true));
        updates.insert("state".into(), Value::String("scheduled".into()));
        updates.insert("paused_at".into(), Value::Null);
        updates.insert("paused_reason".into(), Value::Null);
        updates.insert("next_run_at".into(), Value::String(now_text.clone()));
        updates.insert("manual_run_at".into(), Value::String(now_text.clone()));
        if !restore_slot.is_null() {
            updates.insert("manual_run_restore_at".into(), restore_slot);
        }
        if let Some(extra) = args.text_arg("prompt").filter(|value| !value.is_empty()) {
            updates.insert("manual_run_prompt".into(), Value::String(extra));
        } else {
            updates.insert("manual_run_prompt".into(), Value::Null);
        }
        let _ = profile_zone;
        match apply_update(&self.profile, &job_id, updates) {
            Ok(updated) => {
                let mut job_view = format_job(&updated);
                if let Some(object) = job_view.as_object_mut() {
                    object.insert("executed".into(), Value::Bool(false));
                    object.insert("execution_success".into(), Value::Bool(false));
                    object.insert(
                    "execution_skipped".into(),
                    Value::String(
                        "Queued for the Rust scheduler's next tick (the port has no in-process manual runner)."
                            .to_owned(),
                    ),
                );
                }
                pretty(json!({
                    "success": true,
                    "job": job_view,
                    "note": "The job is queued for the next scheduler tick; the Rust port does not run an in-process agent turn from this tool.",
                }))
            }
            Err(error) => error,
        }
    }

    async fn action_cancel(&self, args: &Args, job: &Value) -> String {
        let job_map = job.as_object().cloned().unwrap_or_default();
        let job_id = coerced_text(job_map.get("id"));
        let reason = args.reason();
        let claims = match hermes_sqlite::SqliteCronClaims::open(self.profile.clone()).await {
            Ok(claims) => claims,
            Err(error) => return tool_error(format!("{error}")),
        };
        match claims.cancel(&job_id, reason.as_deref()).await {
            Ok(Some(claim)) => pretty(json!({
                "job": format_job(job),
                "success": true,
                "cancelled": true,
                "execution_id": format!("cron-{}", claim.token),
                "status": "running",
                "pid": Value::Null,
                "detail": "Cancel requested; the run stops at its next cancel check.",
            })),
            Ok(None) => pretty(json!({
                "job": format_job(job),
                "success": true,
                "cancelled": false,
                "execution_id": Value::Null,
                "detail": "No run of this job is in flight — nothing to cancel.",
            })),
            Err(error) => tool_error(format!("{error}")),
        }
    }
}

fn script_description(home: &str) -> String {
    format!(
        "Optional script run each tick; stdout is injected into the agent's prompt as context (with no_agent=True the script IS the job). Relative paths resolve under {home}/scripts/; .sh/.bash via bash, else Python. On update, '' clears."
    )
}

fn definition_for(profile: &Path) -> Value {
    let script = script_description(&display_home(profile));
    json!({
        "name": TOOL,
        "description": "Schedule recurring or one-off agent tasks (cron jobs): create, list, edit, run. action='create' schedules a job from a prompt and/or skills; 'list' inspects jobs; 'update'/'pause'/'resume'/'remove' manage one by job_id (always list first — never guess job IDs); 'run' fires a job immediately in the BACKGROUND (returns a handle at once, outcome re-enters the conversation when done — do not wait or poll; optional 'prompt' adds transient context for that fire only); 'cancel' stops a job's LIVE run without touching its schedule (a no-op when nothing is in flight).\n\nJobs run in a fresh session with no current-chat context, so prompts must be self-contained, and the agent's FINAL RESPONSE is what gets delivered — cron runs are autonomous and cannot ask questions. Jobs run on the main agent model (whatever `hermes model` is set to when they fire) unless the user pins one. Prefer updating an existing job over creating near-duplicates.",
        "parameters": {
            "type": "object",
            "properties": {
                "paused": {"type": "boolean", "description": "Create only: persist disabled atomically. Resume to schedule; explicit run remains available. Default false."},
                "paused_reason": {"type": "string", "description": "Create only: auditable reason; requires paused=true."},
                "action": {
                    "type": "string",
                    "description": "One of: create, list, update, pause, resume, remove, run, cancel. When action=create, the 'schedule' and 'prompt' fields are REQUIRED."
                },
                "job_id": {
                    "type": "string",
                    "description": "Required for update/pause/resume/remove/run/cancel."
                },
                "pinned": {
                    "type": "boolean",
                    "description": "For create/update. ONLY set when the user explicitly asks to pin (or unpin) a job's model. pinned=true locks the CURRENT main agent model (and its provider) onto the job so later `hermes model` / `/model` changes never touch it; pinned=false releases the lock so the job follows the main agent model again. Never set it on your own initiative: by default jobs follow the main model."
                },
                "prompt": {
                    "type": "string",
                    "description": "For create/update: the full self-contained prompt (when it runs goes in 'schedule'; data windows like 'since yesterday' stay here; paired with any skills as the task instruction). For run: optional transient context for that single fire (never persisted)."
                },
                "schedule": {
                    "type": "string",
                    "description": "REQUIRED for create. Schedule forms: (1) recurring interval — '30m', 'every 2h', 'every hour' (EVERY 30 minutes / 2 hours / hour, forever by default); (2) explicit one-shot by duration — 'in 30m', 'in 2h' (fires ONCE that far from now; use this for 'remind me in N minutes' — do NOT hand-compute an absolute timestamp); (3) natural day/time — 'every monday 9am', 'weekdays at 9am', 'every day at 9am' (recurring weekly/daily); (4) cron syntax — '0 9 * * *' (daily 9am); (5) absolute one-shot — ISO timestamp '2026-06-01T09:00:00'."
                },
                "name": {
                    "type": "string",
                    "description": "Optional human-friendly name"
                },
                "repeat": {
                    "type": "integer",
                    "description": "Optional repeat count. Omit for defaults (once for one-shot, forever for recurring)."
                },
                "deliver": {
                    "type": "string",
                    "description": "Where the job's output is POSTED as a one-way message (the job itself always runs in a fresh session with no chat context). Omit to address the chat/topic this job was created from. Otherwise: 'local' (save only, no delivery), 'all' (every connected home channel, resolved at fire time), 'bot-chat' or 'bot-chat:<profile>' (inject into a Bot Chat as a real message), 'room:<room_id>' (post into a Bot Mode Group Chat; it starts a round only for members the output @mentions), 'inbox' (file the run into the Desktop/Web Inbox, where the user can reply to it), or platform:chat_id:thread_id (e.g. 'telegram:-1001234567890:17585'). Comma-combine like 'origin,all'. From a CLI or TUI chat the default writes the result into that chat's history as a note, seen when the chat is reopened and by its next turn, not as a live message; from a Desktop/Web chat (not Bot Chat) the default is 'inbox'."
                },
                "failure_deliver": {
                    "type": "string",
                    "description": "Optional override target for FAILURE notices only (same grammar as deliver). When set, engine failure/interruption notices go here instead of the deliver target; 'local' suppresses them entirely (state still recorded in cron list/run history). Use for jobs delivering into shared channels where failure noise is unwanted. Omit = failures follow deliver (default). On update, '' clears."
                },
                "skills": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional ordered skill names loaded before the cron prompt. On update, [] clears."
                },
                "catch_up": {
                    "type": "boolean",
                    "description": "Runs missed while the machine was off: true = run once on return, false = skip. Omit for the default (recurring run once, one-shots skip)."
                },
                "wrap_response": {
                    "type": "string",
                    "enum": ["on", "off", "inherit"],
                    "description": "Per-job override for the 'Cronjob Response: <name>' header and 'To stop or manage this job...' footer around delivered output. 'on' wraps; 'off' delivers the raw output verbatim (useful for briefings meant to read clean); 'inherit' removes an override so the job follows the global cron.wrap_response again. Omit to leave it unchanged (a new job inherits)."
                },
                "script": {
                    "type": "string",
                    "description": script
                },
                "monitor": {
                    "type": "string",
                    "description": "Optional change-detector that gates the agent: an http(s) URL (fetched each tick) or a script path (same rules as `script`, run each tick) — cheap, no LLM. Output identical to the previous tick skips the agent run entirely; changed output wakes the agent with a diff injected into the prompt. First tick always runs (baseline). Output must be deterministic (no timestamps) or every tick looks changed. Incompatible with no_agent. On update, '' clears."
                },
                "no_agent": {
                    "type": "boolean",
                    "default": false,
                    "description": "True = no LLM: the scheduler runs `script` (required) on schedule and delivers its stdout verbatim; empty stdout sends nothing (watchdog pattern). Use for script-only pings with fixed output; keep False for anything needing reasoning."
                },
                "context_from": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional job ID(s) whose most recent completed output is injected as context each run — chains jobs (A collects, B processes). For a job's OWN previous output prefer `continuity`. On update, [] clears."
                },
                "continuity": {
                    "type": "boolean",
                    "description": "True = each run sees the job's own previous output, so it can dedupe and continue where it left off (scouts, monitors, incremental digests). Default false. On update, false turns it off."
                },
                "enabled_toolsets": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional toolset names to restrict the job's agent to (e.g. [\"web\", \"terminal\"]) — cuts token overhead. Infer from the prompt. Omit for all default tools. [] = an explicit zero-tool allowlist (the job's agent gets no toolsets, MCP servers included unless named); it is preserved as [], never widened back to the default."
                },
                "workdir": {
                    "type": "string",
                    "description": "Optional absolute existing path to run the job from: injects that directory's AGENTS.md/context files and anchors terminal/file tools there. On update, '' clears."
                },
                "timezone": {
                    "type": "string",
                    "description": "Optional IANA zone (e.g. 'America/New_York') the cron expression is read in, instead of the profile's. On update, '' clears."
                },
                "attach_to_session": {
                    "type": "boolean",
                    "description": "True = the job's delivery is CONTINUABLE — the user can reply and the agent has the brief in context (threads on thread-capable platforms, mirrored into the DM elsewhere). Use for conversational recurring jobs (briefings); leave unset for fire-and-forget alerts. Scope: the job's own conversation only — the origin chat, the home-channel fallback when deliver='origin' captured no origin (script-created jobs), a user-written bare platform target (deliver='slack' — that platform's home channel), or the job's single explicit platform:chat target (this flag is the only way to attach an explicit target). Broadcast targets are never attached; no effect when deliver='local'."
                }
            },
            "required": ["action"]
        }
    })
}

pub struct CronjobManage {
    profile: PathBuf,
}

impl CronjobManage {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
        }
    }

    pub fn definition(&self) -> Value {
        definition_for(&self.profile)
    }

    pub async fn invoke(&self, arguments: &Value) -> String {
        let args = Args::parse(arguments);
        let action_raw = args.action();
        let normalized = action_raw.trim().to_lowercase();
        match normalized.as_str() {
            "create" => {
                let (now, zone) = match local_now(&self.profile) {
                    Ok(value) => value,
                    Err(error) => return tool_error(error),
                };
                match create_job(&self.profile, &args, now, zone) {
                    Ok((response, _, _)) => pretty(response),
                    Err(error) => error,
                }
            }
            "list" => self.action_list(&args),
            _ => {
                let job_id = args.job_id().filter(|value| !value.is_empty());
                let Some(job_id) = job_id else {
                    return tool_error(format!("job_id is required for action '{normalized}'"));
                };
                let job = match resolve_job_response(&self.profile, &job_id) {
                    Ok(job) => job,
                    Err(response) => return response,
                };
                match normalized.as_str() {
                    "remove" => self.action_remove(&job),
                    "update" => self.action_update(&args, &job),
                    "run" | "run_now" | "trigger" => self.action_run(&args, &job),
                    "pause" => self.action_pause(&args, &job),
                    "resume" => self.action_resume(&job),
                    "cancel" => self.action_cancel(&args, &job).await,
                    _ => tool_error(format!("Unknown cron action '{action_raw}'")),
                }
            }
        }
    }
}

/// Extract the human error message from an internal tool_error JSON string.
fn api_error_message(error: String) -> String {
    serde_json::from_str::<Value>(&error)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or(error)
}

fn api_fetch_job(root: &Path, job_id: &str) -> Result<Option<Value>, String> {
    let jobs = load_jobs(root).map_err(|error| format!("{error:#}"))?;
    Ok(jobs
        .into_iter()
        .find(|job| job.get("id").and_then(Value::as_str) == Some(job_id))
        .map(normalize_job_record))
}

/// HTTP cron API: `GET /api/jobs` list over normalized stored records.
pub fn api_cron_list(root: &Path, include_disabled: bool) -> Result<Vec<Value>, String> {
    let jobs = load_jobs(root).map_err(|error| format!("{error:#}"))?;
    Ok(jobs
        .into_iter()
        .map(normalize_job_record)
        .filter(|job| {
            include_disabled
                || job
                    .get("enabled")
                    .map(|value| py_truthy(Some(value)))
                    .unwrap_or(true)
        })
        .map(|mut job| {
            if let Some(object) = job.as_object_mut() {
                object
                    .entry("latest_execution".to_owned())
                    .or_insert(Value::Null);
                object
                    .entry("live_execution".to_owned())
                    .or_insert(Value::Null);
            }
            job
        })
        .collect())
}

/// HTTP cron API: `GET /api/jobs/{job_id}` exact-ID lookup.
pub fn api_cron_get(root: &Path, job_id: &str) -> Result<Option<Value>, String> {
    api_fetch_job(root, job_id)
}

/// HTTP cron API: `POST /api/jobs` (create).
pub fn api_cron_create(
    root: &Path,
    arguments: &Value,
    origin: Option<Value>,
) -> Result<Value, String> {
    let (now, zone) = local_now(root).map_err(api_error_message)?;
    let args = Args::parse(arguments);
    let (_, job_value, _) = create_job(root, &args, now, zone).map_err(api_error_message)?;
    let job_id = job_value
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if let Some(origin) = origin
        && !origin.is_null()
    {
        let updated = with_jobs_lock(root, || {
            let mut store = load_for_create(root)?;
            let jobs = jobs_mut(&mut store)?;
            let Some(index) = resolve_job_index(jobs, &job_id).ok().flatten() else {
                return Ok(Value::Null);
            };
            if let Some(object) = jobs[index].as_object_mut() {
                object.insert("origin".into(), origin);
            }
            let job = normalize_job_record(jobs[index].clone());
            save_store(root, &store)?;
            Ok(job)
        })
        .map_err(|error| format!("{error:#}"))?;
        if !updated.is_null() {
            return Ok(updated);
        }
    }
    Ok(job_value)
}

/// HTTP cron API: `PATCH /api/jobs/{job_id}` over the whitelisted fields.
pub fn api_cron_update(
    root: &Path,
    job_id: &str,
    updates: &Map<String, Value>,
) -> Result<Option<Value>, String> {
    let Some(job) = api_fetch_job(root, job_id)? else {
        return Ok(None);
    };
    let mut tool_args = Map::new();
    tool_args.insert("action".to_owned(), Value::String("update".into()));
    tool_args.insert("job_id".to_owned(), Value::String(job_id.to_owned()));
    let mut only_enabled = true;
    for (key, value) in updates {
        if key == "enabled" {
            continue;
        }
        only_enabled = false;
        tool_args.insert(key.clone(), value.clone());
    }
    if !only_enabled {
        let manager = CronjobManage::new(root);
        let args = Args::parse(&Value::Object(tool_args));
        let response = manager.action_update(&args, &job);
        let parsed: Value = serde_json::from_str(&response).unwrap_or(Value::Null);
        if parsed.get("success") != Some(&Value::Bool(true)) {
            return Err(api_error_message(response));
        }
    }
    if let Some(enabled) = updates.get("enabled") {
        let enabled = py_truthy(Some(enabled));
        let (now, _) = local_now(root).map_err(api_error_message)?;
        let mut fields = Map::new();
        fields.insert("enabled".into(), Value::Bool(enabled));
        if enabled {
            fields.insert("state".into(), Value::String("scheduled".into()));
            fields.insert("paused_at".into(), Value::Null);
            fields.insert("paused_reason".into(), Value::Null);
        } else {
            fields.insert("state".into(), Value::String("paused".into()));
            fields.insert("paused_at".into(), Value::String(now.to_rfc3339()));
        }
        apply_update(root, job_id, fields).map_err(api_error_message)?;
    }
    api_fetch_job(root, job_id)
}

/// HTTP cron API: `POST /api/jobs/{job_id}/pause`.
pub fn api_cron_pause(
    root: &Path,
    job_id: &str,
    reason: Option<&str>,
) -> Result<Option<Value>, String> {
    let Some(job) = api_fetch_job(root, job_id)? else {
        return Ok(None);
    };
    let mut args = Map::new();
    if let Some(reason) = reason {
        args.insert("reason".to_owned(), Value::String(reason.to_owned()));
    }
    let manager = CronjobManage::new(root);
    let response = manager.action_pause(&Args::parse(&Value::Object(args)), &job);
    let parsed: Value = serde_json::from_str(&response).unwrap_or(Value::Null);
    if parsed.get("success") != Some(&Value::Bool(true)) {
        return Err(api_error_message(response));
    }
    api_fetch_job(root, job_id)
}

/// HTTP cron API: `POST /api/jobs/{job_id}/resume`.
pub fn api_cron_resume(root: &Path, job_id: &str) -> Result<Option<Value>, String> {
    let Some(job) = api_fetch_job(root, job_id)? else {
        return Ok(None);
    };
    let manager = CronjobManage::new(root);
    let response = manager.action_resume(&job);
    let parsed: Value = serde_json::from_str(&response).unwrap_or(Value::Null);
    if parsed.get("success") != Some(&Value::Bool(true)) {
        return Err(api_error_message(response));
    }
    api_fetch_job(root, job_id)
}

/// HTTP cron API: `DELETE /api/jobs/{job_id}`.
pub fn api_cron_remove(root: &Path, job_id: &str) -> Result<bool, String> {
    let Some(job) = api_fetch_job(root, job_id)? else {
        return Ok(false);
    };
    let manager = CronjobManage::new(root);
    let response = manager.action_remove(&job);
    let parsed: Value = serde_json::from_str(&response).unwrap_or(Value::Null);
    if parsed.get("success") != Some(&Value::Bool(true)) {
        return Err(api_error_message(response));
    }
    Ok(true)
}

/// HTTP cron API: `POST /api/jobs/{job_id}/run` (queues the job for the next scheduler tick).
pub fn api_cron_trigger(
    root: &Path,
    job_id: &str,
    extra_prompt: Option<&str>,
) -> Result<Option<Value>, String> {
    let Some(job) = api_fetch_job(root, job_id)? else {
        return Ok(None);
    };
    let mut args = Map::new();
    if let Some(prompt) = extra_prompt {
        args.insert("prompt".to_owned(), Value::String(prompt.to_owned()));
    }
    let manager = CronjobManage::new(root);
    let response = manager.action_run(&Args::parse(&Value::Object(args)), &job);
    let parsed: Value = serde_json::from_str(&response).unwrap_or(Value::Null);
    if parsed.get("success") != Some(&Value::Bool(true)) {
        return Err(api_error_message(response));
    }
    api_fetch_job(root, job_id)
}

/// Upstream `check_cronjob_requirements()`: interactive/gateway/exec-ask session markers or the
/// cron-session marker. The Rust registry offers the tool to its own surfaces directly.
pub fn check_cronjob_requirements() -> bool {
    truthy_env("HERMES_INTERACTIVE")
        || truthy_env("HERMES_GATEWAY_SESSION")
        || truthy_env("HERMES_EXEC_ASK")
        || truthy_env("HERMES_CRON_SESSION")
}

#[cfg(test)]
mod lifecycle_guard_tests {
    use super::check_cron_lifecycle;
    use std::fs;

    fn profile(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join(name);
        fs::create_dir_all(root.join("scripts")).unwrap();
        (dir, root)
    }

    #[test]
    fn profile_flag_blocks_self_and_allows_siblings() {
        let (_dir, root) = profile("ops");
        assert!(check_cron_lifecycle(&root, "hermes -p ops gateway restart", None).is_err());
        assert!(check_cron_lifecycle(&root, "hermes --profile=ops gateway stop", None).is_err());
        assert!(check_cron_lifecycle(&root, "hermes -p other gateway restart", None).is_ok());
        assert!(check_cron_lifecycle(&root, "hermes gateway restart", None).is_err());
    }

    #[test]
    fn inert_heredoc_runbook_allowed_but_written_then_run_and_code_consumers_block() {
        let (dir, root) = profile("default");
        let runbook = format!(
            "cat > {}/runbook.txt <<'EOF'\na human can run: hermes gateway restart\nEOF\ncat {}/runbook.txt",
            dir.path().display(),
            dir.path().display()
        );
        assert!(check_cron_lifecycle(&root, &runbook, None).is_ok());

        let script = dir.path().join("gw.sh");
        let written = format!(
            "cat > {} <<'EOF'\n#!/bin/sh\nhermes gateway restart\nEOF\nbash {}",
            script.display(),
            script.display()
        );
        assert!(check_cron_lifecycle(&root, &written, None).is_err());

        let code_consumer = "python3 - <<'PY'\nimport os\nos.system('hermes gateway restart')\nPY";
        assert!(check_cron_lifecycle(&root, code_consumer, None).is_err());
        let unquoted = format!(
            "cat > {}/x.sh <<EOF\nhermes gateway restart\nEOF\nbash {}/x.sh",
            dir.path().display(),
            dir.path().display()
        );
        assert!(check_cron_lifecycle(&root, &unquoted, None).is_err());
    }

    #[test]
    fn referenced_and_unscannable_own_scripts_fail_closed() {
        let (dir, root) = profile("default");
        let referenced = root.join("scripts/helper.sh");
        fs::write(&referenced, "hermes gateway restart\n").unwrap();
        assert!(check_cron_lifecycle(&root, "run helper.sh now", None).is_err());

        let oversized = root.join("scripts/big.sh");
        fs::write(&oversized, vec![b'a'; 1024 * 1024 + 10]).unwrap();
        let error = check_cron_lifecycle(&root, "run", Some("big.sh")).unwrap_err();
        assert!(error.contains("could not scan"), "{error}");

        let database = root.join("scripts/state.py");
        fs::write(&database, b"SQLite format 3\0rest").unwrap();
        let error = check_cron_lifecycle(&root, "run", Some("state.py")).unwrap_err();
        assert!(error.contains("SQLite"), "{error}");
        let _ = dir;
    }
}
