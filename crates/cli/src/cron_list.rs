use std::fs;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::Value;

use crate::cron_doctor::{format_lateness, overdue_seconds, short_reason};

const OVERDUE_GRACE_SECONDS: i64 = 15 * 60;

const JOBS_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

thread_local! {
    static LOCK_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

static PROCESS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Serialize a jobs.json load -> modify -> save critical section, as upstream `_jobs_lock`
/// (`cron/jobs.py:298-349`): an in-process lock plus a cross-process advisory lock on
/// `<cron dir>/.jobs.lock`, polled non-blocking against `_JOBS_LOCK_TIMEOUT_SECONDS` (30s,
/// line 122). On timeout it degrades to in-process locking only so the scheduler stays alive,
/// exactly as upstream. Nested calls on one thread reuse the held lock.
pub fn with_jobs_lock<T>(root: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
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
                    // Locking unavailable (e.g. no access right): degrade at once to
                    // in-process locking, as upstream's OSError branch (jobs.py:327-330).
                    Err(std::fs::TryLockError::Error(_)) => return None,
                }
                if std::time::Instant::now() >= deadline {
                    eprintln!(
                        "warning: timed out after {}s waiting for the cron jobs lock; proceeding with in-process locking only",
                        JOBS_LOCK_TIMEOUT.as_secs()
                    );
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

/// Atomically replace `cron/jobs.json` under the jobs lock (callers doing a read-modify-write
/// wrap the whole cycle in `with_jobs_lock`; the lock is re-entrant). Write failures feed the
/// shared cron-store health tracker (unwritable detection) and a landed write clears it.
pub fn write_jobs(root: &Path, doc: &Value) -> Result<()> {
    use hermes_runtime::cron_store_health;
    let cron_dir = root.join("cron");
    with_jobs_lock(root, || {
        let write = (|| -> std::io::Result<()> {
            let path = cron_dir.join("jobs.json");
            let mut temporary = tempfile::NamedTempFile::new_in(&cron_dir)?;
            serde_json::to_writer_pretty(&mut temporary, doc).map_err(std::io::Error::other)?;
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

/// Upstream `resolve_job_ref` (`cron/jobs.py:1936-1951`): an exact ID wins, then a
/// case-insensitive name; an ambiguous name is an error listing the matching IDs.
pub(crate) fn resolve_job_index(jobs: &[Value], reference: &str) -> Result<Option<usize>> {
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
            let ids = many
                .iter()
                .map(|index| {
                    jobs[*index]
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("?")
                        .to_owned()
                })
                .collect::<Vec<_>>()
                .join(", ");
            anyhow::bail!(
                "Job name '{reference}' is ambiguous \u{2014} matches {} jobs: {ids}. Use the job ID instead.",
                many.len()
            )
        }
    }
}

/// Resolve a job by ID or name from the on-disk store.
pub(crate) fn resolve_job(root: &Path, reference: &str) -> Result<Option<Value>> {
    let jobs = read_jobs(root)?;
    Ok(resolve_job_index(&jobs, reference)?.map(|index| jobs[index].clone()))
}

#[derive(Debug, Serialize, PartialEq)]
struct ListedJob {
    id: String,
    state: String,
    enabled: bool,
    name: String,
    schedule: String,
    next_run_at: String,
    repeat_times: Option<i64>,
    repeat_completed: i64,
    deliver: String,
    skills: Vec<String>,
    script: Option<String>,
    monitor: Option<String>,
    no_agent: bool,
    timezone: Option<String>,
    grace_minutes: Option<i64>,
    workdir: Option<String>,
    interpreter: Option<String>,
    last_run_at: Option<String>,
    last_status: Option<String>,
    last_error: Option<String>,
    last_delivery_error: Option<String>,
    last_delivery_unverified: Option<Value>,
    last_delivery_queued: Option<String>,
    last_fire_error: Option<Value>,
    last_dispatch: Option<Value>,
    latest_execution: Option<Value>,
    failure_streak: i64,
}

/// Read and render cron metadata for one profile. This path deliberately has no write or
/// scheduler dependencies: listing must not create directories or repair the Python store.
pub fn list(profile_root: &Path, include_all: bool, json: bool) -> Result<()> {
    let jobs = read_jobs(profile_root)?;
    let jobs = jobs
        .into_iter()
        .filter_map(normalize_job)
        .filter(|job| is_visible(job, include_all))
        .collect::<Vec<_>>();

    if json {
        println!("{}", serde_json::to_string(&jobs)?);
        return Ok(());
    }

    let profile = profile_root
        .parent()
        .filter(|parent| parent.file_name().is_some_and(|name| name == "profiles"))
        .and_then(|_| profile_root.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("default");
    if jobs.is_empty() {
        println!(
            "No scheduled jobs in profile '{profile}'.\nCreate one with 'hermes cron create ...' or the /cron command in chat."
        );
        return Ok(());
    }

    println!("Scheduled Jobs (profile: {profile})\n");
    for job in jobs {
        let badge = match job.state.as_str() {
            "paused" => "[paused]",
            "completed" => "[completed]",
            _ if job.enabled => "[active]",
            _ => "[disabled]",
        };
        println!("  {} {badge}", job.id);
        for (label, value) in job_rows(&job) {
            println!("    {:<11}{value}", format!("{label}:"));
        }
        for line in job_warnings(&job) {
            println!("    {line}");
        }
        println!();
    }
    if let Some(reply) = hermes_config::estop::paused_reply(profile_root) {
        println!("\u{26a0} {reply}");
    } else if !hermes_config::gateway_pid::read(profile_root)
        .is_some_and(|pid| hermes_config::gateway_pid::alive(&pid))
    {
        println!(
            "\u{26a0} No gateway appears to be running for profile '{profile}'; start it with `hermes gateway start` to fire jobs."
        );
    }
    Ok(())
}

fn is_visible(job: &ListedJob, include_all: bool) -> bool {
    include_all || job.enabled || job.state == "paused"
}

pub(crate) fn read_jobs(profile_root: &Path) -> Result<Vec<Value>> {
    let cron_dir = PathBuf::from(profile_root).join("cron");
    let dir_metadata = match fs::symlink_metadata(&cron_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("inspect profile cron directory"),
    };
    ensure!(
        dir_metadata.file_type().is_dir(),
        "profile cron path must be a real directory"
    );
    let path = cron_dir.join("jobs.json");
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("inspect cron jobs file"),
    };
    ensure!(
        metadata.file_type().is_file(),
        "cron jobs file must be a regular file"
    );
    let data: Value = serde_json::from_slice(&fs::read(&path).context("read cron jobs file")?)
        .context("parse cron jobs file")?;
    let jobs = match data {
        Value::Array(jobs) => jobs,
        Value::Object(mut root) => match root.remove("jobs") {
            None => Vec::new(),
            Some(Value::Array(jobs)) => jobs,
            Some(_) => anyhow::bail!("cron jobs field must be an array"),
        },
        _ => anyhow::bail!("cron jobs file must contain an object or array"),
    };
    Ok(jobs.into_iter().filter(Value::is_object).collect())
}

fn text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string().trim_matches('"').to_owned(),
    }
}

fn optional_text(value: Option<&Value>) -> Option<String> {
    let text = text(value);
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn first_skill(object: &serde_json::Map<String, Value>) -> Option<String> {
    let skills = object.get("skills").and_then(Value::as_array);
    if let Some(skills) = skills
        && let Some(skill) = skills.iter().find_map(Value::as_str).map(str::to_owned)
    {
        return Some(skill);
    }
    optional_text(object.get("skill"))
}

fn normalize_job(value: Value) -> Option<ListedJob> {
    let object = value.as_object()?;
    let enabled = object
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let stored = text(object.get("state")).trim().to_owned();
    let paused = stored == "paused"
        || object
            .get("paused_at")
            .is_some_and(|value| !value.is_null() && value != "");
    let state = if matches!(stored.as_str(), "completed" | "error") {
        stored
    } else if !enabled {
        if paused || stored.is_empty() {
            "paused".to_owned()
        } else {
            stored
        }
    } else if paused || stored.is_empty() {
        "scheduled".to_owned()
    } else {
        stored
    };

    let id = match object.get("id") {
        None | Some(Value::Null) => "unknown".to_owned(),
        value => text(value),
    };
    let prompt = text(object.get("prompt"));
    let name_value = text(object.get("name"));
    let name = name_value.trim();
    let name = if name.is_empty() {
        let fallback = if !prompt.is_empty() {
            prompt
        } else if let Some(skill) = first_skill(object) {
            skill
        } else if !text(object.get("script")).trim().is_empty() {
            text(object.get("script")).trim().to_owned()
        } else if !id.is_empty() {
            id.clone()
        } else {
            "cron job".to_owned()
        };
        let fallback = fallback
            .chars()
            .take(50)
            .collect::<String>()
            .trim()
            .to_owned();
        if fallback.is_empty() {
            "cron job".to_owned()
        } else {
            fallback
        }
    } else {
        name.to_owned()
    };
    let schedule = text(object.get("schedule_display"));
    let schedule = if !schedule.trim().is_empty() {
        schedule
    } else {
        match object.get("schedule") {
            Some(Value::Object(schedule)) => ["display", "value", "expr", "run_at"]
                .iter()
                .map(|key| text(schedule.get(*key)))
                .find(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "?".to_owned()),
            Some(value) if !value.is_null() => value.to_string().trim_matches('"').to_owned(),
            _ => "?".to_owned(),
        }
    };
    let next_run_at = text(object.get("next_run_at"));
    let next_run_at = if next_run_at.trim().is_empty() {
        "?".to_owned()
    } else {
        next_run_at
    };
    let repeat = object.get("repeat");
    let repeat_times = repeat
        .and_then(|repeat| repeat.get("times"))
        .and_then(Value::as_i64);
    let repeat_completed = repeat
        .and_then(|repeat| repeat.get("completed"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let deliver = match object.get("deliver") {
        Some(Value::String(deliver)) if !deliver.trim().is_empty() => deliver.clone(),
        Some(Value::Array(targets)) => targets
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        _ => "local".to_owned(),
    };
    let skills = match object.get("skills") {
        Some(Value::Array(skills)) => skills
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => first_skill(object).into_iter().collect(),
    };
    let monitor = optional_text(object.get("monitor_script"))
        .or_else(|| optional_text(object.get("monitor_url")));
    Some(ListedJob {
        id,
        state,
        enabled,
        name,
        schedule,
        next_run_at,
        repeat_times,
        repeat_completed,
        deliver,
        skills,
        script: optional_text(object.get("script")),
        monitor,
        no_agent: object
            .get("no_agent")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        timezone: optional_text(object.get("timezone")),
        grace_minutes: object.get("grace_minutes").and_then(Value::as_i64),
        workdir: optional_text(object.get("workdir")),
        interpreter: optional_text(object.get("interpreter")),
        last_run_at: optional_text(object.get("last_run_at")),
        last_status: optional_text(object.get("last_status")),
        last_error: optional_text(object.get("last_error")),
        last_delivery_error: optional_text(object.get("last_delivery_error")),
        last_delivery_unverified: object
            .get("last_delivery_unverified")
            .filter(|value| !value.is_null())
            .cloned(),
        last_delivery_queued: optional_text(object.get("last_delivery_queued")),
        last_fire_error: object
            .get("last_fire_error")
            .filter(|value| !value.is_null())
            .cloned(),
        last_dispatch: object
            .get("last_dispatch")
            .filter(|value| !value.is_null())
            .cloned(),
        latest_execution: object
            .get("latest_execution")
            .filter(|value| !value.is_null())
            .cloned(),
        failure_streak: object
            .get("failure_streak")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    })
}

fn next_run_row(job: &ListedJob) -> (String, String) {
    let stamp = if job.next_run_at.trim().is_empty() {
        "?".to_owned()
    } else {
        job.next_run_at.clone()
    };
    let overdue = overdue_seconds(&stamp);
    let terminal = matches!(job.state.as_str(), "paused" | "completed");
    if let Some(seconds) = overdue
        && seconds > OVERDUE_GRACE_SECONDS
        && job.enabled
        && !terminal
    {
        return (
            "Overdue".to_owned(),
            format!(
                "{stamp}  ({} ago — the job has not fired; is the scheduler running?)",
                format_lateness(seconds as f64)
            ),
        );
    }
    ("Next run".to_owned(), stamp)
}

fn last_run_display(job: &ListedJob) -> String {
    match job.last_status.as_deref().unwrap_or_default() {
        "ok" => "ok".to_owned(),
        "delivery_queued" => "finished; delivery is still in progress".to_owned(),
        "delivery_failed" => format!(
            "ran, but the result was not delivered ({}). Check the target with `hermes cron status` or change it with `hermes cron edit {} --deliver <target>`.",
            short_reason(job.last_delivery_error.as_deref().unwrap_or_default()),
            job.id
        ),
        status => {
            let mut display = format!("{status}: {}", job.last_error.as_deref().unwrap_or("?"));
            if job.failure_streak >= 2 {
                display.push_str(&format!("  ({} failures in a row)", job.failure_streak));
            }
            display
        }
    }
}

fn dispatch_display(dispatch: &Value) -> Option<String> {
    let object = dispatch.as_object()?;
    let scheduled = optional_text(object.get("scheduled_at"))?;
    let actual = optional_text(object.get("dispatched_at"))?;
    let kind = optional_text(object.get("kind"))?;
    let lateness = format_lateness(
        object
            .get("lateness_seconds")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
    );
    if kind == "on_time" {
        return Some(format!("on time (scheduled {scheduled})"));
    }
    let label = match kind.as_str() {
        "catch_up" => "catch-up after missed fire",
        _ => "late",
    };
    Some(format!(
        "⚠ {label}: scheduled {scheduled}, ran {actual} ({lateness} late)"
    ))
}

fn job_rows(job: &ListedJob) -> Vec<(String, String)> {
    let repeat = match job.repeat_times {
        Some(times) => format!("{}/{}", job.repeat_completed, times),
        None => "∞".to_owned(),
    };
    let mut rows = vec![
        ("Name".to_owned(), job.name.clone()),
        ("Schedule".to_owned(), job.schedule.clone()),
        ("Repeat".to_owned(), repeat),
        next_run_row(job),
        ("Deliver".to_owned(), job.deliver.clone()),
    ];
    let optional = [
        ("Skills", job.skills.join(", ")),
        ("Script", job.script.clone().unwrap_or_default()),
        (
            "Monitor",
            job.monitor
                .as_ref()
                .map(|source| format!("{source} (agent runs only on output change)"))
                .unwrap_or_default(),
        ),
        (
            "Mode",
            if job.no_agent {
                "no-agent (script stdout delivered directly)".to_owned()
            } else {
                String::new()
            },
        ),
        ("Timezone", job.timezone.clone().unwrap_or_default()),
        (
            "Grace",
            job.grace_minutes
                .map(|minutes| format!("{minutes} min"))
                .unwrap_or_default(),
        ),
        ("Workdir", job.workdir.clone().unwrap_or_default()),
        ("Python", job.interpreter.clone().unwrap_or_default()),
        (
            "Last run",
            match &job.last_status {
                Some(status) if !status.is_empty() => format!(
                    "{}  {}",
                    job.last_run_at.as_deref().unwrap_or("?"),
                    last_run_display(job)
                ),
                _ => String::new(),
            },
        ),
        (
            "Dispatch",
            job.last_dispatch
                .as_ref()
                .and_then(dispatch_display)
                .unwrap_or_default(),
        ),
        (
            "Execution",
            job.latest_execution
                .as_ref()
                .and_then(Value::as_object)
                .map(|execution| {
                    format!(
                        "{}  {}",
                        optional_text(execution.get("status")).unwrap_or_else(|| "?".to_owned()),
                        optional_text(execution.get("id")).unwrap_or_else(|| "?".to_owned())
                    )
                })
                .unwrap_or_default(),
        ),
    ];
    rows.extend(
        optional
            .into_iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(label, value)| (label.to_owned(), value)),
    );
    rows
}

fn job_warnings(job: &ListedJob) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(queued) = &job.last_delivery_queued {
        lines.push(format!(
            "Delivery still in progress (the result was handed off but not confirmed yet): {queued}"
        ));
    }
    if let Some(error) = &job.last_delivery_error {
        lines.push(format!(
            "⚠ The result was not delivered: {}. Check the target with `hermes cron status` or change it with `hermes cron edit {} --deliver <target>`.",
            short_reason(error),
            job.id
        ));
    }
    if let Some(unverified) = &job.last_delivery_unverified {
        let targets = match unverified {
            Value::Array(items) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| item.to_string())
                })
                .collect::<Vec<_>>()
                .join(", "),
            other => other.to_string(),
        };
        lines.push(format!(
            "⚠ Delivery UNVERIFIED: adapter acked {targets} without message_id/raw_response"
        ));
    }
    if let Some(fire_error) = job.last_fire_error.as_ref().and_then(Value::as_object)
        && let Some(detail) = optional_text(fire_error.get("detail"))
    {
        let at = optional_text(fire_error.get("at")).unwrap_or_else(|| "?".to_owned());
        lines.push(format!(
            "⚠ missed scheduled fire at {at}: {}. The messaging gateway was unreachable. Run `hermes gateway restart`, then `hermes cron run {}` to run it now.",
            short_reason(&detail),
            job.id
        ));
    }
    lines
}
