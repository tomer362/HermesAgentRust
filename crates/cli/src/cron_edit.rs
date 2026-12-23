//! `hermes cron create|edit|remove|pause|resume` over the profile's `cron/jobs.json`.
//!
//! Ports `cron/jobs.py` (`create_job` 1775, `update_job` 2086, `pause_job` 2141, `resume_job`
//! 2163, `rearm_oneshot` 2248, `remove_job` 2283) and the CLI handlers in `hermes_cli/cron.py`
//! (`cron_create` 812, `cron_edit` 839, `_job_action` 880, `cron_resume` 932). Every
//! load-modify-save runs under the upstream jobs lock (`cron_list::with_jobs_lock`), and jobs are
//! looked up by exact ID, then case-insensitive name (`resolve_job_ref`, 1936).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{
    DateTime, Duration, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc,
};
use chrono_tz::Tz;
use hermes_config::model::ModelConfig;
use hermes_runtime::cron_expression::CronExpression;
use hermes_runtime::cron_planning::next_interval;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::cron_list::with_jobs_lock;

/// Upstream `ONESHOT_GRACE_SECONDS`.
const ONESHOT_GRACE_SECONDS: i64 = 120;

fn jobs_path(root: &Path) -> PathBuf {
    root.join("cron").join("jobs.json")
}

fn load(root: &Path) -> Result<Value> {
    let path = jobs_path(root);
    let metadata = fs::symlink_metadata(&path)
        .with_context(|| format!("no cron jobs store at {}", path.display()))?;
    if !metadata.file_type().is_file() {
        bail!("cron jobs file must be a regular file");
    }
    serde_json::from_slice(&fs::read(&path).context("read cron jobs file")?)
        .context("parse cron jobs file")
}

fn jobs_mut(store: &mut Value) -> Result<&mut Vec<Value>> {
    match store {
        Value::Array(jobs) => Ok(jobs),
        Value::Object(root) => match root.get_mut("jobs") {
            Some(Value::Array(jobs)) => Ok(jobs),
            Some(_) => bail!("cron jobs field must be an array"),
            None => bail!("cron jobs file has no jobs array"),
        },
        _ => bail!("cron jobs file must contain an object or array"),
    }
}

fn job_id(job: &Value) -> Option<&str> {
    job.get("id").and_then(Value::as_str)
}

/// Resolve by ID or name (upstream `resolve_job_ref`); not found is an error.
fn find_index(jobs: &[Value], target: &str) -> Result<usize> {
    crate::cron_list::resolve_job_index(jobs, target)?.ok_or_else(|| {
        anyhow!("Job with ID or name '{target}' not found. Use `hermes cron list` to inspect jobs.")
    })
}

fn save(root: &Path, store: &Value) -> Result<()> {
    crate::cron_list::write_jobs(root, store).context("write cron jobs file")
}

fn local_now(root: &Path) -> Result<(DateTime<FixedOffset>, Tz)> {
    let config = ModelConfig::parse_for_profile(root, &crate::profiles::read_config(root)?)
        .context("read profile model settings")?;
    let zone = config
        .timezone
        .as_deref()
        .map(str::parse::<Tz>)
        .transpose()
        .context("profile timezone must be a valid IANA timezone")?
        .unwrap_or(Tz::UTC);
    Ok((Utc::now().with_timezone(&zone).fixed_offset(), zone))
}

/// Upstream `normalize_timezone` (`jobs_time.py:58`): `None`/`""` inherit the profile.
fn normalize_timezone(value: &str) -> Result<Option<Tz>> {
    let name = value.trim();
    if name.is_empty() {
        return Ok(None);
    }
    name.parse::<Tz>().map(Some).map_err(|_| {
        anyhow!(
            "Unknown timezone '{name}'. Use an IANA key from `zoneinfo.available_timezones()`, e.g. 'Asia/Hong_Kong'."
        )
    })
}

/// Upstream `normalize_grace_minutes` (`jobs_time.py:81`): `""` clears, 0-1440 inclusive.
fn normalize_grace_minutes(value: &str) -> Result<Option<i64>> {
    let text = value.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let minutes: i64 = text
        .parse()
        .map_err(|_| anyhow!("grace_minutes must be a whole number of minutes, not '{value}'."))?;
    ensure!(
        (0..=24 * 60).contains(&minutes),
        "grace_minutes must be between 0 and 1440 (0 = never catch up), got {minutes}."
    );
    Ok(Some(minutes))
}

/// Upstream `validate_schedule_knobs` (`jobs_invariants.py:45`): `grace_minutes` only applies to
/// cron schedules. The timezone may be pinned on any kind.
fn validate_grace_for_kind(kind: &str, grace: Option<i64>) -> Result<()> {
    ensure!(
        grace.is_none() || kind == "cron",
        "grace_minutes only applies to cron schedules (a fixed wall clock that can be missed); this job's schedule kind is '{kind}'."
    );
    Ok(())
}

/// Upstream `compute_next_run` for an already-parsed schedule value.
fn compute_next(
    schedule: &Value,
    now: DateTime<FixedOffset>,
    zone: Tz,
) -> Result<Option<DateTime<FixedOffset>>> {
    Ok(match schedule.get("kind").and_then(Value::as_str) {
        Some("cron") => {
            let expression = schedule
                .get("expr")
                .and_then(Value::as_str)
                .context("cron job has no expression")?;
            let cron = CronExpression::parse(expression)
                .with_context(|| format!("invalid cron expression '{expression}'"))?;
            cron.next_after(now, zone).ok()
        }
        Some("interval") => {
            let minutes = schedule
                .get("minutes")
                .and_then(Value::as_i64)
                .filter(|minutes| *minutes > 0)
                .context("interval minutes must be positive")?;
            next_interval(now, None, minutes)
        }
        Some("once") => schedule
            .get("run_at")
            .and_then(Value::as_str)
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .filter(|at| *at >= now - Duration::seconds(ONESHOT_GRACE_SECONDS)),
        _ => None,
    })
}

/// The zone a job's schedule is expressed in: its own pin, else the profile's.
fn job_zone(job: &serde_json::Map<String, Value>, profile: Tz) -> Result<Tz> {
    Ok(job
        .get("timezone")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|zone| !zone.is_empty())
        .map(str::parse::<Tz>)
        .transpose()
        .context("stored job timezone is not a valid IANA timezone")?
        .unwrap_or(profile))
}

fn is_terminal(job: &serde_json::Map<String, Value>) -> bool {
    matches!(
        job.get("state").and_then(Value::as_str),
        Some("completed" | "error")
    ) && !is_recoverable_error(job)
}

/// Upstream `_is_recoverable_error_job` (`jobs.py:567`).
fn is_recoverable_error(job: &serde_json::Map<String, Value>) -> bool {
    job.get("state").and_then(Value::as_str) == Some("error")
        && matches!(
            job.get("schedule")
                .and_then(|schedule| schedule.get("kind"))
                .and_then(Value::as_str),
            Some("cron" | "interval")
        )
}

/// Options accepted by `cron create`.
pub struct CreateRequest {
    pub schedule: String,
    pub prompt: Option<String>,
    pub name: Option<String>,
    pub deliver: Option<String>,
    pub repeat: Option<i64>,
    pub paused: bool,
    pub paused_reason: Option<String>,
    pub timezone: Option<String>,
    pub grace_minutes: Option<String>,
    pub catch_up: Option<bool>,
    pub wrap_response: Option<bool>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub pinned: bool,
    pub skills: Vec<String>,
    pub script: Option<String>,
    pub no_agent: bool,
    pub monitor_script: Option<String>,
    pub monitor_url: Option<String>,
    pub workdir: Option<String>,
    pub interpreter: Option<String>,
    pub continuity: bool,
    pub failure_deliver: Option<String>,
    pub reasoning_effort: Option<String>,
}

fn normalize_skills(skills: &[String]) -> Vec<String> {
    let mut normalized = Vec::new();
    for skill in skills {
        let skill = skill.trim();
        if !skill.is_empty() && !normalized.iter().any(|entry| entry == skill) {
            normalized.push(skill.to_owned());
        }
    }
    normalized
}

fn parse_duration(text: &str) -> Result<i64> {
    let text = text.trim().to_lowercase();
    let split = text
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, unit) = text.split_at(split);
    let value: i64 = if digits.is_empty() {
        1
    } else {
        digits.parse().context("duration number is too large")?
    };
    let multiplier = match unit.trim() {
        "m" | "min" | "mins" | "minute" | "minutes" => 1,
        "h" | "hr" | "hrs" | "hour" | "hours" => 60,
        "d" | "day" | "days" => 1440,
        _ => bail!(
            "Invalid duration: '{text}'. Use format like '30m', '2h', '1d', or a bare unit like 'hour' (defaults to 1)."
        ),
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

fn parse_timestamp(text: &str, zone: Tz) -> Result<DateTime<FixedOffset>> {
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
    .with_context(|| format!("Invalid timestamp '{text}'"))?;
    match zone.from_local_datetime(&naive) {
        LocalResult::Single(local) => Ok(local.fixed_offset()),
        LocalResult::Ambiguous(early, _) => Ok(early.fixed_offset()),
        LocalResult::None => bail!("timestamp '{text}' falls in a daylight-saving gap"),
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

/// Upstream `parse_schedule` (`jobs.py:791`). `zone` is the zone the first cron occurrence is
/// computed in (the job's pin, else the profile's); naive timestamps always take the PROFILE
/// zone (`profile_zone`), as upstream does (lines 825-834).
fn parse_schedule(
    schedule: &str,
    now: DateTime<FixedOffset>,
    zone: Tz,
    profile_zone: Tz,
) -> Result<(Value, String, Option<DateTime<FixedOffset>>)> {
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
            .with_context(|| format!("invalid natural-language schedule '{original}'"))?;
        let next = cron
            .next_after(now, zone)
            .with_context(|| format!("cannot compute the next run for '{original}'"))?;
        return Ok((
            json!({"kind": "cron", "expr": expression, "display": original}),
            original.to_owned(),
            Some(next),
        ));
    }
    if is_every {
        let minutes = parse_duration(rest)?;
        let next = next_interval(now, None, minutes).context("interval overflow")?;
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
            bail!("six-field cron expressions are not ported; use a five-field expression");
        }
        let expression = CronExpression::parse(original)
            .with_context(|| format!("invalid cron expression '{original}'"))?;
        let next = expression
            .next_after(now, zone)
            .with_context(|| format!("cannot compute the next run for '{original}'"))?;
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
            anyhow!("Invalid duration '{duration}' after 'in '. Use e.g. 'in 30m', 'in 2h'.")
        })?;
        let run_at = now
            .checked_add_signed(Duration::minutes(minutes))
            .context("one-shot timestamp overflow")?;
        let display = format!("once in {duration}");
        return Ok((
            json!({"kind": "once", "run_at": run_at.to_rfc3339(), "display": display}),
            display,
            Some(run_at),
        ));
    }

    let minutes = parse_duration(original).map_err(|_| {
        anyhow!(
            "Invalid schedule '{original}'. Use:\n  - Interval: '30m', 'every 30m', 'every 2h' (recurring)\n  - One-shot delay: 'in 30m', 'in 2h' (fires once)\n  - Weekly/daily: 'every monday 9am', 'weekdays at 9am' (recurring)\n  - Cron: '0 9 * * *' (cron expression)\n  - Timestamp: '2026-02-03T14:00:00' (one-shot at time)"
        )
    })?;
    let next = next_interval(now, None, minutes).context("interval overflow")?;
    let display = format!("every {minutes}m");
    Ok((
        json!({"kind": "interval", "minutes": minutes, "display": display}),
        display,
        Some(next),
    ))
}

fn clean(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Upstream `_normalize_workdir` (`jobs.py:1662`).
fn normalize_workdir(value: &str) -> Result<Option<String>> {
    let raw = value.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let expanded = match raw.strip_prefix("~/").or((raw == "~").then_some("")) {
        Some(rest) => std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(rest))
            .unwrap_or_else(|| PathBuf::from(raw)),
        None => PathBuf::from(raw),
    };
    ensure!(
        expanded.is_absolute(),
        "Cron workdir must be an absolute path (got '{raw}'). Cron jobs run detached from any shell cwd, so relative paths are ambiguous."
    );
    let resolved = fs::canonicalize(&expanded)
        .map_err(|_| anyhow!("Cron workdir does not exist: {}", expanded.display()))?;
    ensure!(
        resolved.is_dir(),
        "Cron workdir is not a directory: {}",
        resolved.display()
    );
    let stored = resolved.to_string_lossy().into_owned();
    // Windows canonicalization yields `\\?\C:\...`; store the plain path.
    let stored = match stored.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => rest.to_owned(),
        _ => stored,
    };
    Ok(Some(stored))
}

/// Upstream `_normalize_reasoning_effort` (`jobs.py:1695`).
fn normalize_reasoning_effort(value: &str) -> Result<Option<String>> {
    let text = value.trim().to_lowercase();
    if text.is_empty() {
        return Ok(None);
    }
    if matches!(text.as_str(), "false" | "disabled") {
        return Ok(Some("none".to_owned()));
    }
    ensure!(
        [
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"
        ]
        .contains(&text.as_str()),
        "Invalid reasoning_effort '{value}'. Valid levels: none, minimal, low, medium, high, xhigh, max, ultra (empty string clears the override)."
    );
    Ok(Some(text))
}

/// Upstream `_validate_job_mode_invariants` (`jobs_invariants.py:21`).
fn validate_mode(
    root: &Path,
    monitor_script: Option<&str>,
    monitor_url: Option<&str>,
    no_agent: bool,
    script: Option<&str>,
) -> Result<()> {
    ensure!(
        !(monitor_script.is_some() && monitor_url.is_some()),
        "monitor_script and monitor_url are mutually exclusive \u{2014} a job can only have one monitor source."
    );
    ensure!(
        !((monitor_script.is_some() || monitor_url.is_some()) && no_agent),
        "monitor_script/monitor_url cannot be combined with no_agent=True \u{2014} the whole point of a monitor job is to suppress or wake the AGENT based on source changes. Use a plain no_agent script job instead."
    );
    ensure!(
        !no_agent || script.is_some(),
        "no_agent=True requires a script \u{2014} with no agent and no script there is nothing for the job to run."
    );
    if let Some(script) = script
        && script.trim().chars().any(char::is_whitespace)
    {
        let candidate = PathBuf::from(script);
        let exists = if candidate.is_absolute() {
            candidate.is_file()
        } else {
            root.join("scripts").join(&candidate).is_file()
        };
        ensure!(
            exists,
            "script must name a file under {}/scripts/ (e.g. 'watchdog.sh'), not a shell command line: '{script}' has no such file. Write the command into a script there and pass its filename.",
            root.display()
        );
    }
    Ok(())
}

/// `pinned=True` locks the main agent's `(provider, model)` onto the job (upstream
/// `_main_model_pin`, `jobs_model_pin.py:12`); `(None, None)` when no model is configured, in
/// which case the job stays unpinned rather than failing.
fn main_model_pin(root: &Path) -> Result<(Option<String>, Option<String>)> {
    let config = ModelConfig::parse_for_profile(root, &crate::profiles::read_config(root)?)
        .context("read profile model settings")?;
    let model = clean(config.model.as_deref());
    Ok(match model {
        Some(model) => (
            clean(config.provider.as_deref()).map(|provider| provider.to_lowercase()),
            Some(model),
        ),
        None => (None, None),
    })
}

fn detail_lines(job: &serde_json::Map<String, Value>) {
    let text = |key: &str| {
        job.get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    if let Some(value) = text("script") {
        println!("  Script: {value}");
    }
    for key in ["monitor_script", "monitor_url"] {
        if let Some(value) = text(key) {
            println!("  Monitor: {value} (agent runs only on output change)");
        }
    }
    if job.get("no_agent").and_then(Value::as_bool) == Some(true) {
        println!("  Mode: no-agent (script stdout delivered directly)");
    }
    if job
        .get("context_from")
        .and_then(Value::as_array)
        .is_some_and(|refs| refs.iter().any(|item| item == "self"))
    {
        println!("  Continuity: on (each run sees the previous run's output)");
    }
    if let Some(value) = text("timezone") {
        println!("  Timezone: {value} (schedule runs on this zone's wall clock)");
    }
    if let Some(value) = text("workdir") {
        println!("  Workdir: {value}");
    }
    if let Some(value) = text("interpreter") {
        println!("  Python: {value}");
    }
}

fn skill_list(job: &serde_json::Map<String, Value>) -> Vec<String> {
    job.get("skills")
        .and_then(Value::as_array)
        .map(|skills| {
            skills
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn only_local(deliver: &str) -> Result<()> {
    ensure!(
        deliver == "local",
        "only local cron delivery is ported; '{deliver}' is not supported"
    );
    Ok(())
}

/// Upstream `normalize_repeat_value` for a CLI integer: 0 or negative means forever.
fn repeat_times(value: Option<i64>) -> Option<i64> {
    value.filter(|times| *times > 0)
}

/// Options accepted by `cron edit`.
pub struct EditRequest {
    pub job: String,
    pub schedule: Option<String>,
    pub prompt: Option<String>,
    pub name: Option<String>,
    pub deliver: Option<String>,
    pub repeat: Option<i64>,
    /// `Some("")` clears the pin.
    pub timezone: Option<String>,
    /// `Some("")` clears the override.
    pub grace_minutes: Option<String>,
    pub catch_up: Option<bool>,
    /// `Some(None)` is `--inherit-wrap-response`.
    pub wrap_response: Option<Option<bool>>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub pinned: Option<bool>,
    pub skills: Option<Vec<String>>,
    pub add_skills: Vec<String>,
    pub remove_skills: Vec<String>,
    pub clear_skills: bool,
    pub script: Option<String>,
    pub no_agent: Option<bool>,
    pub monitor_script: Option<String>,
    pub monitor_url: Option<String>,
    pub workdir: Option<String>,
    pub interpreter: Option<String>,
    pub continuity: Option<bool>,
    pub failure_deliver: Option<String>,
    pub reasoning_effort: Option<String>,
}

fn set_or_clear(job: &mut serde_json::Map<String, Value>, key: &str, value: Option<String>) {
    job.insert(key.to_owned(), value.map_or(Value::Null, Value::String));
}

/// `cron edit`: upstream `update_job` (`jobs.py:2086`) driven by the CLI/tool update steps.
pub fn edit(root: &Path, request: EditRequest) -> Result<()> {
    with_jobs_lock(root, || edit_locked(root, request))
}

fn edit_locked(root: &Path, request: EditRequest) -> Result<()> {
    let (now, profile_zone) = local_now(root)?;
    let mut store = load(root)?;
    let jobs = jobs_mut(&mut store)?;
    let index = crate::cron_list::resolve_job_index(jobs, &request.job)?
        .ok_or_else(|| anyhow!("Job not found: {}", request.job))?;
    let job = jobs[index]
        .as_object_mut()
        .context("cron job entry must be an object")?;
    let id = job
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(&request.job)
        .to_owned();
    let terminal = is_terminal(job);
    let paused = job.get("state").and_then(Value::as_str) == Some("paused");
    let mut touched = false;
    let mut payload_touched = false;

    // Core fields. A blank name is a no-op, not a clear (cronjob_tools.py:884).
    if let Some(prompt) = request.prompt.as_deref() {
        job.insert("prompt".into(), Value::String(prompt.trim().to_owned()));
        touched = true;
        payload_touched = true;
    }
    if let Some(name) = request.name.as_deref().map(str::trim)
        && !name.is_empty()
    {
        job.insert("name".into(), Value::String(name.to_owned()));
        touched = true;
    }
    if let Some(deliver) = request.deliver.as_deref() {
        let deliver = deliver.trim();
        only_local(deliver)?;
        job.insert("deliver".into(), Value::String(deliver.to_owned()));
        touched = true;
    }
    if let Some(target) = request.failure_deliver.as_deref() {
        let target = target.trim();
        if !target.is_empty() {
            only_local(target)?;
        }
        set_or_clear(job, "failure_deliver", clean(Some(target)));
        touched = true;
    }
    if let Some(catch_up) = request.catch_up {
        job.insert("catch_up".into(), json!(catch_up));
        touched = true;
    }
    if let Some(wrap) = request.wrap_response {
        match wrap {
            Some(value) => job.insert("wrap_response".into(), json!(value)),
            None => job.insert("wrap_response".into(), Value::Null),
        };
        touched = true;
    }

    // Skills (upstream cron_edit, hermes_cli/cron.py:845-858).
    let existing = skill_list(job);
    let final_skills = if request.clear_skills {
        Some(Vec::new())
    } else if let Some(skills) = &request.skills {
        Some(normalize_skills(skills))
    } else if !request.add_skills.is_empty() || !request.remove_skills.is_empty() {
        let removed = normalize_skills(&request.remove_skills);
        let mut skills: Vec<String> = existing
            .into_iter()
            .filter(|skill| !removed.contains(skill))
            .collect();
        for skill in normalize_skills(&request.add_skills) {
            if !skills.contains(&skill) {
                skills.push(skill);
            }
        }
        Some(skills)
    } else {
        None
    };
    if let Some(skills) = final_skills {
        job.insert(
            "skill".into(),
            skills.first().cloned().map_or(Value::Null, Value::String),
        );
        job.insert("skills".into(), json!(skills));
        touched = true;
        payload_touched = true;
    }

    // Model pins. `""` clears; an explicit model wins over --pin/--unpin; --pin locks the main
    // model only when the job has none (`_apply_pin_update`, jobs.py:1988-2001).
    if let Some(model) = request.model.as_deref() {
        set_or_clear(job, "model", clean(Some(model)));
        touched = true;
    }
    if let Some(provider) = request.provider.as_deref() {
        set_or_clear(job, "provider", clean(Some(provider)));
        touched = true;
    }
    if let Some(pinned) = request.pinned {
        touched = true;
        if request.model.is_none() {
            if pinned {
                let has_model = job
                    .get("model")
                    .and_then(Value::as_str)
                    .is_some_and(|model| !model.trim().is_empty());
                if !has_model && request.provider.is_none() {
                    let (provider, model) = main_model_pin(root)?;
                    set_or_clear(job, "provider", provider);
                    set_or_clear(job, "model", model);
                } else if !has_model {
                    let (_, model) = main_model_pin(root)?;
                    set_or_clear(job, "model", model);
                }
            } else {
                job.insert("provider".into(), Value::Null);
                job.insert("model".into(), Value::Null);
            }
        }
    }

    // Script / monitor / workdir / interpreter / reasoning effort (empty string clears).
    if let Some(script) = request.script.as_deref() {
        set_or_clear(job, "script", clean(Some(script)));
        touched = true;
        payload_touched = true;
    }
    if let Some(value) = request.monitor_script.as_deref() {
        set_or_clear(job, "monitor_script", clean(Some(value)));
        touched = true;
    }
    if let Some(value) = request.monitor_url.as_deref() {
        set_or_clear(job, "monitor_url", clean(Some(value)));
        touched = true;
    }
    if let Some(value) = request.workdir.as_deref() {
        set_or_clear(job, "workdir", normalize_workdir(value)?);
        touched = true;
    }
    if let Some(value) = request.interpreter.as_deref() {
        set_or_clear(job, "interpreter", clean(Some(value)));
        touched = true;
    }
    if let Some(value) = request.reasoning_effort.as_deref() {
        match normalize_reasoning_effort(value)? {
            Some(effort) => {
                job.insert("reasoning_effort".into(), Value::String(effort));
            }
            None => {
                job.insert("reasoning_effort".into(), Value::Null);
            }
        }
        touched = true;
    }
    if let Some(no_agent) = request.no_agent {
        ensure!(
            !no_agent || job.get("script").is_some_and(|script| !script.is_null()),
            "Cannot set no_agent=True on a job without a script. Set `script` in the same update, or on the job first."
        );
        job.insert("no_agent".into(), json!(no_agent));
        touched = true;
        payload_touched = true;
    }
    if let Some(continuity) = request.continuity {
        let mut refs: Vec<String> = job
            .get("context_from")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if continuity {
            if !refs.iter().any(|item| item == "self") {
                refs.push("self".to_owned());
            }
        } else {
            refs.retain(|item| item != "self");
        }
        job.insert(
            "context_from".into(),
            if refs.is_empty() {
                Value::Null
            } else {
                json!(refs)
            },
        );
        touched = true;
    }
    {
        let get = |key: &str| clean(job.get(key).and_then(Value::as_str));
        let (script, monitor_script, monitor_url) =
            (get("script"), get("monitor_script"), get("monitor_url"));
        let no_agent = job.get("no_agent").and_then(Value::as_bool) == Some(true);
        validate_mode(
            root,
            monitor_script.as_deref(),
            monitor_url.as_deref(),
            no_agent,
            script.as_deref(),
        )?;
        if payload_touched {
            let blank_prompt = job
                .get("prompt")
                .and_then(Value::as_str)
                .is_none_or(|prompt| prompt.trim().is_empty());
            ensure!(
                !(blank_prompt && script.is_none() && skill_list(job).is_empty()),
                "Cron job has nothing to run: the prompt is blank and no script or skill(s) are set. Provide a prompt, a script, or at least one skill."
            );
        }
    }

    // Repeat, schedule, timezone, grace. Timezone/grace are validated against the schedule
    // as it will be after this edit (upstream validates the merged record).
    let old_kind = job
        .get("schedule")
        .and_then(|schedule| schedule.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if let Some(timezone) = request.timezone.as_deref() {
        let zone = normalize_timezone(timezone)?;
        match zone {
            Some(zone) => job.insert("timezone".into(), Value::String(zone.name().to_owned())),
            None => job.remove("timezone"),
        };
        touched = true;
    }
    if let Some(grace) = request.grace_minutes.as_deref() {
        match normalize_grace_minutes(grace)? {
            Some(minutes) => job.insert("grace_minutes".into(), json!(minutes)),
            None => job.remove("grace_minutes"),
        };
        touched = true;
    }
    let zone = job_zone(job, profile_zone)?;
    let mut new_kind = old_kind.clone();
    if let Some(schedule) = request.schedule.as_deref() {
        ensure!(
            !terminal,
            "Cannot activate terminal cron job '{}' through update_job; use cron resume --run-now or --at.",
            job.get("name").and_then(Value::as_str).unwrap_or(&id)
        );
        let (parsed, display, _) = parse_schedule(schedule, now, zone, profile_zone)?;
        new_kind = parsed["kind"].as_str().unwrap_or_default().to_owned();
        if request.repeat.is_none() && old_kind != new_kind {
            let mut repeat = job.get("repeat").cloned().unwrap_or_else(|| json!({}));
            if !repeat.is_object() {
                repeat = json!({});
            }
            let times = repeat.get("times").cloned().unwrap_or(Value::Null);
            if new_kind == "once" && times.is_null() {
                repeat["times"] = json!(1);
            } else if new_kind != "once" && old_kind == "once" && times == json!(1) {
                repeat["times"] = Value::Null;
            }
            if repeat.get("completed").is_none() {
                repeat["completed"] = json!(0);
            }
            job.insert("repeat".into(), repeat);
        }
        job.insert("schedule".into(), parsed);
        job.insert("schedule_display".into(), Value::String(display));
        touched = true;
    }
    if request.timezone.is_some() || request.grace_minutes.is_some() {
        let grace = job.get("grace_minutes").and_then(Value::as_i64);
        validate_grace_for_kind(&new_kind, grace)?;
    }
    if let Some(times) = request.repeat {
        let mut repeat = job.get("repeat").cloned().unwrap_or_else(|| json!({}));
        if !repeat.is_object() {
            repeat = json!({});
        }
        repeat["times"] = repeat_times(Some(times)).map_or(Value::Null, |times| json!(times));
        if repeat.get("completed").is_none() {
            repeat["completed"] = json!(0);
        }
        job.insert("repeat".into(), repeat);
        touched = true;
    }
    ensure!(touched, "No updates provided.");

    // Schedule changes recompute next_run_at (unless paused) and activate; a timezone change
    // alone recomputes it in the new zone for an unpaused job (jobs.py:2112-2125).
    let schedule_value = job.get("schedule").cloned().unwrap_or(Value::Null);
    if request.schedule.is_some() {
        if !paused {
            let next = compute_next(&schedule_value, now, zone)?;
            if next.is_none() && new_kind == "once" {
                let run_at = schedule_value
                    .get("run_at")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                bail!(
                    "Requested one-shot time {run_at} is more than {ONESHOT_GRACE_SECONDS}s in the past and cannot be scheduled."
                );
            }
            job.insert("next_run_at".into(), json!(next.map(|at| at.to_rfc3339())));
            job.insert("state".into(), json!("scheduled"));
            job.insert("enabled".into(), json!(true));
        }
    } else if request.timezone.is_some()
        && !paused
        && let Some(next) = compute_next(&schedule_value, now, zone)?
    {
        job.insert("next_run_at".into(), json!(next.to_rfc3339()));
    }
    if request.schedule.is_some() || request.timezone.is_some() {
        job.remove("pending_slot");
    }
    let name = job
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_owned();
    let display = job
        .get("schedule_display")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let skills = skill_list(job);
    let snapshot = job.clone();
    save(root, &store)?;
    println!("Updated job: {id}");
    println!("  Name: {name}");
    println!("  Schedule: {display}");
    if skills.is_empty() {
        println!("  Skills: none");
    } else {
        println!("  Skills: {}", skills.join(", "));
    }
    detail_lines(&snapshot);
    Ok(())
}

/// `cron create`: upstream `create_job` (`jobs.py:1775`) + `cron_create` (`cron.py:812`).
pub fn create(root: &Path, request: CreateRequest) -> Result<()> {
    with_jobs_lock(root, || create_locked(root, request))
}

fn create_locked(root: &Path, request: CreateRequest) -> Result<()> {
    ensure!(
        request.paused_reason.is_none() || request.paused,
        "paused_reason requires paused=True."
    );
    let (now, profile_zone) = local_now(root)?;
    let pinned_zone = match request.timezone.as_deref() {
        Some(zone) => normalize_timezone(zone)?,
        None => None,
    };
    let zone = pinned_zone.unwrap_or(profile_zone);
    let (schedule, display, _) = parse_schedule(&request.schedule, now, zone, profile_zone)?;
    let kind = schedule["kind"].as_str().unwrap_or_default().to_owned();
    let repeat = repeat_times(request.repeat).or((kind == "once").then_some(1));

    let model = clean(request.model.as_deref());
    let provider = clean(request.provider.as_deref());
    let (provider, model) = if request.pinned && model.is_none() {
        main_model_pin(root)?
    } else {
        (provider, model)
    };
    let script = clean(request.script.as_deref());
    let monitor_script = clean(request.monitor_script.as_deref());
    let monitor_url = clean(request.monitor_url.as_deref());
    validate_mode(
        root,
        monitor_script.as_deref(),
        monitor_url.as_deref(),
        request.no_agent,
        script.as_deref(),
    )?;
    let grace = match request.grace_minutes.as_deref() {
        Some(value) => normalize_grace_minutes(value)?,
        None => None,
    };
    validate_grace_for_kind(&kind, grace)?;
    let workdir = match request.workdir.as_deref() {
        Some(value) => normalize_workdir(value)?,
        None => None,
    };
    let reasoning_effort = match request.reasoning_effort.as_deref() {
        Some(value) => normalize_reasoning_effort(value)?,
        None => None,
    };
    let prompt = request.prompt.as_deref().unwrap_or("").trim().to_owned();
    let skills = normalize_skills(&request.skills);
    ensure!(
        !prompt.is_empty() || script.is_some() || !skills.is_empty(),
        "Cron job has nothing to run: the prompt is blank and no script or skill(s) are set. Provide a prompt, a script, or at least one skill."
    );
    let deliver = request
        .deliver
        .as_deref()
        .unwrap_or("local")
        .trim()
        .to_owned();
    only_local(&deliver)?;
    let failure_deliver = clean(request.failure_deliver.as_deref());
    if let Some(target) = &failure_deliver {
        only_local(target)?;
    }
    let label_source = if !prompt.is_empty() {
        prompt.clone()
    } else if let Some(skill) = skills.first() {
        skill.clone()
    } else if request.no_agent {
        script.clone().unwrap_or_default()
    } else {
        "cron job".to_owned()
    };
    let name = request
        .name
        .as_deref()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            label_source
                .chars()
                .take(50)
                .collect::<String>()
                .trim()
                .to_owned()
        });
    let next = compute_next(&schedule, now, zone)?;
    if next.is_none() && kind == "once" {
        let run_at = schedule["run_at"].as_str().unwrap_or("unknown");
        bail!(
            "Requested one-shot time {run_at} is more than {ONESHOT_GRACE_SECONDS}s in the past and cannot be scheduled."
        );
    }

    let id = Uuid::new_v4().simple().to_string()[..12].to_owned();
    let created_at = now.to_rfc3339();
    let paused_reason = clean(request.paused_reason.as_deref())
        .unwrap_or_else(|| "Created paused; awaiting operator approval.".to_owned());
    let mut job = json!({
        "id": id,
        "name": name,
        "prompt": prompt,
        "skills": skills,
        "skill": skills.first(),
        "model": model,
        "provider": provider,
        "base_url": null,
        "script": script,
        "no_agent": request.no_agent,
        "monitor_script": monitor_script,
        "monitor_url": monitor_url,
        "monitor_state": null,
        "context_from": if request.continuity { json!(["self"]) } else { Value::Null },
        "schedule": schedule,
        "schedule_display": display,
        "repeat": {"times": repeat, "completed": 0},
        "enabled": !request.paused,
        "state": if request.paused { "paused" } else { "scheduled" },
        "paused_at": if request.paused { json!(created_at) } else { Value::Null },
        "paused_reason": if request.paused { json!(paused_reason) } else { Value::Null },
        "created_at": created_at,
        "next_run_at": if request.paused { Value::Null } else { json!(next.map(|at| at.to_rfc3339())) },
        "last_run_at": null,
        "last_status": null,
        "last_error": null,
        "last_delivery_error": null,
        "last_delivery_unverified": null,
        "last_failure": null,
        "failure_streak": 0,
        "deliver": deliver,
        "origin": null,
        "enabled_toolsets": null,
        "workdir": workdir,
    });
    // Optional keys are persisted only when explicitly set (jobs.py:1894-1905).
    for (key, value) in [
        ("reasoning_effort", reasoning_effort.map(Value::String)),
        ("failure_deliver", failure_deliver.map(Value::String)),
        (
            "interpreter",
            clean(request.interpreter.as_deref()).map(Value::String),
        ),
        (
            "timezone",
            pinned_zone.map(|zone| Value::String(zone.name().to_owned())),
        ),
        ("grace_minutes", grace.map(|minutes| json!(minutes))),
        ("catch_up", request.catch_up.map(Value::Bool)),
        ("wrap_response", request.wrap_response.map(Value::Bool)),
    ] {
        if let Some(value) = value {
            job[key] = value;
        }
    }
    let mut store = load_for_create(root)?;
    jobs_mut(&mut store)?.push(job.clone());
    save(root, &store)?;
    let job_map = job.as_object().context("job record")?;
    println!("Created job: {id}");
    println!("  Name: {name}");
    println!(
        "  Schedule: {}",
        job["schedule_display"].as_str().unwrap_or_default()
    );
    let skills = skill_list(job_map);
    if !skills.is_empty() {
        println!("  Skills: {}", skills.join(", "));
    }
    detail_lines(job_map);
    if request.paused {
        println!("  Created PAUSED \u{2014} resume to schedule, or explicitly run now.");
    } else {
        println!(
            "  Next run: {}",
            job["next_run_at"].as_str().unwrap_or("None")
        );
    }
    Ok(())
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

fn job_label(job: &Value, reference: &str) -> String {
    format!(
        "{} ({reference})",
        job.get("name").and_then(Value::as_str).unwrap_or(reference)
    )
}

/// `cron remove`: upstream `remove_job` (`jobs.py:2283`).
pub fn remove(root: &Path, target: &str) -> Result<()> {
    with_jobs_lock(root, || {
        let mut store = load(root)?;
        let jobs = jobs_mut(&mut store)?;
        let index =
            find_index(jobs, target).map_err(|error| anyhow!("Failed to remove job: {error}"))?;
        let removed = jobs.remove(index);
        let id = job_id(&removed).unwrap_or(target).to_owned();
        save(root, &store)?;
        hermes_sqlite::clear_notepad(root, &id).context("clear the job notepad")?;
        let output_dir = root.join("cron").join("output").join(&id);
        if !id.is_empty()
            && !id.contains(['/', '\\'])
            && id != "."
            && id != ".."
            && output_dir.is_dir()
        {
            let _ = fs::remove_dir_all(&output_dir);
        }
        println!("Removed job: {}", job_label(&removed, target));
        Ok(())
    })
}

/// `cron pause`: upstream `pause_job` (`jobs.py:2141`). A finished job has nothing to pause and
/// is left untouched.
pub fn pause(root: &Path, target: &str) -> Result<()> {
    with_jobs_lock(root, || {
        let (now, _) = local_now(root)?;
        let mut store = load(root)?;
        let jobs = jobs_mut(&mut store)?;
        let index =
            find_index(jobs, target).map_err(|error| anyhow!("Failed to pause job: {error}"))?;
        let job = jobs[index]
            .as_object_mut()
            .context("cron job entry must be an object")?;
        let name = job
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| job.get("id").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default();
        ensure!(
            !is_terminal(job),
            "Failed to pause job: Cannot pause '{name}': it has finished and has no scheduled runs left."
        );
        job.insert("enabled".into(), json!(false));
        job.insert("state".into(), json!("paused"));
        job.insert("paused_at".into(), json!(now.to_rfc3339()));
        job.insert("paused_reason".into(), Value::Null);
        job.remove("pending_slot");
        let label = job_label(&jobs[index], target);
        save(root, &store)?;
        println!("Paused job: {label}");
        Ok(())
    })
}

/// `cron resume`: upstream `resume_job` (`jobs.py:2163`), or `rearm_oneshot` (`jobs.py:2248`)
/// with `--at`/`--run-now`.
pub fn resume(root: &Path, target: &str, at: Option<&str>, run_now: bool) -> Result<()> {
    ensure!(
        !(at.is_some() && run_now),
        "Use exactly one of --at or --run-now."
    );
    with_jobs_lock(root, || resume_locked(root, target, at, run_now))
}

fn resume_locked(root: &Path, target: &str, at: Option<&str>, run_now: bool) -> Result<()> {
    let (now, profile_zone) = local_now(root)?;
    let mut store = load(root)?;
    let jobs = jobs_mut(&mut store)?;
    let rearm = at.is_some() || run_now;
    let verb = if rearm { "re-arm" } else { "resume" };
    let index =
        find_index(jobs, target).map_err(|error| anyhow!("Failed to {verb} job: {error}"))?;
    let job = jobs[index]
        .as_object_mut()
        .context("cron job entry must be an object")?;
    let zone = job_zone(job, profile_zone)?;
    if rearm {
        let spec = if run_now {
            now.to_rfc3339()
        } else {
            at.unwrap_or_default().to_owned()
        };
        let recurring_error = "Failed to re-arm job: Cannot re-arm recurring jobs: re-arm is one-shot-only; use plain resume or cron run.";
        let (parsed, display, _) = parse_schedule(&spec, now, zone, profile_zone)
            .map_err(|error| anyhow!("Failed to re-arm job: {error}"))?;
        ensure!(parsed["kind"] == "once", "{recurring_error}");
        let next = compute_next(&parsed, now, zone)?.ok_or_else(|| {
            anyhow!(
                "Failed to re-arm job: Requested one-shot time {} is more than {ONESHOT_GRACE_SECONDS}s in the past and cannot be scheduled.",
                parsed["run_at"].as_str().unwrap_or(&spec)
            )
        })?;
        ensure!(
            job.get("schedule")
                .and_then(|schedule| schedule.get("kind"))
                .and_then(Value::as_str)
                == Some("once"),
            "{recurring_error}"
        );
        for claim in ["run_claim", "fire_claim"] {
            let live = job
                .get(claim)
                .and_then(|claim| claim.get("at"))
                .and_then(Value::as_str)
                .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
                .is_some_and(|stamp| {
                    let age = (now - stamp).num_seconds();
                    (0..if claim == "run_claim" { 1800 } else { 300 }).contains(&age)
                });
            ensure!(
                !live,
                "Failed to re-arm job: Cannot re-arm one-shot over a live {} claim.",
                if claim == "run_claim" { "run" } else { "fire" }
            );
        }
        job.insert("schedule".into(), parsed);
        job.insert("schedule_display".into(), Value::String(display));
        let mut repeat = job.get("repeat").cloned().unwrap_or_else(|| json!({}));
        if !repeat.is_object() {
            repeat = json!({});
        }
        repeat["completed"] = json!(0);
        job.insert("repeat".into(), repeat);
        job.insert("run_claim".into(), Value::Null);
        job.insert("fire_claim".into(), Value::Null);
        job.insert("enabled".into(), json!(true));
        job.insert("state".into(), json!("scheduled"));
        job.insert("paused_at".into(), Value::Null);
        job.insert("paused_reason".into(), Value::Null);
        job.insert("next_run_at".into(), json!(next.to_rfc3339()));
        job.remove("pending_slot");
        let label = job_label(&jobs[index], target);
        save(root, &store)?;
        println!("Re-armed job: {label}");
        println!("  Next run: {}", next.to_rfc3339());
        return Ok(());
    }

    // A recurring job paused across one of its slots keeps that (past) slot as the due
    // instant, so the ordinary late/catch-up policy decides (jobs.py:2175-2190).
    let schedule = job.get("schedule").cloned().unwrap_or(Value::Null);
    let recurring = matches!(
        schedule.get("kind").and_then(Value::as_str),
        Some("cron" | "interval")
    );
    let stored_next = job
        .get("next_run_at")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let keep_stored = recurring
        && stored_next
            .as_deref()
            .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
            .is_some_and(|stamp| stamp <= now);
    let next = if keep_stored {
        stored_next
    } else {
        compute_next(&schedule, now, zone)?.map(|at| at.to_rfc3339())
    };
    if next.is_none() && schedule.get("kind").and_then(Value::as_str) == Some("once") {
        bail!(
            "Failed to resume job: Cannot resume: one-shot time {} is in the past (grace window: {ONESHOT_GRACE_SECONDS}s) and will never fire.",
            schedule
                .get("run_at")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
        );
    }
    ensure!(
        !is_terminal(job),
        "Failed to resume job: Cannot activate terminal cron job '{}' through update_job; use cron resume --run-now or --at.",
        job.get("name").and_then(Value::as_str).unwrap_or(target)
    );
    job.insert("enabled".into(), json!(true));
    job.insert("state".into(), json!("scheduled"));
    job.insert("paused_at".into(), Value::Null);
    job.insert("paused_reason".into(), Value::Null);
    job.insert("next_run_at".into(), json!(next));
    job.remove("pending_slot");
    let label = job_label(&jobs[index], target);
    save(root, &store)?;
    println!("Resumed job: {label}");
    if let Some(next) = next {
        println!("  Next run: {next}");
    }
    Ok(())
}
