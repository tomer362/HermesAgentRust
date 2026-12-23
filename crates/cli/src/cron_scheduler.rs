//! Explicit, opt-in cron scheduler engine (`hermes cron daemon`).
//!
//! This is the bounded loop/daemon layer above the profile's `cron/jobs.json` store. It keeps the
//! existing one-shot `cron tick` and `cron run` prompt-only paths untouched. A daemon pass
//! recovers stale durable claims/execution rows, evaluates grace/missed/catch-up policy, claims
//! due occurrences durably, executes prompt, script/no-agent, skill and toolset jobs, delivers
//! through the gateway `DeliveryRouter` + `SqliteDeliveryLedger`, and records retry/quota policy.
//!
//! Activation is never implicit: the CLI requires explicit opt-in flags, a single bounded
//! iteration count, and a profile daemon lock. Gaps relative to the pinned Python scheduler are
//! documented in `PORT_SPEC/parity.md` and in `docs/cron-scheduler.md`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use chrono::{
    DateTime, Duration as ChronoDuration, FixedOffset, Offset, SecondsFormat, TimeZone, Timelike,
    Utc,
};
use chrono_tz::Tz;
use hermes_config::model::ModelConfig;
use hermes_gateway::delivery::{
    CronDeliveryRequest, DeliveryResult, DeliveryRouter, DeliveryTarget, refused_send,
};
use hermes_gateway::platform::{PlatformId, SessionSource};
use hermes_runtime::cron_expression::CronExpression;
use hermes_runtime::cron_planning::{
    CronDueInput, DueInput, DuePlan, MissingNextRunPlan, MissingNextRunSchedule, Schedule,
    cron_grace_seconds, dispatch_lateness, interval_grace_seconds, plan_cron_due, plan_due,
    recover_missing_next_run,
};
use hermes_sqlite::{CronExecutions, CronOutcome, SqliteCronClaims, SqliteDeliveryLedger};
use hermes_tools::mcp::McpSelection;
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::cron_incidents_cmd;
use crate::cron_run::{self, Cancelled};
use crate::cron_script;
use crate::{ChatModel, Tools, Toolset, cron_list, profiles};

pub const DEFAULT_CLAIM_TTL_SECONDS: i64 = 1800;
pub const DEFAULT_SCRIPT_TIMEOUT_SECONDS: u64 = 120;
pub const DEFAULT_MAX_JOBS_PER_TICK: usize = 30;

type SenderFn = Arc<dyn Fn(&DeliveryTarget, &str) -> DeliveryResult + Send + Sync>;

/// Runtime scheduler configuration. The default sender refuses outbound targets and records the
/// refusal in the delivery ledger, matching the port's delivery contract.
#[derive(Clone)]
pub struct SchedulerConfig {
    pub root: PathBuf,
    pub fixture: Option<PathBuf>,
    pub claim_ttl_seconds: i64,
    pub script_timeout: Duration,
    pub max_jobs_per_tick: usize,
    pub sender: SenderFn,
}

impl SchedulerConfig {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            fixture: None,
            claim_ttl_seconds: DEFAULT_CLAIM_TTL_SECONDS,
            script_timeout: Duration::from_secs(DEFAULT_SCRIPT_TIMEOUT_SECONDS),
            max_jobs_per_tick: DEFAULT_MAX_JOBS_PER_TICK,
            sender: Arc::new(refused_send),
        }
    }

    pub fn with_fixture(mut self, fixture: Option<PathBuf>) -> Self {
        self.fixture = fixture;
        self
    }

    pub fn with_claim_ttl_seconds(mut self, seconds: i64) -> Self {
        self.claim_ttl_seconds = seconds.max(1);
        self
    }

    pub fn with_script_timeout(mut self, timeout: Duration) -> Self {
        self.script_timeout = timeout;
        self
    }

    pub fn with_max_jobs_per_tick(mut self, max: usize) -> Self {
        self.max_jobs_per_tick = max.max(1);
        self
    }

    #[allow(dead_code)]
    pub fn with_sender(
        mut self,
        sender: impl Fn(&DeliveryTarget, &str) -> DeliveryResult + Send + Sync + 'static,
    ) -> Self {
        self.sender = Arc::new(sender);
        self
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TickReport {
    pub lines: Vec<String>,
    pub ran: usize,
    pub missed: usize,
}

/// Process identity shared by every tick of this process (upstream `_PROCESS_ID`).
fn process_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

fn process_start_time(pid: i64) -> Option<i64> {
    u32::try_from(pid)
        .ok()
        .and_then(hermes_config::gateway_pid::process_start_time)
}

fn owner_alive(pid: i64, started_at: Option<i64>) -> bool {
    let Ok(pid) = u32::try_from(pid).map_err(|_| ()) else {
        return false;
    };
    let Some(current) = hermes_config::gateway_pid::process_start_time(pid) else {
        return hermes_config::gateway_pid::is_alive(pid);
    };
    match started_at {
        None => hermes_config::gateway_pid::is_alive(pid),
        Some(recorded) => hermes_config::gateway_pid::start_times_match(
            recorded,
            current,
            hermes_config::gateway_pid::START_TIME_DRIFT_TOLERANCE,
        ),
    }
}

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
    skills: Vec<String>,
    script: Option<String>,
    no_agent: bool,
    workdir: Option<String>,
    interpreter: Option<String>,
    enabled_toolsets: Option<Vec<String>>,
    deliver: String,
    failure_deliver: Option<String>,
    origin: Option<SessionSource>,
}

struct Ctx {
    config: SchedulerConfig,
    root: PathBuf,
    now: DateTime<Utc>,
    profile_zone: Option<Tz>,
    model_config: ModelConfig,
    config_source: String,
    claims: SqliteCronClaims,
    executions: CronExecutions,
    router: DeliveryRouter,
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
    fn now_iso(&self) -> String {
        self.now_local().to_rfc3339()
    }
}

fn jobs_path(root: &Path) -> PathBuf {
    root.join("cron").join("jobs.json")
}

fn read_doc(root: &Path) -> Result<Value> {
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

fn update(ctx: &Ctx, id: &str, f: impl FnOnce(&mut Map<String, Value>)) -> Result<()> {
    cron_list::with_jobs_lock(&ctx.root, || {
        let mut doc = read_doc(&ctx.root)?;
        let job = jobs_mut(&mut doc)?
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .find(|job| job.get("id").and_then(Value::as_str) == Some(id))
            .context("job disappeared during scheduler pass")?;
        f(job);
        if let Value::Object(map) = &mut doc {
            map.insert("updated_at".into(), Value::String(ctx.now_iso()));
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

fn is_blank(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.trim().is_empty(),
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::Bool(flag)) => !flag,
        Some(_) => false,
    }
}

fn verify_fields(object: &Map<String, Value>) -> Result<()> {
    const EXTRA_FIELDS: &[&str] = &[
        "quota_hold_until",
        "quota_hold_cron_expr",
        "unreachable_retry",
        "run_claim",
        "canonical_completions",
        "manual_run_prompt",
        "preflight_alerted",
    ];
    for key in object.keys() {
        ensure!(
            cron_run::KNOWN_FIELDS.contains(&key.as_str())
                || EXTRA_FIELDS.contains(&key.as_str())
                || object[key].is_null(),
            "unsupported job field: {key}"
        );
    }
    for (key, what) in [
        ("monitor_script", "has a monitor script"),
        ("monitor_url", "has a monitor URL"),
        ("context_from", "uses context_from continuity"),
        ("model", "pins a model"),
        ("provider", "pins a provider"),
        ("base_url", "pins a base URL"),
        ("reasoning_effort", "pins a reasoning effort"),
    ] {
        ensure!(
            is_blank(object.get(key)),
            "job {what}, which the scheduler daemon does not support; clear it before enabling the daemon"
        );
    }
    Ok(())
}

fn parse_origin(value: Option<&Value>) -> Option<SessionSource> {
    let object = value?.as_object()?;
    let platform = object.get("platform")?.as_str()?.trim();
    let chat_id = object.get("chat_id")?.as_str()?.trim();
    if platform.is_empty() || chat_id.is_empty() {
        return None;
    }
    let mut source = SessionSource::new(PlatformId::new(platform), chat_id);
    source.thread_id = object
        .get("thread_id")
        .and_then(Value::as_str)
        .filter(|thread| !thread.trim().is_empty())
        .map(str::to_owned);
    source.chat_name = object
        .get("chat_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    source.user_id = object
        .get("user_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    source.message_id = object
        .get("message_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(source)
}

fn spec(ctx: &Ctx, object: &Map<String, Value>) -> Result<Spec> {
    verify_fields(object)?;
    let no_agent = object
        .get("no_agent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prompt = object
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let script = object
        .get("script")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let skills: Vec<String> = match object.get("skills") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .collect(),
        _ => object
            .get("skill")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| vec![value.to_owned()])
            .unwrap_or_default(),
    };
    if no_agent {
        ensure!(
            script.is_some(),
            "no_agent=True requires a script — with no agent and no script there is nothing for the job to run."
        );
    } else {
        ensure!(
            !prompt.trim().is_empty() || script.is_some() || !skills.is_empty(),
            "Cron job has nothing to run: the prompt is blank and no script or skill(s) are set. Provide a prompt, a script, or at least one skill."
        );
    }
    let schedule = object
        .get("schedule")
        .and_then(Value::as_object)
        .context("job requires a schedule")?;
    let job_zone = match object.get("timezone") {
        None | Some(Value::Null) => None,
        Some(Value::String(zone)) if zone.trim().is_empty() => None,
        Some(Value::String(zone)) => Some(
            zone.parse::<Tz>()
                .context("job timezone must be a valid IANA timezone")?,
        ),
        _ => bail!("invalid job timezone"),
    };
    let zone = job_zone.or(ctx.profile_zone);
    let kind = match schedule.get("kind").and_then(Value::as_str) {
        Some("once") => Kind::Once,
        Some("interval") => {
            let minutes = schedule
                .get("minutes")
                .and_then(Value::as_i64)
                .filter(|minutes| *minutes > 0)
                .context("interval minutes must be positive")?;
            Kind::Interval(minutes)
        }
        Some("cron") => Kind::Cron,
        _ => bail!("only one-shot, interval, and supported numeric cron jobs are supported"),
    };
    let expression = if kind == Kind::Cron {
        let expr = schedule
            .get("expr")
            .and_then(Value::as_str)
            .context("cron schedule requires expr")?;
        ensure!(
            zone.is_some(),
            "cron scheduling requires an explicit IANA timezone"
        );
        Some(CronExpression::parse(expr).context("unsupported cron expression")?)
    } else {
        None
    };
    let catch_up = match object.get("catch_up") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(flag)) => Some(*flag),
        _ => bail!("invalid catch_up"),
    };
    let grace_override = match object.get("grace_minutes") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|minutes| minutes.checked_mul(60))
                .context("invalid grace_minutes")?,
        ),
    };
    let enabled_toolsets = match object.get("enabled_toolsets") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                        .context("enabled_toolsets must contain toolset names")
                })
                .collect::<Result<Vec<_>>>()?,
        ),
        _ => bail!("enabled_toolsets must be a list of toolset names (or [] for none)"),
    };
    let deliver = match object.get("deliver") {
        Some(Value::String(value)) if !value.trim().is_empty() => value.trim().to_owned(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join(","),
        _ => "local".to_owned(),
    };
    let failure_deliver = object
        .get("failure_deliver")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let workdir = object
        .get("workdir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let interpreter = object
        .get("interpreter")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    Ok(Spec {
        prompt,
        kind,
        expression,
        zone,
        catch_up,
        grace_override,
        skills,
        script,
        no_agent,
        workdir,
        interpreter,
        enabled_toolsets,
        deliver,
        failure_deliver,
        origin: parse_origin(object.get("origin")),
    })
}

fn catches_up(spec: &Spec, profile_default: bool) -> bool {
    spec.catch_up.unwrap_or(match spec.kind {
        Kind::Once => false,
        _ => spec.grace_override.is_none() && profile_default,
    })
}

fn next_recurring(ctx: &Ctx, spec: &Spec, after: DateTime<Utc>) -> Option<DateTime<FixedOffset>> {
    match spec.kind {
        Kind::Interval(minutes) => {
            Some(ctx.local(after.checked_add_signed(ChronoDuration::try_minutes(minutes)?)?))
        }
        Kind::Cron => spec
            .expression
            .as_ref()?
            .next_after(ctx.local(after), spec.zone?)
            .ok(),
        Kind::Once => None,
    }
}

fn next_after_cursor(ctx: &Ctx, spec: &Spec, cursor: DateTime<Utc>) -> Option<DateTime<Utc>> {
    match spec.kind {
        Kind::Interval(minutes) => cursor
            .checked_add_signed(ChronoDuration::try_minutes(minutes)?)
            .map(|value| value.with_timezone(&Utc)),
        Kind::Cron => spec
            .expression
            .as_ref()?
            .next_after(ctx.local(cursor), spec.zone?)
            .ok()
            .map(|value| value.with_timezone(&Utc)),
        Kind::Once => None,
    }
}

fn count_missed_slots(
    ctx: &Ctx,
    spec: &Spec,
    first: DateTime<Utc>,
    now: DateTime<Utc>,
) -> (i64, bool) {
    let mut count = 0_i64;
    let mut cursor = Some(first);
    while let Some(at) = cursor {
        if at > now {
            break;
        }
        if count >= 1000 {
            return (1000, true);
        }
        count += 1;
        let following = next_after_cursor(ctx, spec, at);
        if following == Some(at) {
            break;
        }
        cursor = following;
    }
    (count, false)
}

fn complete(job: &mut Map<String, Value>) {
    job.insert("enabled".into(), json!(false));
    job.insert("state".into(), json!("completed"));
    job.insert("next_run_at".into(), Value::Null);
    job.remove("quota_hold_until");
    job.remove("quota_hold_cron_expr");
    job.remove("unreachable_retry");
}

fn sanitize_error(error: &str) -> String {
    let redacted = hermes_tools::redact::redact_sensitive_text(error, true);
    redacted.chars().take(500).collect()
}

fn is_silence_response(text: &str) -> bool {
    let is_token = |line: &str| {
        let token = line.trim().to_ascii_lowercase();
        matches!(
            token.as_str(),
            "[silent]" | "silent" | "no_reply" | "no reply"
        )
    };
    if is_token(text) {
        return true;
    }
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    lines.first().is_some_and(|line| is_token(line))
        || lines.last().is_some_and(|line| is_token(line))
}

fn agent_failure_marker(response: &str) -> Option<String> {
    let first = response.lines().next().unwrap_or("").trim();
    if !first.contains("[CRON_FAILURE]") {
        return None;
    }
    let detail = response.trim_start_matches(first).trim().to_owned();
    Some(if detail.is_empty() {
        "[CRON_FAILURE]".to_owned()
    } else {
        detail
    })
}

fn platform_known(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "telegram"
            | "discord"
            | "slack"
            | "whatsapp_cloud"
            | "matrix"
            | "signal"
            | "mattermost"
            | "teams"
            | "email"
            | "sms"
            | "webhook"
            | "api_server"
            | "local"
    )
}

enum DeliveryMode {
    Suppressed,
    NotConfigured,
    Targets(Vec<DeliveryTarget>),
}

fn resolve_delivery(raw: &str, origin: &Option<SessionSource>) -> DeliveryMode {
    let mut targets = Vec::new();
    let mut unresolved_origin = false;
    for part in raw
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let lower = part.to_ascii_lowercase();
        if lower == "local" {
            continue;
        }
        if lower == "origin" {
            if let Some(origin) = origin {
                targets.push(DeliveryTarget::parse(
                    "origin",
                    Some(origin),
                    platform_known,
                ));
            } else {
                unresolved_origin = true;
            }
            continue;
        }
        targets.push(DeliveryTarget::parse(part, origin.as_ref(), platform_known));
    }
    if targets.is_empty() {
        if unresolved_origin {
            DeliveryMode::NotConfigured
        } else {
            DeliveryMode::Suppressed
        }
    } else {
        DeliveryMode::Targets(targets)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Disposition {
    Delivered,
    Failed(String),
    Suppressed,
    NotConfigured,
}

impl Disposition {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Failed(_) => "failed",
            Self::Suppressed => "suppressed",
            Self::NotConfigured => "not_configured",
        }
    }
    fn error(&self) -> Option<&str> {
        match self {
            Self::Failed(error) => Some(error),
            _ => None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn deliver_content(
    ctx: &Ctx,
    job_id: &str,
    execution_id: &str,
    spec: &Spec,
    content: &str,
    failed: bool,
    silent: bool,
    withheld: bool,
) -> Disposition {
    if withheld || silent {
        return Disposition::Suppressed;
    }
    let raw = if failed {
        spec.failure_deliver.as_deref().unwrap_or(&spec.deliver)
    } else {
        spec.deliver.as_str()
    };
    match resolve_delivery(raw, &spec.origin) {
        DeliveryMode::Suppressed => Disposition::Suppressed,
        DeliveryMode::NotConfigured => Disposition::NotConfigured,
        DeliveryMode::Targets(targets) => {
            let now =
                ctx.now.timestamp() as f64 + f64::from(ctx.now.timestamp_subsec_millis()) / 1000.0;
            let request = CronDeliveryRequest {
                execution_id,
                job_id,
                session_key: &format!("cron:{job_id}"),
                content,
                adapter_profile: None,
                targets: &targets,
            };
            let results = ctx.router.deliver_cron(
                &request,
                |target, body| (ctx.config.sender)(target, body),
                now,
            );
            let errors: Vec<String> = results
                .iter()
                .filter(|entry| !entry.result.success)
                .map(|entry| {
                    format!(
                        "{}: {}",
                        entry.result.target,
                        entry.result.error.as_deref().unwrap_or("delivery failed")
                    )
                })
                .collect();
            if errors.is_empty() {
                Disposition::Delivered
            } else {
                Disposition::Failed(errors.join("; "))
            }
        }
    }
}

/// Unreachable/storage-busy/model-reached failure classification, kept pure for tests.
#[derive(Clone, Debug, PartialEq)]
pub enum FailurePolicy {
    None,
    QuotaHold { seconds: f64 },
    Unreachable { cause: &'static str },
}

pub fn classify_failure(error: &str) -> FailurePolicy {
    let lower = error.to_ascii_lowercase();
    let quota_context = lower.contains("quota")
        || lower.contains("rate limit")
        || lower.contains("rate-limit")
        || lower.contains("usage limit")
        || lower.contains("usage_limit")
        || lower.contains("too many requests");
    if quota_context {
        let regex = Regex::new(r"(?i)retry[_ ]after[ =:]+(\d+(?:\.\d+)?)s?").expect("quota regex");
        if let Some(seconds) = regex
            .captures(error)
            .and_then(|captures| captures.get(1))
            .and_then(|value| value.as_str().parse::<f64>().ok())
            .filter(|seconds| *seconds > 0.0)
        {
            return FailurePolicy::QuotaHold { seconds };
        }
    }
    let storage_busy = lower.contains("session_persistence_failed:locked")
        || lower.contains("database is locked")
        || lower.contains("session storage busy")
        || lower.contains("database table is locked");
    if storage_busy {
        return FailurePolicy::Unreachable {
            cause: "storage_busy",
        };
    }
    let unreachable = [
        "connecterror",
        "connecttimeout",
        "readtimeout",
        "networkerror",
        "connectionerror",
        "connectionreset",
        "connection refused",
        "failed to resolve",
        "temporary failure in name resolution",
        "nodename nor servname",
        "name or service not known",
        "network is unreachable",
        "dns",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if unreachable {
        FailurePolicy::Unreachable {
            cause: "model_unreachable",
        }
    } else {
        FailurePolicy::None
    }
}

fn quota_hold_notice(seconds: f64) -> String {
    format!(
        "\nThe provider's usage window is closed for about {:.1}h. This job is held through the window and resumes at the first safe opportunity afterwards; no further alerts are sent while the provider is unavailable.",
        seconds / 3600.0
    )
}

fn unreachable_delays(cause: &str) -> &'static [i64] {
    if cause == "storage_busy" {
        &[60, 300]
    } else {
        &[300, 900, 1800]
    }
}

fn quota_hold_recovery_exception(job: &Map<String, Value>, occurrence: &str) -> bool {
    job.get("quota_hold_until").and_then(Value::as_str) == Some(occurrence)
        && job
            .get("quota_hold_cron_expr")
            .and_then(Value::as_str)
            .is_none_or(|expr| {
                job.get("schedule")
                    .and_then(|schedule| schedule.get("expr"))
                    .and_then(Value::as_str)
                    == Some(expr)
            })
}

fn retry_exception(job: &Map<String, Value>, occurrence: &str) -> bool {
    let state = job.get("unreachable_retry").and_then(Value::as_object);
    state.is_some_and(|state| {
        state.get("at").and_then(Value::as_str) == Some(occurrence)
            && state.get("expr").and_then(Value::as_str)
                == job
                    .get("schedule")
                    .and_then(|schedule| schedule.get("expr"))
                    .and_then(Value::as_str)
    })
}

fn record_missed_lines(
    ctx: &Ctx,
    id: &str,
    count: i64,
    first: &str,
    detail: &str,
    capped: bool,
) -> Result<()> {
    let mut detail = detail.to_owned();
    if capped {
        detail.push_str("; counting stopped at 1000");
    }
    let pid = i64::from(std::process::id());
    ctx.executions
        .record_missed(
            id,
            count,
            Some(first),
            &detail,
            process_id(),
            pid,
            process_start_time(pid),
            &ctx.now.to_rfc3339_opts(SecondsFormat::Micros, true),
        )
        .map_err(cron_run::adapter)?;
    Ok(())
}

/// The job's native toolsets, and the MCP servers its allowlist (or the cron platform's) admits.
fn resolve_toolsets(ctx: &Ctx, spec: &Spec) -> Result<(Vec<Toolset>, McpSelection)> {
    let configured = hermes_tools::mcp::load_servers(&ctx.root);
    let native = |name: &&String| {
        name.as_str() != "no_mcp" && hermes_tools::mcp::server_name(name, &configured).is_none()
    };
    let platform = hermes_config::toolsets::platform_toolsets(&ctx.config_source, "cron")
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let mcp = McpSelection::Configured(spec.enabled_toolsets.clone().or_else(|| platform.clone()));
    let mut toolsets = if let Some(names) = &spec.enabled_toolsets {
        names
            .iter()
            .filter(native)
            .map(|name| {
                Toolset::from_name(name)
                    .with_context(|| format!("unknown toolset in enabled_toolsets: {name}"))
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        match platform {
            Some(names) => names
                .iter()
                .filter(native)
                .map(|name| {
                    Toolset::from_name(name).with_context(|| {
                        format!("unknown toolset in platform_toolsets.cron: {name}")
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            None => vec![Toolset::TODO, Toolset::MEMORY, Toolset::SKILLS],
        }
    };
    // Upstream always removes interactive toolsets from cron runs.
    toolsets.retain(|toolset| !matches!(*toolset, Toolset::CLARIFY | Toolset::CRONJOB));
    Ok((toolsets, mcp))
}

fn load_skill_parts(root: &Path, skills: &[String]) -> (Vec<String>, Vec<String>) {
    let tool = hermes_tools::skills_tool::SkillsTool::new(root);
    let mut parts = Vec::new();
    let mut skipped = Vec::new();
    for skill in skills {
        let response = tool.view(&json!({"name": skill}));
        let parsed: Value = match serde_json::from_str(&response) {
            Ok(value) => value,
            Err(_) => {
                skipped.push(skill.clone());
                continue;
            }
        };
        if parsed.get("success").and_then(Value::as_bool) != Some(true) {
            skipped.push(skill.clone());
            continue;
        }
        let content = parsed
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !parts.is_empty() {
            parts.push(String::new());
        }
        parts.push(format!(
            "[IMPORTANT: The user has invoked the \"{skill}\" skill, indicating they want you to follow its instructions. The full skill content is loaded below.]"
        ));
        parts.push(String::new());
        parts.push(content.to_owned());
    }
    (parts, skipped)
}

fn run_time_line(ctx: &Ctx, spec: &Spec) -> String {
    let local = match spec.zone {
        Some(zone) => ctx
            .now
            .with_timezone(&zone.offset_from_utc_datetime(&ctx.now.naive_utc()).fix()),
        None => ctx.now_local(),
    };
    let offset = local.format("%z").to_string();
    let zone = if offset.len() >= 5 {
        format!(" (UTC{}:{})", &offset[..3], &offset[3..])
    } else {
        String::new()
    };
    format!(
        "[CURRENT RUN TIME: {}{zone}]\n\n",
        local.format("%A, %Y-%m-%d %H:%M %Z")
    )
}

enum PromptPlan {
    Run(String),
    Silent,
    Blocked(String),
}

fn build_prompt(
    ctx: &Ctx,
    id: &str,
    spec: &Spec,
    script_result: Option<(bool, String)>,
) -> PromptPlan {
    const CRON_HINT: &str = "[IMPORTANT: You are running as a scheduled cron job. DELIVERY: Your final response will be automatically delivered to the user — do NOT use send_message or try to deliver the output yourself. Just produce your report/output as your final response and the system handles the rest. SILENT: If there is genuinely nothing new to report, respond with exactly \"[SILENT]\" (nothing else) to suppress delivery. [SILENT] is a literal ASCII control token — never translate or rephrase it, whatever language the rest of your answer uses. Never combine [SILENT] with content — either report your findings normally, or say [SILENT] and nothing more.]\n\n";
    let mut prompt = spec.prompt.clone();
    if let Some((ok, output)) = script_result {
        if ok && output.trim().is_empty() {
            return PromptPlan::Silent;
        }
        if ok && !cron_script::parse_wake_gate(&output) {
            return PromptPlan::Silent;
        }
        let (heading, intro) = if ok {
            (
                "Script Output",
                "The following data was collected by a pre-run script. Use it as context for your analysis.",
            )
        } else {
            (
                "Script Error",
                "The data-collection script failed. Report this to the user.",
            )
        };
        prompt = format!("## {heading}\n{intro}\n\n```\n{output}\n```\n\n{prompt}");
    }
    prompt = cron_run::notepad_prompt(&ctx.root, id, prompt);
    let base = format!("{CRON_HINT}{}{prompt}", run_time_line(ctx, spec));
    let assembled = if spec.skills.is_empty() {
        base
    } else {
        let (mut parts, skipped) = load_skill_parts(&ctx.root, &spec.skills);
        if !parts.is_empty() {
            parts.push(String::new());
            parts.push(base);
        } else {
            parts.push(base);
        }
        if !skipped.is_empty() {
            parts.insert(
                0,
                format!(
                    "[IMPORTANT: The following skill(s) were listed for this job but could not be found and were skipped: {}. Start your response with a brief notice so the user is aware.]",
                    skipped.join(", ")
                ),
            );
        }
        parts.join("\n")
    };
    if let Some(error) = hermes_tools::cronjob_manage::scan_cron_prompt(&assembled) {
        return PromptPlan::Blocked(error);
    }
    PromptPlan::Run(assembled)
}

async fn build_tools(ctx: &Ctx, spec: &Spec) -> Result<Tools> {
    let (toolsets, mcp) = resolve_toolsets(ctx, spec)?;
    let workspace = match cron_script::validate_workdir(spec.workdir.as_deref()) {
        Ok(Some(path)) => {
            hermes_tools::workspace::Workspace::open(&path, &ctx.root.join(".cron-workspace-state"))
                .ok()
        }
        _ => None,
    };
    let mcp = hermes_tools::mcp::session_tools(&ctx.root, &mcp).await;
    for problem in &mcp.problems {
        eprintln!("warning: {problem}");
    }
    Ok(Tools::new(false, &toolsets, workspace, &ctx.root)
        .with_mcp_tools(mcp.tools)
        .in_cron())
}

fn recover_stale_executions(ctx: &Ctx) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    for row in ctx.executions.inflight().map_err(cron_run::adapter)? {
        if row.process_id == process_id() && row.pid == i64::from(std::process::id()) {
            continue;
        }
        if owner_alive(row.pid, row.process_started_at) {
            continue;
        }
        let error = "Scheduler restarted after this execution's owner exited before a durable terminal state; whether side effects ran is unknown.";
        if ctx
            .executions
            .terminalize(
                &row.id,
                "unknown",
                Some(error),
                &ctx.now.to_rfc3339_opts(SecondsFormat::Micros, true),
            )
            .map_err(cron_run::adapter)?
        {
            lines.push(format!(
                "{}: recovered stale execution {} as unknown",
                row.job_id, row.id
            ));
        }
    }
    Ok(lines)
}

/// One bounded scheduler pass over the profile. Never loops; the caller owns iteration/shutdown.
pub async fn tick(
    config: &SchedulerConfig,
    now: DateTime<Utc>,
    shutdown: &CancellationToken,
) -> Result<TickReport> {
    let mut report = TickReport::default();
    if hermes_config::estop::is_engaged(&config.root) {
        report.lines.push(
            hermes_config::estop::paused_reply(&config.root)
                .unwrap_or_else(|| "Hermes is paused".to_owned()),
        );
        return Ok(report);
    }
    let config_source = profiles::read_config(&config.root).unwrap_or_default();
    let model_config = ModelConfig::parse_for_profile(&config.root, &config_source)
        .context("read profile model settings")?;
    let profile_zone = model_config
        .timezone
        .as_deref()
        .map(str::parse::<Tz>)
        .transpose()
        .context("profile timezone must be a valid IANA timezone")?;
    let claims = SqliteCronClaims::open(config.root.clone())
        .await
        .map_err(cron_run::adapter)?;
    let executions = CronExecutions::open(config.root.clone()).map_err(cron_run::adapter)?;
    let router = DeliveryRouter::with_ledger(SqliteDeliveryLedger::open(config.root.clone()));
    let ctx = Ctx {
        config: config.clone(),
        root: config.root.clone(),
        now,
        profile_zone,
        model_config,
        config_source,
        claims,
        executions,
        router,
    };

    report.lines.append(&mut recover_stale_executions(&ctx)?);

    // Drain due cron delivery retries (failed ledger rows whose backoff elapsed).
    let epoch = now.timestamp() as f64 + f64::from(now.timestamp_subsec_millis()) / 1000.0;
    for entry in ctx.router.retry_cron_due(
        20,
        |target, content| (ctx.config.sender)(target, content),
        epoch,
    ) {
        report.lines.push(format!(
            "delivery retry {}: {}",
            entry.obligation_id,
            if entry.result.success {
                "delivered".to_owned()
            } else {
                entry.result.error.unwrap_or_else(|| "failed".to_owned())
            }
        ));
    }

    let ids: Vec<String> = cron_list::read_jobs(&ctx.root)?
        .iter()
        .filter_map(|job| job.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut ran = 0_usize;
    for id in ids {
        if ran >= ctx.config.max_jobs_per_tick || shutdown.is_cancelled() {
            break;
        }
        match job(&ctx, &id, shutdown).await {
            Ok((lines, executed, missed)) => {
                report.lines.extend(lines);
                if executed {
                    ran += 1;
                }
                if missed > 0 {
                    report.missed += missed as usize;
                }
            }
            Err(error) => report.lines.push(format!("{id}: skipped: {error:#}")),
        }
    }
    report.ran = ran;
    Ok(report)
}

enum Verdict {
    Success {
        response: String,
        silent: bool,
    },
    Failed {
        error: String,
        alert: Option<String>,
    },
    Cancelled,
}

impl Verdict {
    fn success(&self) -> bool {
        matches!(self, Self::Success { .. })
    }
    fn cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

async fn job(
    ctx: &Ctx,
    id: &str,
    shutdown: &CancellationToken,
) -> Result<(Vec<String>, bool, i64)> {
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
    .find(|job| job.get("id").and_then(Value::as_str) == Some(id))
    .context("job not found")?
    .clone();

    let state = object.get("state").and_then(Value::as_str).unwrap_or("");
    let enabled = match object.get("enabled") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => *flag,
        _ => bail!("invalid enabled state"),
    };
    let paused = state == "paused"
        || object
            .get("paused_at")
            .is_some_and(|value| !value.is_null());
    if !enabled || paused || state == "completed" {
        return Ok((out, false, 0));
    }
    let spec = spec(ctx, &object)?;
    ensure!(
        state != "error" || spec.kind != Kind::Once,
        "one-shot job is in error state"
    );

    if let Some(claim) = ctx.claims.get(id).await.map_err(cron_run::adapter)? {
        let stamp = ctx.claims.claimed_at(id).await.map_err(cron_run::adapter)?;
        let age = stamp.map(|t| ctx.now.timestamp() - t);
        let stale = age.is_some_and(|a| a < 0 || a >= ctx.config.claim_ttl_seconds);
        if !stale {
            out.push(format!(
                "{id}: skipped: occurrence {} is claimed by another run",
                claim.occurrence
            ));
            return Ok((out, false, 0));
        }
        ensure!(
            ctx.claims
                .finish(&claim, CronOutcome::Failed)
                .await
                .map_err(cron_run::adapter)?,
            "stale claim changed during recovery"
        );
        out.push(format!(
            "{id}: recovered stale claim for {}; occurrence fenced as failed",
            claim.occurrence
        ));
    }

    // Runtime lifecycle guard: refuse before any script or model side effect.
    if let Err(refusal) = hermes_tools::cronjob_manage::check_cron_lifecycle(
        &ctx.root,
        &spec.prompt,
        spec.script.as_deref(),
    ) {
        let reason = format!("Auto-paused by scheduler lifecycle guard: {refusal}");
        update(ctx, id, |job| {
            job.insert("enabled".into(), json!(false));
            job.insert("state".into(), json!("paused"));
            job.insert("paused_at".into(), json!(ctx.now_iso()));
            job.insert("paused_reason".into(), json!(reason));
        })?;
        out.push(format!("{id}: blocked by lifecycle guard"));
        return Ok((out, false, 0));
    }

    let mut next = match object.get("next_run_at") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_instant(value, "next_run_at")?),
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
                        has_last_run: object
                            .get("last_run_at")
                            .is_some_and(|value| !value.is_null()),
                    },
                    ctx.profile_zone.unwrap_or(Tz::UTC),
                ) {
                    MissingNextRunPlan::Recover(t) => Some(t.with_timezone(&Utc)),
                    MissingNextRunPlan::Skip => None,
                }
            }
            _ => next_recurring(ctx, &spec, ctx.now).map(|value| value.with_timezone(&Utc)),
        };
        let Some(recovered) = recovered else {
            return Ok((out, false, 0));
        };
        let text = ctx.local(recovered).to_rfc3339();
        update(ctx, id, |job| {
            job.insert("next_run_at".into(), json!(text));
            if job.get("state").and_then(Value::as_str) == Some("error") {
                job.insert("state".into(), json!("scheduled"));
            }
        })?;
        out.push(format!("{id}: recovered missing next_run_at {text}"));
        next = Some(recovered);
    }
    let next = next.context("next_run_at")?;
    let occurrence = next.to_rfc3339();
    let recurring = spec.kind != Kind::Once;

    if ctx
        .claims
        .outcome(id, &occurrence)
        .await
        .map_err(cron_run::adapter)?
        .is_some()
    {
        if recurring {
            let following =
                next_recurring(ctx, &spec, ctx.now).context("cannot compute next run")?;
            update(ctx, id, |job| {
                job.insert("next_run_at".into(), json!(following.to_rfc3339()));
            })?;
            out.push(format!(
                "{id}: occurrence {occurrence} already finished; advanced to {}",
                following.to_rfc3339()
            ));
        } else {
            let at = ctx.now_local().to_rfc3339();
            update(ctx, id, |job| {
                complete(job);
                job.entry("last_run_at").or_insert(json!(at));
                job.entry("last_status").or_insert(json!("error"));
            })?;
            out.push(format!(
                "{id}: one-shot occurrence already finished; completed"
            ));
        }
        return Ok((out, false, 0));
    }
    if next > ctx.now {
        return Ok((out, false, 0));
    }

    if let (Kind::Cron, Some(expr), Some(zone)) = (spec.kind, &spec.expression, spec.zone) {
        let on_lattice = next.second() == 0
            && next.nanosecond() == 0
            && expr
                .next_after((next - ChronoDuration::minutes(1)).into(), zone)
                .is_ok_and(|expected| expected.with_timezone(&Utc) == next);
        let parked_exception = quota_hold_recovery_exception(&object, &occurrence)
            || retry_exception(&object, &occurrence);
        if !on_lattice && !parked_exception {
            let following =
                next_recurring(ctx, &spec, ctx.now).context("cannot compute next run")?;
            update(ctx, id, |job| {
                job.insert("next_run_at".into(), json!(following.to_rfc3339()));
                job.remove("quota_hold_until");
                job.remove("quota_hold_cron_expr");
                job.remove("unreachable_retry");
            })?;
            out.push(format!(
                "{id}: next_run_at {occurrence} does not match its cron expression; re-anchored to {} without firing",
                following.to_rfc3339()
            ));
            return Ok((out, false, 0));
        }
    }

    let now_local = ctx.now_local();
    let lateness = now_local.signed_duration_since(next).num_seconds();
    let profile_catch_up = ctx.model_config.cron_catch_up_missed.unwrap_or(true);
    let catch_up = catches_up(&spec, profile_catch_up);
    let (plan, grace) = match spec.kind {
        Kind::Once => (
            plan_due(
                now_local,
                DueInput {
                    schedule: Schedule::Once,
                    next_run: next.fixed_offset(),
                    eligible: true,
                    manual: false,
                    catch_up,
                    grace_override_seconds: None,
                    oneshot_grace_extended: false,
                },
            ),
            120,
        ),
        Kind::Interval(minutes) => (
            plan_due(
                now_local,
                DueInput {
                    schedule: Schedule::Interval { minutes },
                    next_run: next.fixed_offset(),
                    eligible: true,
                    manual: false,
                    catch_up,
                    grace_override_seconds: spec.grace_override,
                    oneshot_grace_extended: false,
                },
            ),
            spec.grace_override.map_or_else(
                || interval_grace_seconds(minutes),
                |grace| grace.max(120) as i64,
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
                        catch_up,
                        effective_grace_seconds: grace,
                    },
                ),
                grace as i64,
            )
        }
    };
    let mut missed_events = 0_i64;
    let provisional = match plan {
        DuePlan::Ineligible | DuePlan::Future => return Ok((out, false, 0)),
        DuePlan::NeedsRecovery => bail!("schedule advancement failed; needs recovery"),
        DuePlan::Missed { provisional_next } => {
            let (count, capped) = count_missed_slots(ctx, &spec, next, ctx.now);
            if let Some(following) = provisional_next {
                let detail = format!("skipped, catch-up off; next run {}", following.to_rfc3339());
                record_missed_lines(ctx, id, count.max(1), &occurrence, &detail, capped)?;
                missed_events = count.max(1);
                update(ctx, id, |job| {
                    job.insert("next_run_at".into(), json!(following.to_rfc3339()));
                })?;
                out.push(format!(
                    "{id}: missed {occurrence} (late {lateness}s, grace {grace}s); catch-up off, skipped {} occurrence(s) to {}",
                    count.max(1),
                    following.to_rfc3339()
                ));
            } else {
                let at = now_local.to_rfc3339();
                record_missed_lines(
                    ctx,
                    id,
                    1,
                    &occurrence,
                    "one-shot past its grace window; catch-up off",
                    false,
                )?;
                missed_events = 1;
                update(ctx, id, |job| {
                    complete(job);
                    job.insert("last_run_at".into(), Value::Null);
                    job.insert("last_status".into(), json!("missed"));
                    job.insert("last_error".into(), json!(format!("missed {occurrence}")));
                    job.insert("updated_at".into(), json!(at));
                })?;
                out.push(format!(
                    "{id}: one-shot {occurrence} missed (late {lateness}s); retired without running"
                ));
            }
            return Ok((out, false, missed_events));
        }
        DuePlan::Due { provisional_next } => provisional_next,
    };

    if recurring && lateness > grace {
        let (count, capped) = count_missed_slots(ctx, &spec, next, ctx.now);
        if count > 1 {
            record_missed_lines(
                ctx,
                id,
                count - 1,
                &occurrence,
                "collapsed into one catch-up run",
                capped,
            )?;
            missed_events = count - 1;
        }
    }

    // Build tools/model before claiming so configuration errors leave nothing to recover.
    let mut tools = if spec.no_agent {
        Tools::new(false, &[], None, &ctx.root).in_cron()
    } else {
        build_tools(ctx, &spec).await?
    };
    let mut model = if spec.no_agent {
        None
    } else {
        Some(cron_run::build_model(
            &ctx.root,
            &ctx.model_config,
            &mut tools,
            ctx.config.fixture.as_deref(),
        )?)
    };

    let Some(claim) = ctx
        .claims
        .try_claim_at(id, &occurrence, ctx.now.timestamp())
        .await
        .map_err(cron_run::adapter)?
    else {
        out.push(format!("{id}: skipped: could not claim {occurrence}"));
        return Ok((out, false, 0));
    };

    let ladder_rung = retry_exception(&object, &occurrence);
    if recurring {
        let advance = provisional
            .or_else(|| next_recurring(ctx, &spec, ctx.now))
            .map(|value| value.to_rfc3339());
        let stamp = json!({
            "scheduled_at": occurrence,
            "dispatched_at": now_local.to_rfc3339(),
            "lateness_seconds": lateness.max(0),
            "kind": dispatch_lateness(lateness.max(0) as f64, grace),
        });
        let result = update(ctx, id, |job| {
            if let Some(advance) = advance {
                job.insert("next_run_at".into(), json!(advance));
            }
            job.insert("last_dispatch".into(), stamp);
        });
        if let Err(error) = result {
            ctx.claims
                .release(&claim)
                .await
                .map_err(cron_run::adapter)?;
            return Err(error.context("could not persist advancement; claim released"));
        }
    }

    let pid = i64::from(std::process::id());
    let execution = ctx
        .executions
        .create(
            id,
            "scheduler",
            Some(&occurrence),
            process_id(),
            pid,
            process_start_time(pid),
            &ctx.now.to_rfc3339_opts(SecondsFormat::Micros, true),
        )
        .map_err(cron_run::adapter)?;
    ctx.executions
        .mark_running(
            &execution.id,
            process_id(),
            pid,
            &ctx.now.to_rfc3339_opts(SecondsFormat::Micros, true),
        )
        .map_err(cron_run::adapter)?;

    let cancel = CancellationToken::new();
    let watcher = spawn_claim_watcher(
        ctx.claims.clone(),
        claim.clone(),
        shutdown.clone(),
        cancel.clone(),
    );

    let verdict = execute_job(
        ctx, id, &spec, &claim, &mut model, &tools, &cancel, shutdown,
    )
    .await;

    watcher.abort();

    // Fence the occurrence (or recognize an operator/shutdown cancellation).
    let claim_outcome = match &verdict {
        Verdict::Success { .. } => CronOutcome::Succeeded,
        Verdict::Failed { .. } => CronOutcome::Failed,
        Verdict::Cancelled => CronOutcome::Cancelled,
    };
    let won = ctx
        .claims
        .finish(&claim, claim_outcome)
        .await
        .map_err(cron_run::adapter)?;
    let verdict = if !won
        && ctx
            .claims
            .outcome(id, &occurrence)
            .await
            .map_err(cron_run::adapter)?
            == Some(CronOutcome::Cancelled)
    {
        Verdict::Cancelled
    } else {
        verdict
    };

    let failure_policy = match &verdict {
        Verdict::Failed { error, .. } => classify_failure(error),
        _ => FailurePolicy::None,
    };
    let mut withheld = false;
    match &verdict {
        Verdict::Failed { error, .. } => {
            let (repeat_withheld, _) = cron_incidents_cmd::record_failure(&ctx.root, id, error);
            withheld = repeat_withheld;
        }
        Verdict::Success { .. } => cron_incidents_cmd::record_recovery(&ctx.root, id),
        Verdict::Cancelled => {}
    }

    let (content, failed, silent) = match &verdict {
        Verdict::Success { response, silent } => (response.clone(), false, *silent),
        Verdict::Failed { error, alert } => {
            let name = object.get("name").and_then(Value::as_str).unwrap_or(id);
            let body = alert.clone().unwrap_or_else(|| {
                format!(
                    "\u{26a0} Cron job '{name}' failed\n\n{error}\n\nTime: {}",
                    ctx.now_local().to_rfc3339()
                )
            });
            let body = match failure_policy {
                FailurePolicy::QuotaHold { seconds } => {
                    format!("{body}{}", quota_hold_notice(seconds))
                }
                _ => body,
            };
            (body, true, false)
        }
        Verdict::Cancelled => (String::new(), false, true),
    };

    let disposition = if verdict.cancelled() {
        Disposition::Suppressed
    } else {
        deliver_content(
            ctx,
            id,
            &execution.id,
            &spec,
            &content,
            failed,
            silent || withheld,
            withheld,
        )
    };

    record_run(
        ctx,
        id,
        &spec,
        &verdict,
        &disposition,
        &failure_policy,
        ladder_rung,
        silent,
    )?;

    let success = verdict.success();
    let error_detail = match &verdict {
        Verdict::Failed { error, .. } => Some(error.as_str()),
        Verdict::Cancelled => Some("cancelled"),
        Verdict::Success { .. } => None,
    };
    let delivery_outcome = if verdict.cancelled() {
        None
    } else {
        Some(disposition.as_str())
    };
    let _ = ctx.executions.finish(
        &execution.id,
        process_id(),
        pid,
        success,
        error_detail,
        verdict.cancelled(),
        delivery_outcome,
        &ctx.now.to_rfc3339_opts(SecondsFormat::Micros, true),
    );

    out.push(match &verdict {
        Verdict::Success { .. } => {
            if let Some(error) = disposition.error() {
                format!("{id}: ran {occurrence}: succeeded (delivery failed: {error})")
            } else {
                format!(
                    "{id}: ran {occurrence}: succeeded ({})",
                    disposition.as_str()
                )
            }
        }
        Verdict::Failed { error, .. } => {
            format!("{id}: ran {occurrence}: failed: {error}")
        }
        Verdict::Cancelled => format!("{id}: ran {occurrence}: cancelled"),
    });
    if matches!(verdict, Verdict::Success { .. })
        && !content.trim().is_empty()
        && !is_silence_response(&content)
    {
        out.push(format!("{id}: response: {content}"));
    }
    Ok((out, true, missed_events))
}

fn spawn_claim_watcher(
    claims: SqliteCronClaims,
    claim: hermes_sqlite::CronClaim,
    shutdown: CancellationToken,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => {
                    let _ = claims.cancel(&claim.job_id, Some("scheduler shutdown")).await;
                    cancel.cancel();
                    return;
                }
                () = tokio::time::sleep(Duration::from_millis(100)) => {
                    match claims.get(&claim.job_id).await {
                        Ok(Some(current)) if current.token == claim.token => {}
                        _ => {
                            cancel.cancel();
                            return;
                        }
                    }
                }
            }
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn execute_job(
    ctx: &Ctx,
    id: &str,
    spec: &Spec,
    claim: &hermes_sqlite::CronClaim,
    model: &mut Option<ChatModel>,
    tools: &Tools,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Verdict {
    if spec.no_agent {
        let Some(script) = spec.script.as_deref() else {
            return Verdict::Failed {
                error: "no_agent=True requires a script".to_owned(),
                alert: None,
            };
        };
        let (ok, output) = cron_script::run_script(
            &ctx.root,
            script,
            spec.workdir.as_deref(),
            spec.interpreter.as_deref(),
            ctx.config.script_timeout,
            cancel,
        )
        .await;
        if (cancel.is_cancelled() || shutdown.is_cancelled()) && !ok && output.contains("cancelled")
        {
            return Verdict::Cancelled;
        }
        if !ok {
            let name = id;
            let alert = format!(
                "\u{26a0} Cron watchdog '{name}' script failed\n\n{output}\n\nTime: {}",
                ctx.now_local().to_rfc3339()
            );
            return Verdict::Failed {
                error: output,
                alert: Some(alert),
            };
        }
        if !cron_script::parse_wake_gate(&output) || output.trim().is_empty() {
            return Verdict::Success {
                response: String::new(),
                silent: true,
            };
        }
        return Verdict::Success {
            response: output,
            silent: false,
        };
    }

    let mut script_result = None;
    if let Some(script) = spec.script.as_deref() {
        let (ok, output) = cron_script::run_script(
            &ctx.root,
            script,
            spec.workdir.as_deref(),
            spec.interpreter.as_deref(),
            ctx.config.script_timeout,
            cancel,
        )
        .await;
        if (cancel.is_cancelled() || shutdown.is_cancelled())
            && (output.contains("cancelled") || cancel.is_cancelled())
        {
            return Verdict::Cancelled;
        }
        if ok && !cron_script::parse_wake_gate(&output) {
            return Verdict::Success {
                response: String::new(),
                silent: true,
            };
        }
        if ok && output.trim().is_empty() {
            return Verdict::Success {
                response: String::new(),
                silent: true,
            };
        }
        script_result = Some((ok, output));
    }

    let prompt = match build_prompt(ctx, id, spec, script_result) {
        PromptPlan::Run(prompt) => prompt,
        PromptPlan::Silent => {
            return Verdict::Success {
                response: String::new(),
                silent: true,
            };
        }
        PromptPlan::Blocked(error) => {
            return Verdict::Failed {
                error: format!("Blocked by cron prompt scanner: {error}"),
                alert: None,
            };
        }
    };
    let Some(model) = model.as_mut() else {
        return Verdict::Failed {
            error: "model was not built for agent job".to_owned(),
            alert: None,
        };
    };
    let executed = cron_run::execute_claimed_prepared(
        ctx.root.clone(),
        &ctx.claims,
        claim,
        model,
        tools,
        &ctx.model_config,
        prompt,
    )
    .await;
    match executed {
        Ok(Ok(response)) => {
            if let Some(error) = agent_failure_marker(&response) {
                return Verdict::Failed {
                    error: error.clone(),
                    alert: Some(format!("\u{26a0} Cron job '{id}' failed\n\n{error}")),
                };
            }
            if response.trim().is_empty() {
                return Verdict::Failed {
                    error: "Agent completed but produced empty response (model error, timeout, or misconfiguration)".to_owned(),
                    alert: None,
                };
            }
            if is_silence_response(&response) {
                Verdict::Success {
                    response: response.clone(),
                    silent: true,
                }
            } else {
                Verdict::Success {
                    response,
                    silent: false,
                }
            }
        }
        Ok(Err(error)) if error.downcast_ref::<Cancelled>().is_some() => Verdict::Cancelled,
        Ok(Err(error)) => Verdict::Failed {
            error: format!("{error:#}"),
            alert: None,
        },
        Err(error) => {
            if error.downcast_ref::<Cancelled>().is_some() {
                Verdict::Cancelled
            } else {
                Verdict::Failed {
                    error: format!("{error:#}"),
                    alert: None,
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn record_run(
    ctx: &Ctx,
    id: &str,
    spec: &Spec,
    verdict: &Verdict,
    disposition: &Disposition,
    failure_policy: &FailurePolicy,
    ladder_rung: bool,
    silent: bool,
) -> Result<()> {
    let recurring = spec.kind != Kind::Once;
    let finished = ctx.now_local().to_rfc3339();
    let fresh_next = next_recurring(ctx, spec, ctx.now);
    let failure_error = match verdict {
        Verdict::Failed { error, .. } => Some(error.clone()),
        _ => None,
    };
    let delivery_error = disposition.error().map(sanitize_error);
    let success = verdict.success();
    let enabled_before = true;
    update(ctx, id, |job| {
        job.insert("last_run_at".into(), json!(finished));
        job.insert("last_run_silent".into(), json!(silent && success));
        job.remove("manual_run_at");
        job.remove("manual_run_prompt");
        job.remove("last_delivery_unverified");
        job.insert("last_delivery_error".into(), json!(delivery_error));
        job.remove("fire_claim");
        job.remove("pending_slot");
        job.remove("run_claim");
        match verdict {
            Verdict::Success { .. } => {
                let status = if delivery_error.is_some() {
                    "delivery_failed"
                } else {
                    "ok"
                };
                job.insert("last_status".into(), json!(status));
                job.insert("last_error".into(), Value::Null);
                job.insert("failure_streak".into(), json!(0));
                job.remove("preflight_alerted");
                job.remove("last_fire_error");
                job.remove("quota_hold_until");
                job.remove("quota_hold_cron_expr");
                job.remove("unreachable_retry");
            }
            Verdict::Cancelled => {
                job.insert("last_status".into(), json!("cancelled"));
                job.insert("last_error".into(), Value::Null);
                job.remove("unreachable_retry");
            }
            Verdict::Failed { error, .. } => {
                let streak = job
                    .get("failure_streak")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let detail = sanitize_error(error);
                job.insert("last_status".into(), json!("error"));
                job.insert("last_error".into(), json!(detail));
                job.insert("failure_streak".into(), json!(streak + 1));
                job.insert(
                    "last_failure".into(),
                    json!({"at": finished, "detail": detail}),
                );
            }
        }

        let mut done = !recurring;
        if !ladder_rung && let Some(repeat) = job.get_mut("repeat").and_then(Value::as_object_mut) {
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
            complete(job);
            return;
        }
        if let Some(next) = fresh_next {
            job.insert("next_run_at".into(), json!(next.to_rfc3339()));
            if job.get("state").and_then(Value::as_str) != Some("paused") {
                job.insert("state".into(), json!("scheduled"));
            }
        } else {
            job.insert("state".into(), json!("error"));
            job.insert(
                "last_error".into(),
                json!("Failed to compute next run for recurring schedule"),
            );
            return;
        }

        let paused = job.get("state").and_then(Value::as_str) == Some("paused");
        match failure_policy {
            FailurePolicy::QuotaHold { seconds } => {
                job.remove("unreachable_retry");
                let window_end = ctx.now
                    + ChronoDuration::try_seconds((seconds + 60.0).ceil() as i64)
                        .unwrap_or(ChronoDuration::hours(1));
                let natural = fresh_next.map(|value| value.with_timezone(&Utc));
                let blocked = natural.is_none_or(|natural| natural < window_end);
                if !paused && blocked {
                    let parked_local = match spec.kind {
                        Kind::Cron => spec
                            .expression
                            .as_ref()
                            .zip(spec.zone)
                            .and_then(|(expr, zone)| {
                                expr.next_after(ctx.local(window_end), zone).ok()
                            })
                            .map(|value| value.to_rfc3339()),
                        Kind::Interval(_) => Some(ctx.local(window_end).to_rfc3339()),
                        Kind::Once => None,
                    };
                    if let Some(parked) = parked_local {
                        let parked_utc = DateTime::parse_from_rfc3339(&parked)
                            .map(|value| value.with_timezone(&Utc).to_rfc3339())
                            .unwrap_or_else(|_| parked.clone());
                        job.insert("next_run_at".into(), json!(parked));
                        job.insert("quota_hold_until".into(), json!(parked_utc));
                        if spec.kind == Kind::Cron {
                            job.insert(
                                "quota_hold_cron_expr".into(),
                                json!(
                                    job.get("schedule")
                                        .and_then(|schedule| schedule.get("expr"))
                                        .cloned()
                                        .unwrap_or(Value::Null)
                                ),
                            );
                        } else {
                            job.remove("quota_hold_cron_expr");
                        }
                    }
                } else {
                    job.remove("quota_hold_until");
                    job.remove("quota_hold_cron_expr");
                }
            }
            FailurePolicy::Unreachable { cause } => {
                job.remove("quota_hold_until");
                job.remove("quota_hold_cron_expr");
                let delays = unreachable_delays(cause);
                let state = job.get("unreachable_retry").and_then(Value::as_object);
                let attempt = state
                    .and_then(|state| state.get("attempt"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let retry_enabled = ctx.model_config.cron_retry_unreachable.unwrap_or(true);
                if !paused && enabled_before && retry_enabled && attempt < delays.len() {
                    let retry_at = ctx.now
                        + ChronoDuration::try_seconds(delays[attempt])
                            .unwrap_or(ChronoDuration::minutes(5));
                    let natural = fresh_next.map(|value| value.with_timezone(&Utc));
                    if natural.is_none_or(|natural| natural > retry_at) {
                        let expr = job
                            .get("schedule")
                            .and_then(|schedule| schedule.get("expr"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        let retry_local = ctx.local(retry_at).to_rfc3339();
                        let retry_canonical = retry_at.with_timezone(&Utc).to_rfc3339();
                        job.insert("next_run_at".into(), json!(retry_local));
                        job.insert(
                            "unreachable_retry".into(),
                            json!({
                                "attempt": attempt + 1,
                                "at": retry_canonical,
                                "expr": expr,
                                "cause": cause,
                            }),
                        );
                    } else {
                        job.remove("unreachable_retry");
                    }
                } else {
                    job.remove("unreachable_retry");
                }
            }
            FailurePolicy::None => {
                job.remove("quota_hold_until");
                job.remove("quota_hold_cron_expr");
                job.remove("unreachable_retry");
            }
        }
    })?;
    let _ = failure_error;
    Ok(())
}

#[derive(Clone, Debug)]
pub struct DaemonOptions {
    pub interval: Duration,
    pub max_iterations: usize,
    pub fake_now: Option<DateTime<Utc>>,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(60),
            max_iterations: 1,
            fake_now: None,
        }
    }
}

struct DaemonLock(std::fs::File);

impl Drop for DaemonLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn acquire_daemon_lock(root: &Path) -> Result<DaemonLock> {
    let cron_dir = root.join("cron");
    fs::create_dir_all(&cron_dir)?;
    let path = cron_dir.join(".scheduler-daemon.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open scheduler daemon lock {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(DaemonLock(file)),
        Err(std::fs::TryLockError::WouldBlock) => {
            bail!("Another cron scheduler daemon is already running for this profile")
        }
        Err(std::fs::TryLockError::Error(error)) => Err(error).context("lock scheduler daemon"),
    }
}

fn spawn_shutdown_listener(shutdown: CancellationToken) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            if let Ok(mut terminate) = signal(SignalKind::terminate()) {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
                shutdown.cancel();
                return;
            }
        }
        let _ = tokio::signal::ctrl_c().await;
        shutdown.cancel();
    });
}

/// Run the bounded daemon loop. Explicit opt-in is enforced by the CLI (both activation flags
/// are required); this function additionally requires `max_iterations >= 1`, takes a per-profile
/// daemon lock, checks ESTOP on every pass, reacts to SIGINT/SIGTERM via the shutdown token, and
/// never activates implicitly.
pub async fn run_daemon(config: SchedulerConfig, options: DaemonOptions) -> Result<TickReport> {
    ensure!(
        options.max_iterations >= 1,
        "--max-iterations must be at least 1"
    );
    let _lock = acquire_daemon_lock(&config.root)?;
    let shutdown = CancellationToken::new();
    spawn_shutdown_listener(shutdown.clone());
    let mut report = TickReport::default();
    let mut fake_clock = options.fake_now;
    for iteration in 0..options.max_iterations {
        if shutdown.is_cancelled() {
            break;
        }
        let now = match fake_clock {
            Some(now) => now,
            None => Utc::now(),
        };
        let pass = tick(&config, now, &shutdown).await?;
        for line in &pass.lines {
            println!("{line}");
        }
        report.lines.extend(pass.lines);
        report.ran += pass.ran;
        report.missed += pass.missed;
        if iteration + 1 >= options.max_iterations {
            break;
        }
        if let Some(now) = fake_clock {
            let step = match i64::try_from(options.interval.as_millis()) {
                Ok(ms) => ChronoDuration::milliseconds(ms),
                Err(_) => ChronoDuration::seconds(options.interval.as_secs() as i64),
            };
            fake_clock = Some(now + step);
        } else {
            tokio::select! {
                () = shutdown.cancelled() => break,
                () = tokio::time::sleep(options.interval) => {}
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_and_failure_markers_match_upstream_shapes() {
        assert!(is_silence_response("[SILENT]"));
        assert!(is_silence_response("no_reply\n"));
        assert!(is_silence_response("report\n\n[silent]"));
        assert!(!is_silence_response("here is [SILENT] mid-sentence"));
        assert_eq!(
            agent_failure_marker("[CRON_FAILURE]\nboom"),
            Some("boom".to_owned())
        );
        assert_eq!(agent_failure_marker("ok"), None);
    }

    #[test]
    fn failure_policy_classifies_quota_unreachable_and_storage_busy() {
        assert_eq!(
            classify_failure("Codex provider quota exhausted (429); retry after 120s."),
            FailurePolicy::QuotaHold { seconds: 120.0 }
        );
        assert_eq!(
            classify_failure("HTTP 429: retry after 60s"),
            FailurePolicy::None,
            "quota hold requires quota/rate context, not arbitrary retry text"
        );
        assert_eq!(
            classify_failure("ConnectError: nodename nor servname provided"),
            FailurePolicy::Unreachable {
                cause: "model_unreachable"
            }
        );
        assert_eq!(
            classify_failure("OperationalError: database is locked"),
            FailurePolicy::Unreachable {
                cause: "storage_busy"
            }
        );
        assert_eq!(classify_failure("model said no"), FailurePolicy::None);
    }

    #[test]
    fn delivery_targets_split_local_origin_and_platform() {
        assert!(matches!(
            resolve_delivery("local", &None),
            DeliveryMode::Suppressed
        ));
        assert!(matches!(
            resolve_delivery("origin", &None),
            DeliveryMode::NotConfigured
        ));
        let origin = Some(SessionSource::new(PlatformId::new("telegram"), "42"));
        match resolve_delivery("origin, slack:#ops:7", &origin) {
            DeliveryMode::Targets(targets) => {
                assert_eq!(targets.len(), 2);
                assert_eq!(targets[0].platform.as_str(), "telegram");
                assert_eq!(targets[0].chat_id.as_deref(), Some("42"));
                assert_eq!(targets[1].platform.as_str(), "slack");
                assert_eq!(targets[1].thread_id.as_deref(), Some("7"));
            }
            _ => panic!("expected targets"),
        }
    }

    #[tokio::test]
    async fn fake_platform_delivery_retries_with_ledger_backoff_and_settles() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::write(root.join("config.yaml"), "timezone: UTC\n").unwrap();
        let fixture = root.join("fixture.json");
        std::fs::write(&fixture, r#"[{"reply":{"type":"text","chunks":["done"]}}]"#).unwrap();
        std::fs::write(
            root.join("cron/jobs.json"),
            json!({"jobs": [{
                "id":"j","prompt":"hi","enabled":true,"state":"scheduled","deliver":"telegram:42",
                "schedule":{"kind":"interval","minutes":60},
                "next_run_at":"2030-01-01T10:00:00+00:00"
            }]})
            .to_string(),
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let sender_calls = calls.clone();
        let config = SchedulerConfig::new(root.clone())
            .with_fixture(Some(fixture))
            .with_sender(move |target, content| {
                let attempt = sender_calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(target.to_target_string(), "telegram:42");
                assert_eq!(content, "done");
                if attempt == 0 {
                    DeliveryResult {
                        target: target.to_target_string(),
                        success: false,
                        message_id: None,
                        error: Some("temporary network error".into()),
                    }
                } else {
                    DeliveryResult {
                        target: target.to_target_string(),
                        success: true,
                        message_id: Some("m1".into()),
                        error: None,
                    }
                }
            });
        let shutdown = CancellationToken::new();
        let now = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let first = tick(&config, now, &shutdown).await.unwrap();
        assert!(
            first
                .lines
                .iter()
                .any(|line| line.contains("succeeded (delivery failed")),
            "{:?}",
            first.lines
        );
        let stored: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        assert_eq!(stored["jobs"][0]["last_status"], "delivery_failed");
        assert!(
            stored["jobs"][0]["last_delivery_error"]
                .as_str()
                .unwrap()
                .contains("network")
        );
        let executions = CronExecutions::open(root.clone()).unwrap();
        let execution = executions.latest("j").unwrap().unwrap();
        assert_eq!(execution.status, "completed");
        assert_eq!(execution.delivery_outcome.as_deref(), Some("failed"));
        let ledger = SqliteDeliveryLedger::open(root.clone());
        let row = ledger
            .get(&format!("cron:{}:0", execution.id))
            .unwrap()
            .unwrap();
        assert_eq!(row.job_id.as_deref(), Some("j"));
        assert_eq!(row.content.as_deref(), Some("done"));
        assert_eq!(row.state, hermes_sqlite::DeliveryState::Failed);
        assert_eq!(row.attempts, 1);
        assert_eq!(row.next_attempt_at, Some(now.timestamp() as f64 + 120.0));

        // Before backoff: no retry attempt. After backoff: the fake platform receives it.
        let second = tick(&config, now + ChronoDuration::seconds(121), &shutdown)
            .await
            .unwrap();
        assert!(
            second
                .lines
                .iter()
                .any(|line| line.contains("delivery retry") && line.contains("delivered")),
            "{:?}",
            second.lines
        );
        let row = ledger
            .get(&format!("cron:{}:0", execution.id))
            .unwrap()
            .unwrap();
        assert_eq!(row.state, hermes_sqlite::DeliveryState::Delivered);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
