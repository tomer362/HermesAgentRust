//! Explicit prompt-only execution. JSON is read-only; SQLite fences Rust runs.
use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Duration as ChronoDuration, Timelike, Utc};
use chrono_tz::Tz;
use clap::ValueEnum;
use hermes_config::model::ModelConfig;
use hermes_contracts::SessionId;
use hermes_runtime::cron_expression::CronExpression;
use hermes_runtime::{Session, TurnInput, TurnLimits, run_turn};
use hermes_sqlite::{CronOutcome, SqliteCronClaims, SqliteSession};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{ApiMode, ChatModel, FixtureModel, Tools, cron_list, profiles};

#[derive(Clone, Copy, ValueEnum)]
pub enum Resolution {
    Succeeded,
    Failed,
}

struct Job {
    prompt: String,
    occurrence: String,
}

fn lookup(root: &std::path::Path, id: &str) -> Result<Value> {
    let jobs = cron_list::read_jobs(root)?;
    let mut matches = jobs
        .into_iter()
        .filter(|j| j.get("id").and_then(Value::as_str) == Some(id));
    let value = matches.next().context("job not found")?;
    ensure!(matches.next().is_none(), "duplicate job ID");
    Ok(value)
}

fn occurrence(value: &Value) -> Result<String> {
    let next = value
        .get("next_run_at")
        .and_then(Value::as_str)
        .context("job requires next_run_at; supply --occurrence for historical status")?;
    Ok(DateTime::parse_from_rfc3339(next)
        .context("next_run_at must include an offset")?
        .with_timezone(&Utc)
        .to_rfc3339())
}

fn job(root: &std::path::Path, id: &str, profile_timezone: Option<&str>) -> Result<Job> {
    let value = lookup(root, id)?;
    let object = value.as_object().context("invalid job")?;
    // Refuse unknown fields instead of silently dropping execution instructions.
    const ALLOWED: &[&str] = &[
        "id",
        "name",
        "prompt",
        "enabled",
        "state",
        "paused_at",
        "schedule",
        "schedule_display",
        "next_run_at",
        "last_run_at",
        "created_at",
        "updated_at",
        "catch_up",
        "grace_minutes",
        "paused_reason",
        "last_error",
        "last_failure",
        "last_dispatch",
        "skills",
        "no_agent",
        "repeat",
        "failure_streak",
        "last_status",
        "last_run_silent",
        "deliver",
        "timezone",
    ];
    for (key, value) in object {
        ensure!(
            ALLOWED.contains(&key.as_str()) || value.is_null(),
            "unsupported job field: {key}"
        );
    }
    ensure!(
        object
            .get("skills")
            .is_none_or(|v| v.is_null() || v.as_array().is_some_and(Vec::is_empty)),
        "unsupported job field: skills"
    );
    ensure!(
        object
            .get("no_agent")
            .is_none_or(|v| v.is_null() || v == false),
        "unsupported job field: no_agent"
    );
    ensure!(
        object
            .get("failure_streak")
            .is_none_or(|v| v.is_null() || v.is_u64()),
        "invalid failure_streak"
    );
    ensure!(
        object
            .get("deliver")
            .is_none_or(|v| v.is_null() || v.as_str() == Some("local")),
        "unsupported job field: deliver"
    );
    ensure!(
        object
            .get("last_status")
            .is_none_or(|v| v.is_null() || matches!(v.as_str(), Some("ok" | "error" | "missed"))),
        "unsupported job field: last_status"
    );
    ensure!(
        object
            .get("last_run_silent")
            .is_none_or(|v| v.is_null() || v == false),
        "unsupported job field: last_run_silent"
    );
    ensure!(
        object.get("state").and_then(Value::as_str) != Some("completed"),
        "job is completed (retired one-shot or exhausted repeat); it has no occurrence to run"
    );
    ensure!(
        match object.get("enabled") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(enabled)) => *enabled,
            _ => false,
        },
        "job is disabled or has invalid enabled state"
    );
    ensure!(
        matches!(object.get("state"), None | Some(Value::Null))
            || object.get("state").and_then(Value::as_str) == Some("scheduled"),
        "job is not scheduled or has invalid state"
    );
    ensure!(
        object.get("paused_at").is_none_or(Value::is_null),
        "job is paused"
    );
    let prompt = object
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .context("job requires a prompt")?
        .to_owned();
    let schedule = object
        .get("schedule")
        .and_then(Value::as_object)
        .context("job requires a schedule")?;
    let kind = schedule
        .get("kind")
        .and_then(Value::as_str)
        .context("schedule requires kind")?;
    let next = object
        .get("next_run_at")
        .and_then(Value::as_str)
        .context("job requires next_run_at")?;
    let instant = DateTime::parse_from_rfc3339(next)
        .context("next_run_at must include an offset")?
        .with_timezone(&Utc);
    ensure!(
        kind == "cron" || object.get("timezone").is_none_or(Value::is_null),
        "job timezone is only supported for cron schedules"
    );
    match kind {
        "once" => ensure!(
            schedule
                .keys()
                .all(|k| matches!(k.as_str(), "kind" | "run_at" | "display")),
            "unsupported one-shot schedule field"
        ),
        "interval" => {
            ensure!(
                schedule
                    .keys()
                    .all(|k| matches!(k.as_str(), "kind" | "minutes" | "display")),
                "unsupported interval schedule field"
            );
            ensure!(
                schedule
                    .get("minutes")
                    .and_then(Value::as_i64)
                    .is_some_and(|n| n > 0),
                "interval minutes must be positive"
            );
        }
        "cron" => {
            ensure!(
                schedule
                    .keys()
                    .all(|k| matches!(k.as_str(), "kind" | "expr" | "display")),
                "unsupported cron schedule field"
            );
            let expression = schedule
                .get("expr")
                .and_then(Value::as_str)
                .context("cron schedule requires expr")?;
            let expression = CronExpression::parse(expression)
                .context("unsupported or invalid numeric cron expression")?;
            let job_timezone = match object.get("timezone") {
                None | Some(Value::Null) => None,
                Some(Value::String(zone)) if zone.trim().is_empty() => None,
                Some(Value::String(zone)) => Some(zone.as_str()),
                _ => bail!("invalid job timezone"),
            };
            let zone_name = job_timezone
                .or(profile_timezone)
                .context("cron occurrence verification requires an explicit IANA timezone")?;
            let zone: Tz = zone_name
                .parse()
                .context("cron timezone must be a valid IANA timezone")?;
            ensure!(
                instant.second() == 0 && instant.nanosecond() == 0,
                "cron occurrence must be minute-aligned"
            );
            let base = instant
                .checked_sub_signed(ChronoDuration::minutes(1))
                .context("cron occurrence is out of range")?;
            let expected = expression
                .next_after(base.into(), zone)
                .context("cannot verify cron occurrence")?;
            ensure!(
                expected.with_timezone(&Utc) == instant,
                "stored next_run_at does not match the cron expression and timezone"
            );
        }
        _ => bail!("only one-shot, interval, and supported numeric cron jobs are supported"),
    }
    if let Some(repeat) = object.get("repeat").filter(|v| !v.is_null()) {
        let repeat = repeat.as_object().context("invalid repeat")?;
        let completed = repeat
            .get("completed")
            .and_then(Value::as_u64)
            .context("invalid repeat state")?;
        ensure!(
            repeat.len() == 2 && (kind == "interval" || kind == "cron" || completed == 0),
            "unsupported repeat state"
        );
        let times = repeat.get("times").context("invalid repeat times")?;
        ensure!(
            times.is_null() || times.as_u64().is_some_and(|t| t > 0),
            "unsupported repeat limit"
        );
        if let Some(times) = times.as_u64() {
            ensure!(completed < times, "repeat limit already reached");
        }
    }
    if let Some(display) = schedule.get("display") {
        ensure!(display.is_string(), "invalid schedule display");
    }
    if kind == "once" {
        let run_at = schedule
            .get("run_at")
            .and_then(Value::as_str)
            .context("one-shot requires run_at")?;
        ensure!(
            DateTime::parse_from_rfc3339(run_at)
                .context("run_at must include an offset")?
                .with_timezone(&Utc)
                == instant,
            "one-shot run_at and next_run_at differ"
        );
        ensure!(
            object.get("last_run_at").is_none_or(Value::is_null),
            "one-shot already ran"
        );
    }
    Ok(Job {
        prompt,
        occurrence: instant.to_rfc3339(),
    })
}

pub(crate) fn adapter(error: hermes_runtime::AdapterError) -> anyhow::Error {
    anyhow::Error::from_boxed(error)
}

pub(crate) fn build_model(
    root: &std::path::Path,
    config: &ModelConfig,
    tools: &Tools,
    fixture: Option<&std::path::Path>,
) -> Result<ChatModel> {
    if let Some(path) = fixture {
        return Ok(ChatModel::Fixture(FixtureModel::open(path)?));
    }
    let custom = crate::providers::main_route(config, None, None);
    let base_url = custom
        .as_ref()
        .map(|route| route.base_url.as_str())
        .or(config.base_url.as_deref())
        .context("set model.base_url in profile")?;
    let model = config
        .model
        .clone()
        .or_else(|| custom.as_ref().and_then(|route| route.model.clone()))
        .context("set model.default in profile")?;
    let reasoning = config.reasoning_for_model(&model);
    let mode = match &custom {
        Some(route) => route.mode,
        None => ApiMode::resolve(None, config.api_mode.as_deref(), base_url)?,
    };
    let definitions = tools.definitions()?;
    let system = tools.system_prompt(profiles::read_soul(root)?);
    let main_model_name = model.clone();
    let built = crate::providers::build(crate::providers::Build {
        base_url,
        model,
        mode,
        stream: false,
        definitions,
        system_prompt: system,
        cache_ttl: config.cache_ttl,
        route_ttl_ceilings: &config.route_ttl_ceilings,
        reasoning,
    })?;
    let built = match &custom {
        Some(route) => crate::providers::finish(built, route)?,
        None => built,
    };
    let pool_key =
        hermes_providers::pool::route_pool_key(config.provider.as_deref(), custom.as_ref());
    let built = built.with_pool(hermes_providers::pool::lease(root, pool_key.as_deref()))?;
    Ok(crate::auxiliary::apply(
        built,
        &main_model_name,
        &config.compression,
        &config.custom_providers,
    ))
}

/// Run one prompt turn under an already-held claim. The outer error means the turn never
/// dispatched (claim released) or the claim was lost; the inner result is the turn outcome,
/// already recorded on the claim.
pub(crate) async fn execute_claimed(
    root: PathBuf,
    claims: &SqliteCronClaims,
    claim: &hermes_sqlite::CronClaim,
    model: &mut ChatModel,
    tools: &Tools,
    config: &ModelConfig,
    prompt: String,
) -> Result<Result<String>> {
    // Token-based session ID lets an operator find the transcript after interruption.
    let session_id: SessionId = format!("cron-{}", claim.token).parse()?;
    eprintln!(
        "Cron claim {} occurrence {}; session {}",
        claim.token, claim.occurrence, session_id
    );
    let mut session = match SqliteSession::open(root.clone(), session_id, false).await {
        Ok(session) => session,
        Err(error) => {
            let reason = adapter(error);
            return match claims.release(claim).await {
                Ok(true) => Err(reason.context("session setup failed before dispatch; claim released")),
                Ok(false) => Err(reason.context(format!("session setup failed before dispatch; claim changed, inspect token {}", claim.token))),
                Err(release_error) => Err(reason.context(format!("session setup failed before dispatch; claim release failed ({release_error}), inspect token {}", claim.token))),
            };
        }
    };
    // Persist the prompt this run sends, as upstream does for every session it builds one for.
    if let Some(prompt) = model.system_prompt() {
        hermes_sqlite::pin_system_prompt(root.clone(), session.id().clone(), prompt.to_owned())
            .await
            .map_err(adapter)?;
    }
    let (tx, mut rx) = mpsc::channel(32);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let result = run_turn(
        &mut session,
        model,
        tools,
        TurnInput::New(prompt),
        tx,
        CancellationToken::new(),
        TurnLimits {
            max_model_calls: config.max_turns.unwrap_or(32),
            timeout: Duration::from_secs(60),
            compaction: None,
        },
    )
    .await;
    drain.await?;
    let outcome = if result.is_ok() {
        CronOutcome::Succeeded
    } else {
        CronOutcome::Failed
    };
    ensure!(
        claims.finish(claim, outcome).await.map_err(adapter)?,
        "claim lost before completion; inspect session and claim"
    );
    Ok(result
        .map(|completed| completed.response)
        .map_err(anyhow::Error::from))
}

pub async fn run(root: PathBuf, id: &str, fixture: Option<PathBuf>) -> Result<()> {
    let config = ModelConfig::parse(&profiles::read_config(&root)?)
        .context("read profile model settings")?;
    let job = job(&root, id, config.timezone.as_deref())?;
    let tools = Tools::new(false, &[], None, &root).in_cron();
    let mut model = build_model(&root, &config, &tools, fixture.as_deref())?;
    let claims = SqliteCronClaims::open(root.clone())
        .await
        .map_err(adapter)?;
    let claim = claims
        .try_claim(id, &job.occurrence)
        .await
        .map_err(adapter)?
        .context("occurrence already finished or job has an outstanding claim")?;
    let response = execute_claimed(
        root, &claims, &claim, &mut model, &tools, &config, job.prompt,
    )
    .await??;
    println!("{response}");
    Ok(())
}

pub async fn status(root: PathBuf, id: &str, explicit: Option<&str>) -> Result<()> {
    let occurrence = match explicit {
        Some(value) => DateTime::parse_from_rfc3339(value)
            .context("occurrence must include an offset")?
            .with_timezone(&Utc)
            .to_rfc3339(),
        None => occurrence(&lookup(&root, id)?)?,
    };
    let store = SqliteCronClaims::open(root).await.map_err(adapter)?;
    let outcome = store.outcome(id, &occurrence).await.map_err(adapter)?;
    println!(
        "occurrence: {}\noutcome: {}",
        occurrence,
        match outcome {
            Some(CronOutcome::Succeeded) => "succeeded",
            Some(CronOutcome::Failed) => "failed",
            Some(CronOutcome::Cancelled) => "cancelled",
            None => "not finished",
        }
    );
    Ok(())
}

pub async fn claim(root: PathBuf, id: &str) -> Result<()> {
    let store = SqliteCronClaims::open(root).await.map_err(adapter)?;
    if let Some(claim) = store.get(id).await.map_err(adapter)? {
        println!(
            "job: {}\noccurrence: {}\ntoken: {}\nsession: cron-{}",
            claim.job_id, claim.occurrence, claim.token, claim.token
        );
    } else {
        println!("No outstanding claim");
    }
    Ok(())
}

pub async fn resolve(root: PathBuf, id: &str, token: &str, resolution: Resolution) -> Result<()> {
    let store = SqliteCronClaims::open(root).await.map_err(adapter)?;
    let claim = store
        .get(id)
        .await
        .map_err(adapter)?
        .context("no outstanding claim")?;
    ensure!(claim.token == token, "claim token does not match");
    let outcome = match resolution {
        Resolution::Succeeded => CronOutcome::Succeeded,
        Resolution::Failed => CronOutcome::Failed,
    };
    ensure!(
        store.finish(&claim, outcome).await.map_err(adapter)?,
        "claim changed before resolution"
    );
    println!("Claim resolved");
    Ok(())
}
