//! Explicit, opt-in single scheduler tick over the profile's cron store.
//!
//! One invocation scans the jobs once: it recovers stale claims, applies upstream's grace and
//! missed-run rules, claims each due occurrence durably, runs it prompt-only (no tools, no
//! outbound delivery), records the outcome in `jobs.json`, and finishes the claim. It never
//! loops and is never started implicitly.
use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Duration, FixedOffset, Offset, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use hermes_config::model::ModelConfig;
use hermes_runtime::cron_expression::CronExpression;
use hermes_runtime::cron_planning::{
    CronDueInput, DueInput, DuePlan, MissingNextRunPlan, MissingNextRunSchedule, Schedule,
    cron_grace_seconds, dispatch_lateness, plan_cron_due, plan_due, recover_missing_next_run,
};
use hermes_sqlite::{CronOutcome, SqliteCronClaims};
use serde_json::{Map, Value, json};

use crate::cron_incidents_cmd;
use crate::cron_log;
use crate::cron_run::{Cancelled, adapter, build_model, execute_claimed, require_prompt_only};
use crate::{Tools, cron_list, profiles};

/// Upstream's `ONESHOT_RUN_CLAIM_TTL_SECONDS`.
pub const DEFAULT_CLAIM_TTL_SECONDS: i64 = 1800;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Once,
    Interval(i64),
    Cron,
}

struct Spec {
    prompt: String,
    kind: Kind,
    expression: Option<CronExpression>,
    zone: Option<Tz>,
    catch_up: Option<bool>,
    grace_override: Option<u64>,
}

struct Ctx {
    root: PathBuf,
    now: DateTime<Utc>,
    profile_zone: Option<Tz>,
    ttl: i64,
    config: ModelConfig,
    config_source: String,
    fixture: Option<PathBuf>,
    claims: SqliteCronClaims,
}

impl Ctx {
    fn local(&self, t: DateTime<Utc>) -> DateTime<FixedOffset> {
        match self.profile_zone {
            Some(zone) => t.with_timezone(&zone.offset_from_utc_datetime(&t.naive_utc()).fix()),
            None => t.fixed_offset(),
        }
    }
    fn now_local(&self) -> DateTime<FixedOffset> {
        self.local(self.now)
    }
}

fn jobs_path(root: &Path) -> PathBuf {
    root.join("cron").join("jobs.json")
}

fn read_doc(root: &Path) -> Result<Value> {
    // read_jobs enforces the no-symlink rules before we touch the file.
    cron_list::read_jobs(root)?;
    Ok(serde_json::from_slice(
        &fs::read(jobs_path(root)).context("read cron jobs file")?,
    )?)
}

fn jobs_mut(doc: &mut Value) -> Result<&mut Vec<Value>> {
    match doc {
        Value::Array(jobs) => Ok(jobs),
        Value::Object(map) => map
            .get_mut("jobs")
            .and_then(Value::as_array_mut)
            .context("cron jobs field must be an array"),
        _ => bail!("cron jobs file must contain an object or array"),
    }
}

/// Apply `f` to one job record and atomically rewrite the store. The whole read-modify-write
/// runs under the upstream jobs lock (`cron/jobs.py:_jobs_lock`).
fn update(ctx: &Ctx, id: &str, f: impl FnOnce(&mut Map<String, Value>)) -> Result<()> {
    cron_list::with_jobs_lock(&ctx.root, || {
        let mut doc = read_doc(&ctx.root)?;
        let job = jobs_mut(&mut doc)?
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .find(|j| j.get("id").and_then(Value::as_str) == Some(id))
            .context("job disappeared during tick")?;
        f(job);
        if let Value::Object(map) = &mut doc {
            map.insert(
                "updated_at".into(),
                Value::String(ctx.now_local().to_rfc3339()),
            );
        }
        cron_list::write_jobs(&ctx.root, &doc)
    })
}

fn parse_instant(value: &Value, field: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(
        value
            .as_str()
            .with_context(|| format!("{field} must be a string"))?,
    )
    .with_context(|| format!("{field} must include an offset"))?
    .with_timezone(&Utc))
}

fn job_zone(object: &Map<String, Value>) -> Result<Option<Tz>> {
    match object.get("timezone") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(zone)) if zone.trim().is_empty() => Ok(None),
        Some(Value::String(zone)) => Ok(Some(
            zone.parse::<Tz>()
                .context("job timezone must be a valid IANA timezone")?,
        )),
        _ => bail!("invalid job timezone"),
    }
}

/// `hermes cron run` consumes the job's stored occurrence, so a numeric cron instant must lie
/// on the expression's current lattice before any claim or profile store write (upstream
/// `_cron_next_run_matches_expr`; the scheduled tick re-anchors stale instants instead).
fn validate_manual_occurrence(object: &Map<String, Value>, profile_zone: Option<Tz>) -> Result<()> {
    let Some(schedule) = object.get("schedule").and_then(Value::as_object) else {
        return Ok(());
    };
    if schedule.get("kind").and_then(Value::as_str) != Some("cron") {
        return Ok(());
    }
    let Some(next_run_at) = object.get("next_run_at").filter(|value| !value.is_null()) else {
        return Ok(());
    };
    let expr = schedule
        .get("expr")
        .and_then(Value::as_str)
        .context("cron schedule requires expr")?;
    let zone = job_zone(object)?
        .or(profile_zone)
        .context("cron scheduling requires an explicit IANA timezone")?;
    let expression = CronExpression::parse(expr).context("unsupported cron expression")?;
    let instant = parse_instant(next_run_at, "next_run_at")?;
    ensure!(
        instant.second() == 0 && instant.nanosecond() == 0,
        "cron occurrence must be minute-aligned"
    );
    let base = instant
        .checked_sub_signed(Duration::minutes(1))
        .context("cron occurrence is out of range")?;
    let expected = expression
        .next_after(base.into(), zone)
        .context("cannot verify cron occurrence")?;
    ensure!(
        expected.with_timezone(&Utc) == instant,
        "stored next_run_at does not match the cron expression and timezone"
    );
    Ok(())
}

fn spec(ctx: &Ctx, object: &Map<String, Value>) -> Result<Spec> {
    require_prompt_only(object)?;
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
    let job_zone = job_zone(object)?;
    let (kind, expression, zone) = match kind {
        "once" => (Kind::Once, None, None),
        "interval" => {
            let minutes = schedule
                .get("minutes")
                .and_then(Value::as_i64)
                .filter(|n| *n > 0)
                .context("interval minutes must be positive")?;
            (Kind::Interval(minutes), None, None)
        }
        "cron" => {
            let expr = schedule
                .get("expr")
                .and_then(Value::as_str)
                .context("cron schedule requires expr")?;
            let zone = job_zone
                .or(ctx.profile_zone)
                .context("cron scheduling requires an explicit IANA timezone")?;
            (
                Kind::Cron,
                Some(CronExpression::parse(expr).context("unsupported cron expression")?),
                Some(zone),
            )
        }
        _ => bail!("only one-shot, interval, and supported numeric cron jobs are supported"),
    };
    let catch_up = match object.get("catch_up") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        _ => bail!("invalid catch_up"),
    };
    let grace_override = match object.get("grace_minutes") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|m| m.checked_mul(60))
                .context("invalid grace_minutes")?,
        ),
    };
    Ok(Spec {
        prompt,
        kind,
        expression,
        zone,
        catch_up,
        grace_override,
    })
}

/// Upstream `job_catches_up`: the job's own flag wins; one-shots skip; recurring jobs with an
/// explicit grace skip; otherwise the profile's `cron.catch_up_missed` (default true) applies.
fn catches_up(spec: &Spec, profile_default: bool) -> bool {
    spec.catch_up.unwrap_or(match spec.kind {
        Kind::Once => false,
        _ => spec.grace_override.is_none() && profile_default,
    })
}

fn next_recurring(ctx: &Ctx, spec: &Spec, after: DateTime<Utc>) -> Option<DateTime<FixedOffset>> {
    match spec.kind {
        Kind::Interval(m) => Some(ctx.local(after.checked_add_signed(Duration::try_minutes(m)?)?)),
        Kind::Cron => spec
            .expression
            .as_ref()?
            .next_after(ctx.local(after), spec.zone?)
            .ok(),
        Kind::Once => None,
    }
}

fn complete(job: &mut Map<String, Value>) {
    job.insert("enabled".into(), json!(false));
    job.insert("state".into(), json!("completed"));
    job.insert("next_run_at".into(), Value::Null);
}

/// Build the one-off tick tool set: profile MCP servers admitted by `platform_toolsets.cron`
/// (with upstream's `no_mcp`/named-server merge rules) are layered onto the prompt-only cron
/// tools; a broken server warns once on stderr and never fails the job.
async fn build_cron_tools(root: &Path, config_source: &str) -> Result<Tools> {
    let configured = hermes_tools::mcp::load_servers(root);
    let platform = hermes_config::toolsets::platform_toolsets(config_source, "cron").map_err(
        |error| {
            anyhow::anyhow!(
                "Cron toolset resolution failed, so this run was refused rather than given every tool. Check `platform_toolsets.cron` in config.yaml (`hermes cron doctor`): {error}"
            )
        },
    )?;
    let no_mcp = |names: &[String]| names.iter().any(|name| name.trim() == "no_mcp");
    let selection = match platform {
        Some(names) if names.is_empty() => {
            hermes_tools::mcp::McpSelection::Configured(Some(Vec::new()))
        }
        Some(names) if no_mcp(&names) => {
            hermes_tools::mcp::McpSelection::Configured(Some(vec!["no_mcp".to_owned()]))
        }
        Some(names) => {
            let merged = crate::cron_scheduler::merge_mcp_names(&names, &configured);
            hermes_tools::mcp::McpSelection::Configured(Some(merged))
        }
        None => hermes_tools::mcp::McpSelection::Configured(None),
    };
    let mcp = hermes_tools::mcp::session_tools(root, &selection).await;
    for problem in &mcp.problems {
        eprintln!("warning: {problem}");
    }
    Ok(Tools::new(false, &[], None, root)
        .with_mcp_tools(mcp.tools)
        .in_cron())
}

/// Scan the store once. Returns one human-readable line per notable event.
pub async fn tick(
    root: PathBuf,
    now: DateTime<Utc>,
    fixture: Option<PathBuf>,
    ttl: i64,
) -> Result<Vec<String>> {
    let config_source = profiles::read_config(&root)?;
    let config = ModelConfig::parse_for_profile(&root, &config_source)
        .context("read profile model settings")?;
    let profile_zone = config
        .timezone
        .as_deref()
        .map(str::parse::<Tz>)
        .transpose()
        .context("profile timezone must be a valid IANA timezone")?;
    let ids: Vec<String> = cron_list::read_jobs(&root)?
        .iter()
        .filter_map(|j| j.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let ctx = Ctx {
        claims: SqliteCronClaims::open(root.clone())
            .await
            .map_err(adapter)?,
        root,
        now,
        profile_zone,
        ttl,
        config,
        config_source,
        fixture,
    };
    let mut lines = Vec::new();
    for id in ids {
        // Per-job containment: one bad record never aborts its siblings.
        match job(&ctx, &id).await {
            Ok(mut events) => lines.append(&mut events),
            Err(error) => lines.push(format!("{id}: skipped: {error:#}")),
        }
    }
    Ok(lines)
}

async fn job(ctx: &Ctx, id: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let doc = read_doc(&ctx.root)?;
    let object = match &doc {
        Value::Array(jobs) => jobs.as_slice(),
        Value::Object(map) => map
            .get("jobs")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice),
        _ => &[],
    }
    .iter()
    .filter_map(Value::as_object)
    .find(|j| j.get("id").and_then(Value::as_str) == Some(id))
    .context("job not found")?
    .clone();

    // Terminal, disabled and paused jobs never fire (upstream recovers `error` recurring jobs).
    let state = object.get("state").and_then(Value::as_str).unwrap_or("");
    let enabled = match object.get("enabled") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        _ => bail!("invalid enabled state"),
    };
    let paused = state == "paused" || object.get("paused_at").is_some_and(|v| !v.is_null());
    if !enabled || paused || state == "completed" {
        return Ok(out);
    }
    let spec = spec(ctx, &object)?;
    ensure!(
        state != "error" || spec.kind != Kind::Once,
        "one-shot job is in error state"
    );

    // Claim recovery: an expired claim means a previous tick died mid-run. Fence the occurrence
    // as failed (at-most-once; never replayed) and continue. Unstamped or fresh claims block.
    if let Some(claim) = ctx.claims.get(id).await.map_err(adapter)? {
        let stamp = ctx.claims.claimed_at(id).await.map_err(adapter)?;
        let age = stamp.map(|t| ctx.now.timestamp() - t);
        // Future-dated stamps (clock skew) count as stale, as upstream's `_claim_is_live`.
        let stale = age.is_some_and(|a| a < 0 || a >= ctx.ttl);
        if !stale {
            out.push(format!(
                "{id}: skipped: occurrence {} is claimed by another run",
                claim.occurrence
            ));
            return Ok(out);
        }
        ensure!(
            ctx.claims
                .finish(&claim, CronOutcome::Failed)
                .await
                .map_err(adapter)?,
            "stale claim changed during recovery"
        );
        out.push(format!(
            "{id}: recovered stale claim for {}; occurrence fenced as failed",
            claim.occurrence
        ));
    }

    // Missing next_run_at: recover it as upstream's due scan does.
    let mut next = match object.get("next_run_at") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_instant(v, "next_run_at")?),
    };
    if next.is_none() {
        let recovered = match spec.kind {
            Kind::Once => {
                let run_at = parse_instant(
                    object["schedule"].get("run_at").unwrap_or(&Value::Null),
                    "run_at",
                )?;
                match recover_missing_next_run(
                    ctx.now_local(),
                    MissingNextRunSchedule::Once {
                        run_at: run_at.fixed_offset(),
                        has_last_run: object.get("last_run_at").is_some_and(|v| !v.is_null()),
                    },
                    ctx.profile_zone.unwrap_or(Tz::UTC),
                ) {
                    MissingNextRunPlan::Recover(t) => Some(t.with_timezone(&Utc)),
                    MissingNextRunPlan::Skip => None,
                }
            }
            _ => next_recurring(ctx, &spec, ctx.now).map(|t| t.with_timezone(&Utc)),
        };
        let Some(recovered) = recovered else {
            return Ok(out);
        };
        let text = ctx.local(recovered).to_rfc3339();
        update(ctx, id, |j| {
            j.insert("next_run_at".into(), json!(text));
            if j.get("state").and_then(Value::as_str) == Some("error") {
                j.insert("state".into(), json!("scheduled"));
            }
        })?;
        out.push(format!("{id}: recovered missing next_run_at {text}"));
        next = Some(recovered);
    }
    let next = next.context("next_run_at")?;
    let occurrence = next.to_rfc3339();
    let recurring = spec.kind != Kind::Once;

    // A finished occurrence is never replayed; advance past it instead.
    if ctx
        .claims
        .outcome(id, &occurrence)
        .await
        .map_err(adapter)?
        .is_some()
    {
        if recurring {
            let n = next_recurring(ctx, &spec, ctx.now).context("cannot compute next run")?;
            update(ctx, id, |j| {
                j.insert("next_run_at".into(), json!(n.to_rfc3339()));
            })?;
            out.push(format!(
                "{id}: occurrence {occurrence} already finished; advanced to {}",
                n.to_rfc3339()
            ));
        } else {
            let at = ctx.now_local().to_rfc3339();
            update(ctx, id, |j| {
                complete(j);
                j.entry("last_run_at").or_insert(json!(at));
                j.entry("last_status").or_insert(json!("error"));
            })?;
            out.push(format!(
                "{id}: one-shot occurrence already finished; completed"
            ));
        }
        return Ok(out);
    }
    if next > ctx.now {
        return Ok(out);
    }

    // Cron occurrences must lie on the expression's lattice; otherwise re-anchor without firing.
    if let (Kind::Cron, Some(expr), Some(zone)) = (spec.kind, &spec.expression, spec.zone) {
        let on_lattice = next.second() == 0
            && next.nanosecond() == 0
            && expr
                .next_after((next - Duration::minutes(1)).into(), zone)
                .is_ok_and(|e| e.with_timezone(&Utc) == next);
        if !on_lattice {
            let n = next_recurring(ctx, &spec, ctx.now).context("cannot compute next run")?;
            update(ctx, id, |j| {
                j.insert("next_run_at".into(), json!(n.to_rfc3339()));
            })?;
            out.push(format!(
                "{id}: next_run_at {occurrence} does not match its cron expression; re-anchored to {} without firing",
                n.to_rfc3339()
            ));
            return Ok(out);
        }
    }

    let now_local = ctx.now_local();
    let lateness = now_local.signed_duration_since(next).num_seconds();
    let (plan, grace) = match spec.kind {
        Kind::Once => (
            plan_due(
                now_local,
                DueInput {
                    schedule: Schedule::Once,
                    next_run: next.fixed_offset(),
                    eligible: true,
                    manual: false,
                    catch_up: catches_up(&spec, ctx.config.cron_catch_up_missed.unwrap_or(true)),
                    grace_override_seconds: None,
                    oneshot_grace_extended: false,
                },
            ),
            120,
        ),
        Kind::Interval(m) => (
            plan_due(
                now_local,
                DueInput {
                    schedule: Schedule::Interval { minutes: m },
                    next_run: next.fixed_offset(),
                    eligible: true,
                    manual: false,
                    catch_up: catches_up(&spec, ctx.config.cron_catch_up_missed.unwrap_or(true)),
                    grace_override_seconds: spec.grace_override,
                    oneshot_grace_extended: false,
                },
            ),
            spec.grace_override.map_or_else(
                || hermes_runtime::cron_planning::interval_grace_seconds(m),
                |g| g.max(120) as i64,
            ),
        ),
        Kind::Cron => {
            let (expr, zone) = (
                spec.expression.as_ref().context("expr")?,
                spec.zone.context("zone")?,
            );
            let grace = cron_grace_seconds(expr, next.fixed_offset(), zone, spec.grace_override)
                .context("cannot resolve cron grace")?;
            (
                plan_cron_due(
                    now_local,
                    CronDueInput {
                        expression: expr,
                        zone,
                        next_run: next.fixed_offset(),
                        eligible: true,
                        manual: false,
                        catch_up: catches_up(
                            &spec,
                            ctx.config.cron_catch_up_missed.unwrap_or(true),
                        ),
                        effective_grace_seconds: grace,
                    },
                ),
                grace as i64,
            )
        }
    };
    let provisional = match plan {
        DuePlan::Ineligible | DuePlan::Future => return Ok(out),
        DuePlan::NeedsRecovery => bail!("schedule advancement failed; needs recovery"),
        DuePlan::Missed { provisional_next } => {
            if let Some(n) = provisional_next {
                update(ctx, id, |j| {
                    j.insert("next_run_at".into(), json!(n.to_rfc3339()));
                })?;
                out.push(format!(
                    "{id}: missed {occurrence} (late {lateness}s, grace {grace}s); catch-up off, skipped to {}",
                    n.to_rfc3339()
                ));
            } else {
                let at = now_local.to_rfc3339();
                update(ctx, id, |j| {
                    complete(j);
                    j.insert("last_status".into(), json!("missed"));
                    j.insert("last_error".into(), json!(format!("missed {occurrence}")));
                    j.insert("updated_at".into(), json!(at));
                })?;
                out.push(format!(
                    "{id}: one-shot {occurrence} missed (late {lateness}s); retired without running"
                ));
            }
            return Ok(out);
        }
        DuePlan::Due { provisional_next } => provisional_next,
    };

    // Build the model before claiming so a configuration error leaves nothing to recover.
    let mut tools = build_cron_tools(&ctx.root, &ctx.config_source).await?;
    let mut model = build_model(&ctx.root, &ctx.config, &mut tools, ctx.fixture.as_deref())?;
    let Some(claim) = ctx
        .claims
        .try_claim_at(id, &occurrence, ctx.now.timestamp())
        .await
        .map_err(adapter)?
    else {
        out.push(format!("{id}: skipped: could not claim {occurrence}"));
        return Ok(out);
    };

    // Recurring jobs advance before dispatch so a crash cannot re-fire the same slot.
    if recurring {
        let advance = provisional
            .or_else(|| next_recurring(ctx, &spec, ctx.now))
            .map(|t| t.to_rfc3339());
        let stamp = json!({
            "scheduled_at": occurrence,
            "dispatched_at": now_local.to_rfc3339(),
            "lateness_seconds": lateness.max(0),
            "kind": dispatch_lateness(lateness.max(0) as f64, grace),
        });
        let result = update(ctx, id, |j| {
            if let Some(a) = advance {
                j.insert("next_run_at".into(), json!(a));
            }
            j.insert("last_dispatch".into(), stamp);
        });
        if let Err(error) = result {
            ctx.claims.release(&claim).await.map_err(adapter)?;
            return Err(error.context("could not persist advancement; claim released"));
        }
    }

    let job_name = object.get("name").and_then(Value::as_str).unwrap_or(id);
    cron_log::log(
        &ctx.root,
        "INFO",
        "cron.scheduler",
        &format!("Running job '{job_name}' (ID: {id})"),
    );
    let executed = execute_claimed(
        ctx.root.clone(),
        &ctx.claims,
        &claim,
        &mut model,
        &tools,
        &ctx.config,
        spec.prompt.clone(),
    )
    .await;
    let outcome = match executed {
        Ok(outcome) => outcome,
        Err(error) => {
            cron_log::log(
                &ctx.root,
                "ERROR",
                "cron.scheduler",
                &format!("Job '{id}': dispatch failed: {error:#}"),
            );
            out.push(format!("{id}: dispatch failed: {error:#}"));
            return Ok(out);
        }
    };
    let verdict = Verdict::of(&outcome);
    match &verdict {
        Verdict::Ok => cron_log::log(
            &ctx.root,
            "INFO",
            "cron.scheduler",
            &format!("Job '{job_name}' completed successfully"),
        ),
        Verdict::Failed(detail) => cron_log::log(
            &ctx.root,
            "ERROR",
            "cron.scheduler",
            &format!("Job '{id}': {detail}"),
        ),
        Verdict::Cancelled => cron_log::log(
            &ctx.root,
            "INFO",
            "cron.scheduler",
            &format!("Job '{id}': cancelled"),
        ),
    }
    record_run(ctx, id, &spec, &verdict, false)?;
    out.push(format!("{id}: ran {occurrence}: {}", verdict.label()));
    if let Ok(response) = outcome {
        out.push(format!("{id}: response: {response}"));
    }
    Ok(out)
}

/// How a run ended. A `cron cancel` is a terminal outcome but not a failure.
enum Verdict {
    Ok,
    Failed(String),
    Cancelled,
}

impl Verdict {
    fn of(outcome: &Result<String>) -> Self {
        match outcome {
            Ok(_) => Self::Ok,
            Err(error) if error.downcast_ref::<Cancelled>().is_some() => Self::Cancelled,
            Err(error) => Self::Failed(format!("{error:#}").chars().take(500).collect()),
        }
    }
    fn label(&self) -> &'static str {
        match self {
            Self::Ok => "succeeded",
            Self::Failed(_) => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Upstream `mark_job_run` (`cron/jobs.py:2466`): stamp the outcome, bump `repeat.completed`,
/// recompute `next_run_at` or retire the record. An `extra` (manual, off-slot) run leaves the
/// repeat budget and the pending occurrence alone (`cron/extra_fire.py:settle`). Incident
/// bookkeeping follows `cron/scheduler.py:2823-2827`.
fn record_run(ctx: &Ctx, id: &str, spec: &Spec, verdict: &Verdict, extra: bool) -> Result<()> {
    let recurring = spec.kind != Kind::Once;
    let finished = ctx.now_local().to_rfc3339();
    let fresh_next = next_recurring(ctx, spec, ctx.now);
    let now = ctx.now_local();
    update(ctx, id, |j| {
        j.insert("last_run_at".into(), json!(finished));
        j.insert("last_run_silent".into(), json!(false));
        j.remove("manual_run_at");
        let streak = j.get("failure_streak").and_then(Value::as_u64).unwrap_or(0);
        match verdict {
            Verdict::Ok => {
                j.insert("last_status".into(), json!("ok"));
                j.insert("last_error".into(), Value::Null);
                j.insert("failure_streak".into(), json!(0));
            }
            Verdict::Cancelled => {
                j.insert("last_status".into(), json!("cancelled"));
                j.insert("last_error".into(), Value::Null);
            }
            Verdict::Failed(detail) => {
                j.insert("last_status".into(), json!("error"));
                j.insert("last_error".into(), json!(detail));
                j.insert("failure_streak".into(), json!(streak + 1));
                j.insert(
                    "last_failure".into(),
                    json!({"at": finished, "detail": detail}),
                );
            }
        }
        j.remove("fire_claim");
        j.remove("pending_slot");
        if extra {
            let pending = j
                .get("next_run_at")
                .and_then(Value::as_str)
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                .is_some_and(|at| at > now);
            if !pending {
                // The slot passed while the run was in flight: a one-shot fires at once, a
                // recurring job drops it for its next natural occurrence.
                match (recurring, fresh_next) {
                    (false, _) => {
                        j.insert("next_run_at".into(), json!(finished));
                    }
                    (true, Some(next)) => {
                        j.insert("next_run_at".into(), json!(next.to_rfc3339()));
                    }
                    (true, None) => {}
                }
            }
            return;
        }
        let mut done = !recurring;
        if let Some(repeat) = j.get_mut("repeat").and_then(Value::as_object_mut) {
            let completed = repeat.get("completed").and_then(Value::as_u64).unwrap_or(0) + 1;
            repeat.insert("completed".into(), json!(completed));
            if let Some(times) = repeat.get("times").and_then(Value::as_u64)
                && times > 0
                && completed >= times
            {
                done = true;
            }
        }
        if done {
            complete(j);
        } else if let Some(n) = fresh_next {
            j.insert("next_run_at".into(), json!(n.to_rfc3339()));
            if j.get("state").and_then(Value::as_str) != Some("paused") {
                j.insert("state".into(), json!("scheduled"));
            }
        } else {
            j.insert("state".into(), json!("error"));
            j.insert(
                "last_error".into(),
                json!("Failed to compute next run for recurring schedule"),
            );
        }
    })?;
    match verdict {
        Verdict::Ok => cron_incidents_cmd::record_recovery(&ctx.root, id),
        Verdict::Failed(detail) => {
            cron_incidents_cmd::record_failure(&ctx.root, id, detail);
        }
        Verdict::Cancelled => {}
    }
    Ok(())
}

/// Result of `hermes cron run`.
pub struct ManualRun {
    pub lines: Vec<String>,
    pub response: Option<String>,
    pub success: bool,
}

/// `hermes cron run`: upstream `_job_action("run")` -> `_action_run` -> `claim_job_for_fire(manual=True)`
/// (`cron/jobs.py:2710`) -> `run_one_job`. A paused/disabled/finished job is refused with
/// upstream's `NOT_RUNNABLE_ERROR` (`cron/constants.py`); a live claim refuses a double fire. A run
/// before the stored slot is an extra fire that preserves the slot and repeat budget; a run once
/// the slot is due (or when none is stored) IS the occurrence and advances the record.
pub async fn run_manual(
    root: PathBuf,
    now: DateTime<Utc>,
    fixture: Option<PathBuf>,
    ttl: i64,
    reference: &str,
) -> Result<ManualRun> {
    let config_source = profiles::read_config(&root)?;
    let config = ModelConfig::parse_for_profile(&root, &config_source)
        .context("read profile model settings")?;
    let profile_zone = config
        .timezone
        .as_deref()
        .map(str::parse::<Tz>)
        .transpose()
        .context("profile timezone must be a valid IANA timezone")?;
    let jobs = cron_list::read_jobs(&root)?;
    let index = cron_list::resolve_job_index(&jobs, reference)?.ok_or_else(|| {
        anyhow::anyhow!(
            "Failed to run job: Job with ID or name '{reference}' not found. Use `hermes cron list` to inspect jobs."
        )
    })?;
    let object = jobs[index].as_object().context("invalid job")?.clone();
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .context("job has no id")?
        .to_owned();
    let label = format!(
        "{} ({reference})",
        object
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(reference)
    );
    let mut lines = vec![format!("Triggered job: {label}")];
    let skipped = |mut lines: Vec<String>, why: &str| {
        lines.push(format!("  {why}"));
        ManualRun {
            lines,
            response: None,
            success: true,
        }
    };
    // is_job_runnable (jobs.py:540): enabled, with no pause marker.
    let enabled = !matches!(object.get("enabled"), Some(Value::Bool(false)));
    let paused = object.get("state").and_then(Value::as_str) == Some("paused")
        || object
            .get("paused_at")
            .is_some_and(|v| !v.is_null() && v != "");
    if !enabled || paused {
        return Ok(skipped(
            lines,
            "Job is paused/disabled; resume it before running.",
        ));
    }
    // Refuse unsupported jobs before any store is created.
    require_prompt_only(&object)?;
    validate_manual_occurrence(&object, profile_zone)?;
    let ctx = Ctx {
        claims: SqliteCronClaims::open(root.clone())
            .await
            .map_err(adapter)?,
        root: root.clone(),
        now,
        profile_zone,
        ttl,
        config,
        config_source,
        fixture,
    };
    let spec = spec(&ctx, &object)?;
    let state = object.get("state").and_then(Value::as_str).unwrap_or("");
    ensure!(
        state != "error" || spec.kind != Kind::Once,
        "one-shot job is in error state"
    );

    // Live claim -> refuse; a stale one is fenced as failed and recovered (as the tick does).
    if let Some(claim) = ctx.claims.get(&id).await.map_err(adapter)? {
        let stamp = ctx.claims.claimed_at(&id).await.map_err(adapter)?;
        let age = stamp.map(|t| now.timestamp() - t);
        if !age.is_some_and(|a| a < 0 || a >= ttl) {
            return Ok(skipped(
                lines,
                "Job is already being fired by the scheduler; not run again.",
            ));
        }
        ensure!(
            ctx.claims
                .finish(&claim, CronOutcome::Failed)
                .await
                .map_err(adapter)?,
            "stale claim changed during recovery"
        );
    }

    let mut tools = build_cron_tools(&root, &ctx.config_source).await?;
    let mut model = build_model(&root, &ctx.config, &mut tools, ctx.fixture.as_deref())?;
    let occurrence = now.to_rfc3339_opts(chrono::SecondsFormat::Micros, false);
    let Some(claim) = ctx
        .claims
        .try_claim_at(&id, &occurrence, now.timestamp())
        .await
        .map_err(adapter)?
    else {
        return Ok(skipped(
            lines,
            "Job is already being fired by the scheduler; not run again.",
        ));
    };

    let stored_next = match object.get("next_run_at") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_instant(value, "next_run_at")?),
    };
    let extra = stored_next.is_some_and(|next| next > now);
    if !extra && spec.kind != Kind::Once {
        // Claiming the due occurrence advances the schedule before dispatch (jobs.py:2766-2775).
        if let Some(next) = next_recurring(&ctx, &spec, now) {
            let advance = update(&ctx, &id, |j| {
                j.insert("next_run_at".into(), json!(next.to_rfc3339()));
            });
            if let Err(error) = advance {
                ctx.claims.release(&claim).await.map_err(adapter)?;
                return Err(error.context("could not persist advancement; claim released"));
            }
        }
    }
    let job_name = object.get("name").and_then(Value::as_str).unwrap_or(&id);
    cron_log::log(
        &root,
        "INFO",
        "cron.scheduler",
        &format!("Running job '{job_name}' (ID: {id})"),
    );
    let executed = execute_claimed(
        root.clone(),
        &ctx.claims,
        &claim,
        &mut model,
        &tools,
        &ctx.config,
        spec.prompt.clone(),
    )
    .await;
    let outcome = match executed {
        Ok(outcome) => outcome,
        Err(error) => {
            cron_log::log(
                &root,
                "ERROR",
                "cron.scheduler",
                &format!("Job '{id}': dispatch failed: {error:#}"),
            );
            lines.push(format!("  Job could not be dispatched: {error:#}"));
            return Ok(ManualRun {
                lines,
                response: None,
                success: false,
            });
        }
    };
    let verdict = Verdict::of(&outcome);
    match &verdict {
        Verdict::Ok => cron_log::log(
            &root,
            "INFO",
            "cron.scheduler",
            &format!("Job '{job_name}' completed successfully"),
        ),
        Verdict::Failed(detail) => cron_log::log(
            &root,
            "ERROR",
            "cron.scheduler",
            &format!("Job '{id}': {detail}"),
        ),
        Verdict::Cancelled => cron_log::log(
            &root,
            "INFO",
            "cron.scheduler",
            &format!("Job '{id}': cancelled"),
        ),
    }
    record_run(&ctx, &id, &spec, &verdict, extra)?;
    let next = cron_list::resolve_job(&root, &id)?.and_then(|job| {
        job.get("next_run_at")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    if let Some(next) = next {
        lines.push(format!("  Next run: {next}"));
    }
    lines.push(match &verdict {
        Verdict::Cancelled => "  Ran now: cancelled.".to_owned(),
        v => format!("  Ran now: {}.", v.label()),
    });
    Ok(ManualRun {
        lines,
        response: outcome.ok(),
        success: !matches!(verdict, Verdict::Failed(_)),
    })
}
