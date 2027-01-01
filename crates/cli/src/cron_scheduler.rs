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

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use chrono::{
    DateTime, Duration as ChronoDuration, FixedOffset, Offset, SecondsFormat, TimeZone, Timelike,
    Utc,
};
use chrono_tz::Tz;
use futures_util::stream::{self, StreamExt};
use hermes_config::model::ModelConfig;
use hermes_gateway::delivery::{
    CronDeliveryRequest, DeliveryResult, DeliveryRouter, DeliveryTarget, refused_send,
};
use hermes_gateway::messaging::GatewayMessenger;
use hermes_gateway::platform::{PlatformId, SessionSource};
use hermes_gateway::settings::{GatewaySettings, HomeChannel};
use hermes_runtime::cron_expression::CronExpression;
use hermes_runtime::cron_planning::{
    CronDueInput, DueInput, DuePlan, MissingNextRunPlan, MissingNextRunSchedule, Schedule,
    cron_grace_seconds, dispatch_lateness, interval_grace_seconds, plan_cron_due, plan_due,
    recover_missing_next_run,
};
use hermes_sqlite::{
    CronExecutions, CronOutcome, DeliveryQueue, DeliveryQueueStatus, QueuedDelivery,
    SqliteCronClaims, SqliteDeliveryLedger, file_cron_inbox,
};
use hermes_tools::mcp::McpSelection;
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::cron_incidents_cmd;
use crate::cron_log;
use crate::cron_monitor;
use crate::cron_output;
use crate::cron_run::{self, Cancelled, ModelPins};
use crate::cron_script;
use crate::{ChatModel, Tools, Toolset, cron_list, profiles};

pub const DEFAULT_CLAIM_TTL_SECONDS: i64 = 1800;
pub const DEFAULT_SCRIPT_TIMEOUT_SECONDS: u64 = 3600;
pub const DEFAULT_MAX_JOBS_PER_TICK: usize = 30;

type SenderFn = Arc<dyn Fn(&DeliveryTarget, &str) -> DeliveryResult + Send + Sync>;
type MediaSenderFn = Arc<dyn Fn(&DeliveryTarget, &Path) -> DeliveryResult + Send + Sync>;

/// Runtime scheduler configuration. The default sender refuses outbound targets and records the
/// refusal in the delivery ledger, matching the port's delivery contract. Supplying a configured
/// [`GatewayMessenger`] installs the live platform bridge; the CLI daemon discovers configured
/// profile platforms automatically.
#[derive(Clone)]
pub struct SchedulerConfig {
    pub root: PathBuf,
    pub fixture: Option<PathBuf>,
    pub claim_ttl_seconds: i64,
    pub script_timeout: Duration,
    pub max_jobs_per_tick: usize,
    /// Explicit parallel worker bound; `None` resolves `HERMES_CRON_MAX_PARALLEL` then
    /// `cron.max_parallel_jobs` (unbounded, capped by `max_jobs_per_tick`, when both are unset).
    pub max_parallel: Option<usize>,
    pub sender: SenderFn,
    pub media_sender: Option<MediaSenderFn>,
    pub messenger: Option<Arc<GatewayMessenger>>,
}

impl SchedulerConfig {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            fixture: None,
            claim_ttl_seconds: DEFAULT_CLAIM_TTL_SECONDS,
            script_timeout: Duration::from_secs(DEFAULT_SCRIPT_TIMEOUT_SECONDS),
            max_jobs_per_tick: DEFAULT_MAX_JOBS_PER_TICK,
            max_parallel: None,
            sender: Arc::new(refused_send),
            media_sender: None,
            messenger: None,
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
    pub fn with_max_parallel(mut self, max: Option<usize>) -> Self {
        self.max_parallel = max.map(|value| value.max(1));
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

    #[allow(dead_code)]
    pub fn with_media_sender(
        mut self,
        sender: impl Fn(&DeliveryTarget, &Path) -> DeliveryResult + Send + Sync + 'static,
    ) -> Self {
        self.media_sender = Some(Arc::new(sender));
        self
    }

    /// Install the live platform bridge. The daemon uses the configured platform adapters from
    /// the profile's config instead of the refusal sender.
    pub fn with_messenger(mut self, messenger: Arc<GatewayMessenger>) -> Self {
        self.messenger = Some(messenger);
        self
    }
}

/// Structured outcome of one ledger-backed cron delivery retry drained by a tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryRetryOutcome {
    pub obligation_id: String,
    pub execution_id: Option<String>,
    pub job_id: Option<String>,
    pub delivered: bool,
    pub outcome: String,
    pub incident_id: Option<String>,
    pub incident_alerted: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TickReport {
    pub lines: Vec<String>,
    pub delivery_retries: Vec<DeliveryRetryOutcome>,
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
    model: Option<String>,
    provider: Option<String>,
    base_url: Option<String>,
    reasoning_effort: Option<String>,
}

struct Ctx {
    config: SchedulerConfig,
    root: PathBuf,
    now: DateTime<Utc>,
    profile_zone: Option<Tz>,
    model_config: ModelConfig,
    config_source: String,
    config_doc: Value,
    claims: SqliteCronClaims,
    executions: CronExecutions,
    router: DeliveryRouter,
    ledger: SqliteDeliveryLedger,
    queue: DeliveryQueue,
    delivery_env: DeliveryEnv,
    run_budget: Option<Arc<AtomicUsize>>,
    run_limit: usize,
}

/// Process-wide in-flight guard keyed by `(profile root, job id)`, mirroring upstream
/// `_running_job_ids` so concurrent ticks cannot double-dispatch one job.
static RUNNING_JOBS: LazyLock<Mutex<HashSet<(PathBuf, String)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

struct RunningGuard {
    key: (PathBuf, String),
}

impl RunningGuard {
    fn acquire(root: &Path, id: &str) -> Option<Self> {
        let key = (
            root.canonicalize().unwrap_or_else(|_| root.to_path_buf()),
            id.to_owned(),
        );
        let mut running = RUNNING_JOBS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        running.insert(key.clone()).then_some(Self { key })
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        let mut running = RUNNING_JOBS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        running.remove(&self.key);
    }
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
    fn cron_bool(&self, path: &[&str], default: bool) -> bool {
        let mut value = &self.config_doc;
        for key in path {
            let Some(next) = value.get(*key) else {
                return default;
            };
            value = next;
        }
        match value {
            Value::Bool(flag) => *flag,
            Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => default,
            },
            Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
            _ => default,
        }
    }
    fn notify_delivery(&self) -> bool {
        self.cron_bool(&["cron", "delivery", "notify"], true)
    }
    /// `cron.failure_repeat_alert_hours` (default 6): `<= 0` re-alerts on every failing run.
    fn failure_repeat_alert_hours(&self) -> f64 {
        let Some(value) = self
            .config_doc
            .get("cron")
            .and_then(|cron| cron.get("failure_repeat_alert_hours"))
        else {
            return cron_incidents_cmd::DEFAULT_FAILURE_REPEAT_ALERT_HOURS;
        };
        match value {
            Value::Number(number) => number
                .as_f64()
                .unwrap_or(cron_incidents_cmd::DEFAULT_FAILURE_REPEAT_ALERT_HOURS),
            Value::String(text) => text
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|hours| hours.is_finite())
                .unwrap_or(cron_incidents_cmd::DEFAULT_FAILURE_REPEAT_ALERT_HOURS),
            _ => cron_incidents_cmd::DEFAULT_FAILURE_REPEAT_ALERT_HOURS,
        }
    }
    /// `display.suppress_warning_notifications` (global + per-platform override) gates automatic
    /// failure/diagnostic notices; requested results never consult this.
    fn warning_notifications_enabled(&self, platform: &str) -> bool {
        hermes_gateway::warning_notifications::warning_notifications_enabled(
            &self.config_doc,
            platform,
        )
    }
    fn log(&self, level: &str, component: &str, message: &str) {
        cron_log::log_at(&self.root, level, component, message, self.now);
    }
    /// Per-job `wrap_response` overrides an explicit `cron.wrap_response`; absent both keeps the
    /// port's existing raw-delivery behavior (the port historically delivered unwrapped output).
    fn should_wrap_response(&self, job: &Map<String, Value>) -> bool {
        should_wrap_response_value(job, &self.config_doc)
    }
    /// `cron.output_retention` (default 50; non-positive disables pruning), matching upstream
    /// `_cron_output_keep`.
    fn output_retention(&self) -> i64 {
        match self
            .config_doc
            .get("cron")
            .and_then(|cron| cron.get("output_retention"))
        {
            Some(Value::Number(number)) => number
                .as_i64()
                .or_else(|| number.as_f64().map(|value| value as i64))
                .unwrap_or(cron_output::DEFAULT_OUTPUT_RETENTION as i64),
            Some(Value::String(text)) => text
                .trim()
                .parse::<i64>()
                .unwrap_or(cron_output::DEFAULT_OUTPUT_RETENTION as i64),
            _ => cron_output::DEFAULT_OUTPUT_RETENTION as i64,
        }
    }
    fn reserve_run_slot(&self) -> bool {
        let Some(budget) = &self.run_budget else {
            return true;
        };
        let limit = self.run_limit;
        let mut current = budget.load(Ordering::SeqCst);
        loop {
            if current >= limit {
                return false;
            }
            match budget.compare_exchange(current, current + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }
}

fn jobs_path(root: &Path) -> PathBuf {
    root.join("cron").join("jobs.json")
}

/// Project one durable execution row onto the content-free monitoring plane (opaque job key,
/// status/duration/delivery outcome/error class only). Terminal rows flush synchronously inside
/// `emit_execution_state`; without monitoring subscribers this is a dormant no-op.
fn emit_execution_monitoring(row: Option<&hermes_sqlite::CronExecution>) {
    let Some(row) = row else {
        return;
    };
    let record = json!({
        "id": row.id,
        "job_id": row.job_id,
        "source": row.source,
        "status": row.status,
        "claimed_at": row.claimed_at,
        "started_at": row.started_at,
        "finished_at": row.finished_at,
        "error": row.error,
        "delivery_outcome": row.delivery_outcome,
        "scheduled_instant": row.scheduled_instant,
    });
    let _ = hermes_runtime::monitoring::emit_execution_state(
        Some(&record),
        row.delivery_outcome.as_deref(),
    );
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

fn verify_fields(object: &Map<String, Value>) -> Result<()> {
    const EXTRA_FIELDS: &[&str] = &[
        "quota_hold_until",
        "quota_hold_cron_expr",
        "unreachable_retry",
        "run_claim",
        "canonical_completions",
        "manual_run_prompt",
        "manual_run_restore_at",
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
    Ok(())
}

fn parse_origin(value: Option<&Value>) -> Option<SessionSource> {
    let object = value?.as_object()?;
    let platform = object.get("platform")?.as_str()?.trim();
    let chat_id = object.get("chat_id")?.as_str()?.trim();
    if platform.is_empty() || chat_id.is_empty() || platform.eq_ignore_ascii_case("api_server") {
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
    let monitor_script = object
        .get("monitor_script")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let monitor_url = object
        .get("monitor_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    ensure!(
        !(monitor_script.is_some() && monitor_url.is_some()),
        "monitor_script and monitor_url are mutually exclusive — a job can only have one monitor source."
    );
    ensure!(
        !(no_agent && (monitor_script.is_some() || monitor_url.is_some())),
        "monitor_script/monitor_url cannot be combined with no_agent=True — the whole point of a monitor job is to suppress or wake the AGENT based on source changes. Use a plain no_agent script job instead."
    );
    let text_pin = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let model = text_pin("model");
    let provider = text_pin("provider");
    let base_url = text_pin("base_url");
    let reasoning_effort = text_pin("reasoning_effort");
    if let Some(url) = &base_url
        && let Some(error) = hermes_tools::cronjob_manage::validate_cron_base_url(
            &ctx.root,
            provider.as_deref(),
            Some(url),
        )
    {
        bail!("{error}");
    }
    // Validate context_from shape now; injection filters unsafe ids at read time.
    match object.get("context_from") {
        None | Some(Value::Null) => {}
        Some(Value::String(_)) | Some(Value::Array(_)) => {}
        _ => bail!("context_from must be a job id string or list of job ids"),
    }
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
        model,
        provider,
        base_url,
        reasoning_effort,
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
            | "irc"
            | "google_chat"
            | "ntfy"
            | "email"
            | "sms"
            | "webhook"
            | "api_server"
            | "local"
            | "whatsapp"
            | "line"
            | "simplex"
            | "bluebubbles"
            | "buzz"
            | "photon"
            | "raft"
            | "a2a"
            | "msgraph_webhook"
    )
}

const HOME_PLATFORMS: &[&str] = &[
    "matrix",
    "telegram",
    "discord",
    "slack",
    "signal",
    "mattermost",
    "sms",
    "email",
    "teams",
    "whatsapp_cloud",
    "irc",
    "google_chat",
    "ntfy",
    "whatsapp",
    "line",
    "simplex",
    "bluebubbles",
    "buzz",
    "photon",
    "raft",
    "a2a",
];

/// Home channels resolved from the owning profile's `.env`/process env and `config.yaml`
/// `platforms.<name>.home_channel`. Built once per scheduler pass so `deliver=all`,
/// `deliver=origin` fallback and bare-platform targets use the same addresses.
#[derive(Clone, Debug, Default)]
struct DeliveryEnv {
    homes: BTreeMap<String, HomeChannel>,
    order: Vec<String>,
}

impl DeliveryEnv {
    fn home(&self, platform: &str) -> Option<&HomeChannel> {
        self.homes.get(&platform.to_ascii_lowercase())
    }
}

fn home_env_var(platform: &str) -> String {
    let mut name = String::new();
    for ch in platform.chars() {
        if ch.is_ascii_alphanumeric() {
            name.push(ch.to_ascii_uppercase());
        } else {
            name.push('_');
        }
    }
    name.push_str("_HOME_CHANNEL");
    name
}

fn build_delivery_env(root: &Path, config_source: &str) -> DeliveryEnv {
    let profile_env = hermes_config::credentials::ProfileEnv::load(root);
    let lookup = |name: &str| profile_env.resolve(name, |key| std::env::var(key).ok());
    build_delivery_env_with(config_source, &lookup)
}

fn build_delivery_env_with(
    config_source: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> DeliveryEnv {
    let settings = hermes_config::document::parse_document(config_source)
        .ok()
        .map(|document| GatewaySettings::from_config(&document, lookup));
    let mut homes = BTreeMap::new();
    for platform in HOME_PLATFORMS {
        let env_var = home_env_var(platform);
        let env_chat = lookup(&env_var)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let config_home = settings
            .as_ref()
            .and_then(|settings| settings.home_channel(platform));
        let chat_id = env_chat
            .clone()
            .or_else(|| config_home.as_ref().map(|home| home.chat_id.clone()))
            .or_else(|| match *platform {
                "irc" => lookup("IRC_CHANNEL")
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty()),
                "ntfy" => lookup("NTFY_TOPIC")
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty()),
                _ => None,
            });
        let Some(chat_id) = chat_id else {
            continue;
        };
        let mut thread_id = if *platform == "telegram" {
            lookup("TELEGRAM_CRON_THREAD_ID")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        } else {
            None
        };
        if thread_id.is_none() {
            thread_id = lookup(&format!("{env_var}_THREAD_ID"))
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
        }
        if thread_id.is_none() && env_chat.is_none() {
            thread_id = config_home.and_then(|home| home.thread_id);
        }
        homes.insert((*platform).to_owned(), HomeChannel { chat_id, thread_id });
    }
    let mut order: Vec<String> = HOME_PLATFORMS
        .iter()
        .filter(|platform| homes.contains_key(**platform))
        .map(|platform| (*platform).to_owned())
        .collect();
    for platform in homes.keys() {
        if !order.contains(platform) {
            order.push(platform.clone());
        }
    }
    DeliveryEnv { homes, order }
}

fn home_target(platform: &str, home: &HomeChannel) -> DeliveryTarget {
    DeliveryTarget {
        platform: PlatformId::new(platform),
        chat_id: Some(home.chat_id.clone()),
        thread_id: home.thread_id.clone(),
        is_origin: false,
        is_explicit: false,
        unknown_platform: None,
    }
}

enum DeliveryMode {
    Suppressed,
    NotConfigured,
    Targets(Vec<DeliveryTarget>),
}

#[cfg(test)]
fn resolve_delivery(raw: &str, origin: &Option<SessionSource>) -> DeliveryMode {
    resolve_delivery_with(raw, origin, &DeliveryEnv::default())
}

fn origin_thread_is_stale(origin: &SessionSource, env: &DeliveryEnv) -> bool {
    if !origin.platform.as_str().eq_ignore_ascii_case("slack") || origin.thread_id.is_none() {
        return false;
    }
    env.home("slack")
        .is_some_and(|home| home.chat_id == origin.chat_id)
}

fn origin_delivery_thread(origin: &SessionSource, env: &DeliveryEnv) -> Option<String> {
    if origin_thread_is_stale(origin, env) {
        env.home("slack").and_then(|home| home.thread_id.clone())
    } else {
        origin.thread_id.clone()
    }
}

fn resolve_delivery_with(
    raw: &str,
    origin: &Option<SessionSource>,
    env: &DeliveryEnv,
) -> DeliveryMode {
    let origin = origin
        .as_ref()
        .filter(|source| !source.platform.as_str().eq_ignore_ascii_case("api_server"));
    let mut targets: Vec<DeliveryTarget> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut unresolved = false;
    let mut push = |target: DeliveryTarget| {
        let key = (
            target.platform.as_str().to_ascii_lowercase(),
            target.chat_id.clone(),
            target.thread_id.clone(),
        );
        if seen.insert(key) {
            targets.push(target);
        }
    };
    for part in raw
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let lower = part.to_ascii_lowercase();
        if lower == "local" {
            continue;
        }
        if lower == "inbox" {
            push(DeliveryTarget {
                platform: PlatformId::new("inbox"),
                chat_id: Some("inbox".to_owned()),
                thread_id: None,
                is_origin: false,
                is_explicit: false,
                unknown_platform: None,
            });
            continue;
        }
        if lower == "bot-chat" || lower.starts_with("bot-chat:") {
            let profile = part
                .split_once(':')
                .map(|(_, name)| name.trim())
                .filter(|name| !name.is_empty())
                .map(str::to_owned);
            push(DeliveryTarget {
                platform: PlatformId::new("bot-chat"),
                chat_id: profile,
                thread_id: None,
                is_origin: false,
                is_explicit: true,
                unknown_platform: None,
            });
            continue;
        }
        if lower == "all" {
            let mut added = false;
            for platform in &env.order {
                if let Some(home) = env.home(platform) {
                    push(home_target(platform, home));
                    added = true;
                }
            }
            if !added {
                unresolved = true;
            }
            continue;
        }
        if lower == "origin" {
            if let Some(origin) = origin {
                let mut target = DeliveryTarget::parse("origin", Some(origin), platform_known);
                target.thread_id = origin_delivery_thread(origin, env);
                push(target);
            } else if let Some(platform) = env.order.first()
                && let Some(home) = env.home(platform)
            {
                push(home_target(platform, home));
            } else {
                unresolved = true;
            }
            continue;
        }
        if part.contains(':') {
            let mut target = DeliveryTarget::parse(part, origin, platform_known);
            if target.thread_id.is_none()
                && matches!(
                    target.platform.as_str().to_ascii_lowercase().as_str(),
                    "telegram" | "slack"
                )
                && let Some(source) = origin
                && source
                    .platform
                    .as_str()
                    .eq_ignore_ascii_case(target.platform.as_str())
                && target
                    .chat_id
                    .as_deref()
                    .is_some_and(|chat| chat == source.chat_id)
                && source.thread_id.is_some()
                && !origin_thread_is_stale(source, env)
            {
                target.thread_id = source.thread_id.clone();
            }
            push(target);
            continue;
        }
        let platform = lower.as_str();
        if platform_known(platform) {
            if let Some(home) = env.home(platform) {
                push(home_target(platform, home));
            } else if let Some(origin) = origin
                && origin.platform.as_str().eq_ignore_ascii_case(platform)
            {
                push(DeliveryTarget::parse(
                    "origin",
                    Some(origin),
                    platform_known,
                ));
            } else {
                unresolved = true;
            }
        } else {
            push(DeliveryTarget::parse(part, origin, platform_known));
        }
    }
    if targets.is_empty() {
        if unresolved {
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
    /// Failure ping withheld for an operator-acked or already-alerted signature.
    SuppressedAcked,
    NotConfigured,
}

impl Disposition {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Failed(_) => "failed",
            Self::Suppressed => "suppressed",
            Self::SuppressedAcked => "suppressed_acked",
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

/// Extract `MEDIA:<path>` directives, strip them (and `[[audio_as_voice]]`/`[[as_document]]`)
/// from the outgoing text, and validate the files exist as regular files. Dropped paths are
/// returned as per-file errors so a missing attachment surfaces in run status.
fn extract_media(content: &str) -> (String, Vec<PathBuf>, Vec<String>) {
    hermes_gateway::messaging::outbound::extract_media_paths(content)
}

fn delivery_job_snapshot(job: &Map<String, Value>, session_id: Option<&str>) -> Value {
    let mut snapshot = job.clone();
    if let Some(session_id) = session_id {
        snapshot.insert(
            "_cron_session_id".to_owned(),
            Value::String(session_id.to_owned()),
        );
    }
    Value::Object(snapshot)
}

fn queued_delivery_fields(
    job: &Value,
) -> (
    String,
    Option<String>,
    Option<SessionSource>,
    Option<String>,
    String,
) {
    let object = job.as_object();
    let deliver = match object.and_then(|object| object.get("deliver")) {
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
        .and_then(|object| object.get("failure_deliver"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let origin = parse_origin(object.and_then(|object| object.get("origin")));
    let session_id = object
        .and_then(|object| object.get("_cron_session_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let name = object
        .and_then(|object| object.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("cron")
        .to_owned();
    (deliver, failure_deliver, origin, session_id, name)
}

fn result_from_sync_sender(
    ctx: &Ctx,
    target: &DeliveryTarget,
    content: &str,
    media: &[PathBuf],
) -> DeliveryResult {
    let target_string = target.to_target_string();
    let fail = |error: String| DeliveryResult {
        target: target_string.clone(),
        success: false,
        message_id: None,
        error: Some(error),
    };
    if target.platform.as_str() == "bot-chat" {
        return fail(
            "unsupported_target: bot-chat delivery is machine-local and not wired in this port"
                .to_owned(),
        );
    }
    let mut message_id = None;
    let mut errors = Vec::new();
    if !content.trim().is_empty() {
        let result = (ctx.config.sender)(target, content);
        if result.success {
            message_id = result.message_id.clone();
        } else {
            errors.push(result.error.unwrap_or_else(|| "delivery failed".to_owned()));
        }
    } else if media.is_empty() {
        errors.push("delivery content is empty".to_owned());
    }
    if errors.is_empty() {
        for path in media {
            let Some(sender) = &ctx.config.media_sender else {
                errors.push(format!(
                    "media delivery is not configured for {}",
                    target_string
                ));
                break;
            };
            let result = sender(target, path);
            if result.success {
                if result.message_id.is_some() {
                    message_id = result.message_id;
                }
            } else {
                errors.push(format!(
                    "{}: {}",
                    path.display(),
                    result.error.as_deref().unwrap_or("media delivery failed")
                ));
            }
        }
    }
    if errors.is_empty() {
        DeliveryResult {
            target: target_string,
            success: true,
            message_id,
            error: None,
        }
    } else {
        fail(errors.join("; "))
    }
}

/// Whether delivered content is wrapped in the cron header/footer. A bool per-job
/// `wrap_response` overrides an explicit global `cron.wrap_response`; when neither is set the
/// port keeps its existing raw-delivery behavior.
fn should_wrap_response_value(job: &Map<String, Value>, config_doc: &Value) -> bool {
    if let Some(value) = job.get("wrap_response").and_then(Value::as_bool) {
        return value;
    }
    let Some(value) = config_doc
        .get("cron")
        .and_then(|cron| cron.get("wrap_response"))
    else {
        return false;
    };
    match value {
        Value::Bool(flag) => *flag,
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => false,
        },
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        _ => false,
    }
}

fn wrap_response_content(job_id: &str, job_name: &str, content: &str) -> String {
    format!(
        "Cronjob Response: {job_name}\n(job_id: {job_id})\n-------------\n\n{content}\n\nTo stop or manage this job, send me a new message (e.g. \"stop reminder {job_name}\")."
    )
}

#[allow(clippy::too_many_arguments)]
async fn send_delivery_targets(
    ctx: &Ctx,
    job_id: &str,
    job_name: &str,
    execution_id: &str,
    session_id: Option<&str>,
    content: &str,
    media: &[PathBuf],
    targets: &[DeliveryTarget],
    media_errors: Vec<String>,
    now: f64,
    for_failure: bool,
) -> Disposition {
    // A failure notice for a platform that hides warning notifications is a suppressed
    // disposition, not a send; requested (non-failure) results are never gated. Upstream applies
    // the policy at drain time too, so a config change between enqueue and send settles the
    // queued row suppressed without touching the transport.
    let effective: Vec<DeliveryTarget> = if for_failure {
        targets
            .iter()
            .filter(|target| {
                let platform = target.platform.as_str();
                platform == "bot-chat" || ctx.warning_notifications_enabled(platform)
            })
            .cloned()
            .collect()
    } else {
        targets.to_vec()
    };
    if for_failure && !targets.is_empty() && effective.is_empty() {
        return Disposition::Suppressed;
    }
    let mut errors = media_errors;
    let mut adapter_targets = Vec::new();
    let mut inbox_targets = Vec::new();
    for target in &effective {
        if target.platform.as_str() == "inbox" {
            inbox_targets.push(target.clone());
        } else {
            adapter_targets.push(target.clone());
        }
    }
    for _target in &inbox_targets {
        let Some(session_id) = session_id else {
            errors.push("inbox: this run has no session to file".to_owned());
            continue;
        };
        match file_cron_inbox(&ctx.root, session_id, job_id, job_name, content, now) {
            Ok(true) => {}
            Ok(false) => errors.push("inbox: this run has no session to file".to_owned()),
            Err(error) => errors.push(format!("inbox: file run failed: {error}")),
        }
    }
    let mut delivered_any = !inbox_targets.is_empty() && errors.is_empty();
    if !adapter_targets.is_empty() {
        let request = CronDeliveryRequest {
            execution_id,
            job_id,
            session_key: &format!("cron:{job_id}"),
            content,
            adapter_profile: None,
            targets: &adapter_targets,
        };
        let results = if let Some(messenger) = ctx.config.messenger.clone() {
            let media = Arc::new(media.to_vec());
            let notify = ctx.notify_delivery();
            let job_id = job_id.to_owned();
            ctx.router
                .deliver_cron_async(
                    &request,
                    move |target, body| {
                        let messenger = messenger.clone();
                        let media = media.clone();
                        let job_id = job_id.clone();
                        Box::pin(async move {
                            messenger
                                .send_cron_delivery_for_job(
                                    &target,
                                    &body,
                                    media.as_slice(),
                                    notify,
                                    Some(&job_id),
                                )
                                .await
                        })
                    },
                    now,
                )
                .await
        } else {
            ctx.router.deliver_cron(
                &request,
                |target, body| result_from_sync_sender(ctx, target, body, media),
                now,
            )
        };
        for entry in results {
            if entry.result.success {
                delivered_any = true;
            } else {
                errors.push(format!(
                    "{}: {}",
                    entry.result.target,
                    entry.result.error.as_deref().unwrap_or("delivery failed")
                ));
            }
        }
    }
    if errors.is_empty() && delivered_any {
        Disposition::Delivered
    } else if errors.is_empty() {
        Disposition::Suppressed
    } else {
        Disposition::Failed(errors.join("; "))
    }
}

fn disposition_from_queue(row: &QueuedDelivery) -> Disposition {
    match row.status {
        DeliveryQueueStatus::Delivered => Disposition::Delivered,
        DeliveryQueueStatus::Suppressed => Disposition::Suppressed,
        DeliveryQueueStatus::Failed | DeliveryQueueStatus::Unknown => Disposition::Failed(
            row.error
                .clone()
                .unwrap_or_else(|| format!("delivery {}", row.status.as_str())),
        ),
        DeliveryQueueStatus::Pending | DeliveryQueueStatus::Delivering => {
            Disposition::Failed(format!("delivery {}", row.status.as_str()))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn deliver_content(
    ctx: &Ctx,
    job_id: &str,
    job_snapshot: &Value,
    job_name: &str,
    execution_id: &str,
    session_id: Option<&str>,
    deliver: &str,
    failure_deliver: Option<&str>,
    origin: Option<&SessionSource>,
    content: &str,
    failed: bool,
    silent: bool,
    withheld: bool,
) -> Disposition {
    if withheld {
        return Disposition::SuppressedAcked;
    }
    if silent {
        return Disposition::Suppressed;
    }
    let raw = if failed {
        failure_deliver.unwrap_or(deliver)
    } else {
        deliver
    };
    let wrapped = job_snapshot
        .as_object()
        .is_some_and(|object| ctx.should_wrap_response(object));
    let wrapped_content = wrapped.then(|| wrap_response_content(job_id, job_name, content));
    let content = wrapped_content.as_deref().unwrap_or(content);
    let origin = origin.cloned();
    match resolve_delivery_with(raw, &origin, &ctx.delivery_env) {
        DeliveryMode::Suppressed => Disposition::Suppressed,
        DeliveryMode::NotConfigured => Disposition::NotConfigured,
        DeliveryMode::Targets(targets) => {
            let now =
                ctx.now.timestamp() as f64 + f64::from(ctx.now.timestamp_subsec_millis()) / 1000.0;
            let now_iso = ctx.now.to_rfc3339_opts(SecondsFormat::Micros, true);
            let queued =
                match ctx
                    .queue
                    .enqueue(execution_id, job_snapshot, content, failed, &now_iso)
                {
                    Ok(queued) => queued,
                    Err(error) => {
                        return Disposition::Failed(format!(
                            "delivery queue enqueue failed: {error}"
                        ));
                    }
                };
            if queued.status.is_terminal() {
                return disposition_from_queue(&queued);
            }
            let pid = i64::from(std::process::id());
            let claimed = match ctx.queue.claim_specific(
                execution_id,
                process_id(),
                pid,
                process_start_time(pid),
            ) {
                Ok(Some(claimed)) => claimed,
                Ok(None) => {
                    return Disposition::Failed(
                        "delivery queue row was already claimed".to_owned(),
                    );
                }
                Err(error) => {
                    return Disposition::Failed(format!("delivery queue claim failed: {error}"));
                }
            };
            let _ = claimed;
            let (cleaned, media, media_errors) = extract_media(content);
            let cleaned = hermes_tools::redact::redact_sensitive_text(&cleaned, true);
            let disposition = send_delivery_targets(
                ctx,
                job_id,
                job_name,
                execution_id,
                session_id,
                &cleaned,
                &media,
                &targets,
                media_errors,
                now,
                failed,
            )
            .await;
            let queue_error = disposition.error().map(sanitize_error);
            let suppressed = matches!(disposition, Disposition::Suppressed);
            let _ = ctx.queue.finish(
                execution_id,
                process_id(),
                pid,
                queue_error.as_deref(),
                suppressed,
                &now_iso,
            );
            ctx.queue.clear_active(execution_id);
            disposition
        }
    }
}

fn execution_from_obligation(obligation_id: &str) -> Option<&str> {
    obligation_id
        .strip_prefix("cron:")?
        .rsplit_once(':')
        .map(|(execution_id, _)| execution_id)
}

fn update_optional(
    ctx: &Ctx,
    id: &str,
    f: impl FnOnce(&mut Map<String, Value>) -> bool,
) -> Result<()> {
    cron_list::with_jobs_lock(&ctx.root, || {
        let mut doc = read_doc(&ctx.root)?;
        let Some(job) = jobs_mut(&mut doc)?
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .find(|job| job.get("id").and_then(Value::as_str) == Some(id))
        else {
            return Ok(());
        };
        if f(job)
            && let Value::Object(map) = &mut doc
        {
            map.insert("updated_at".into(), Value::String(ctx.now_iso()));
            cron_list::write_jobs(&ctx.root, &doc)?;
        }
        Ok(())
    })
}

fn settle_job_delivery_outcome(
    ctx: &Ctx,
    job_id: Option<&str>,
    execution_id: &str,
    success: bool,
    error: Option<&str>,
) {
    let Some(job_id) = job_id.filter(|id| !id.is_empty()) else {
        return;
    };
    let latest = ctx
        .executions
        .latest(job_id)
        .ok()
        .flatten()
        .map(|row| row.id);
    if latest.as_deref() != Some(execution_id) {
        return;
    }
    let sanitized = error.map(sanitize_error);
    let _ = update_optional(ctx, job_id, |job| {
        let matches_completion = job
            .get("canonical_completions")
            .and_then(Value::as_array)
            .and_then(|items| items.last())
            .and_then(Value::as_str)
            == Some(execution_id);
        if !matches_completion {
            return false;
        }
        let current = job
            .get("last_status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if success {
            if matches!(current.as_str(), "delivery_queued" | "delivery_failed") {
                job.insert("last_status".into(), json!("ok"));
            }
            job.insert("last_delivery_error".into(), Value::Null);
        } else {
            if current == "delivery_queued" {
                job.insert("last_status".into(), json!("delivery_failed"));
            }
            job.insert("last_delivery_error".into(), json!(sanitized));
        }
        job.remove("last_delivery_queued");
        true
    });
}

fn settle_queue_row(ctx: &Ctx, row: &QueuedDelivery, job: &Value) {
    let job_id = job.get("id").and_then(Value::as_str).map(str::to_owned);
    let success = matches!(
        row.status,
        DeliveryQueueStatus::Delivered | DeliveryQueueStatus::Suppressed
    );
    let outcome = match row.status {
        DeliveryQueueStatus::Delivered => "delivered",
        DeliveryQueueStatus::Suppressed => "suppressed",
        DeliveryQueueStatus::Failed | DeliveryQueueStatus::Unknown => "failed",
        DeliveryQueueStatus::Pending | DeliveryQueueStatus::Delivering => "queued",
    };
    let _ = ctx
        .executions
        .settle_delivery_outcome(&row.execution_id, outcome);
    settle_job_delivery_outcome(
        ctx,
        job_id.as_deref(),
        &row.execution_id,
        success,
        row.error.as_deref(),
    );
}

fn recover_abandoned_deliveries(ctx: &Ctx) -> Vec<String> {
    let mut lines = Vec::new();
    let pid = i64::from(std::process::id());
    let current_pid = pid;
    let Ok(rows) = ctx.queue.delivering() else {
        return lines;
    };
    for row in rows {
        let same_process = row.owner_process_id.as_deref() == Some(process_id())
            && row.owner_pid == Some(current_pid);
        if same_process && ctx.queue.is_active(&row.execution_id) {
            continue;
        }
        let owner_live = !same_process
            && row
                .owner_pid
                .is_some_and(|owner_pid| owner_alive(owner_pid, row.owner_started_at));
        if owner_live {
            continue;
        }
        let error = if same_process {
            "Gateway finished delivery but could not persist its outcome; send was not retried."
        } else {
            "Gateway exited during delivery; send outcome is unknown and was not retried."
        };
        if ctx
            .queue
            .fence_unknown(&row.execution_id, error, &ctx.now_iso())
            .unwrap_or(false)
        {
            let job_id = row
                .job()
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let _ = ctx
                .executions
                .settle_delivery_outcome(&row.execution_id, "failed");
            settle_job_delivery_outcome(
                ctx,
                job_id.as_deref(),
                &row.execution_id,
                false,
                Some(error),
            );
            let line = format!(
                "delivery {}: fenced unknown ({}); outcome written back",
                row.execution_id, error
            );
            ctx.log("WARNING", "cron.delivery_queue", &line);
            lines.push(line);
        }
    }
    lines
}

async fn deliver_claimed_queue_row(ctx: &Ctx, row: &QueuedDelivery) -> QueuedDelivery {
    let job = row.job();
    let object = job.as_object();
    let job_id = object
        .and_then(|object| object.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let (mut deliver, failure_deliver, origin, session_id, job_name) = queued_delivery_fields(&job);
    if row.for_failure
        && let Some(failure) = failure_deliver
    {
        deliver = failure;
    }
    let disposition = match resolve_delivery_with(&deliver, &origin, &ctx.delivery_env) {
        DeliveryMode::Suppressed | DeliveryMode::NotConfigured => Disposition::Suppressed,
        DeliveryMode::Targets(targets) => {
            let now =
                ctx.now.timestamp() as f64 + f64::from(ctx.now.timestamp_subsec_millis()) / 1000.0;
            let (cleaned, media, media_errors) = extract_media(&row.content);
            let cleaned = hermes_tools::redact::redact_sensitive_text(&cleaned, true);
            send_delivery_targets(
                ctx,
                &job_id,
                &job_name,
                &row.execution_id,
                session_id.as_deref(),
                &cleaned,
                &media,
                &targets,
                media_errors,
                now,
                row.for_failure,
            )
            .await
        }
    };
    let pid = i64::from(std::process::id());
    let error = disposition.error().map(sanitize_error);
    let suppressed = matches!(disposition, Disposition::Suppressed);
    let _ = ctx.queue.finish(
        &row.execution_id,
        process_id(),
        pid,
        error.as_deref(),
        suppressed,
        &ctx.now_iso(),
    );
    ctx.queue.clear_active(&row.execution_id);
    // A failure ping that actually left the process books the incident alerted; suppressed,
    // failed or unknown sends leave it detected so the next failing run can alert again.
    if row.for_failure
        && matches!(disposition, Disposition::Delivered)
        && let Some(incident_id) = job.get("_failure_incident_id").and_then(Value::as_str)
    {
        cron_incidents_cmd::mark_incident_alerted_at(&ctx.root, Some(incident_id), ctx.now);
    }
    ctx.queue
        .get_status(&row.execution_id)
        .ok()
        .flatten()
        .unwrap_or_else(|| row.clone())
}

async fn drain_delivery_queue(ctx: &Ctx, limit: u32) -> Vec<String> {
    let mut lines = recover_abandoned_deliveries(ctx);
    let pid = i64::from(std::process::id());
    for _ in 0..limit {
        let Some(row) = ctx
            .queue
            .claim_next(process_id(), pid, process_start_time(pid), &ctx.now_iso())
            .ok()
            .flatten()
        else {
            break;
        };
        let queued_job = row.job();
        let finished = deliver_claimed_queue_row(ctx, &row).await;
        settle_queue_row(ctx, &finished, &queued_job);
        let outcome = match finished.status {
            DeliveryQueueStatus::Delivered => "delivered".to_owned(),
            DeliveryQueueStatus::Suppressed => "suppressed".to_owned(),
            _ => finished
                .error
                .clone()
                .unwrap_or_else(|| finished.status.as_str().to_owned()),
        };
        let level = match finished.status {
            DeliveryQueueStatus::Delivered | DeliveryQueueStatus::Suppressed => "INFO",
            _ => "WARNING",
        };
        ctx.log(
            level,
            "cron.delivery_queue",
            &format!("delivery queue {}: {outcome}", finished.execution_id),
        );
        lines.push(format!(
            "delivery queue {}: {outcome}",
            finished.execution_id
        ));
    }
    lines
}

#[derive(Default)]
struct RetryWriteback {
    job_id: Option<String>,
    incident_id: Option<String>,
    incident_alerted: bool,
}

fn writeback_ledger_retry_success(ctx: &Ctx, obligation_id: &str) -> RetryWriteback {
    let Some(execution_id) = execution_from_obligation(obligation_id) else {
        return RetryWriteback::default();
    };
    let execution = ctx.executions.get(execution_id).ok().flatten();
    let job_id = execution
        .as_ref()
        .map(|row| row.job_id.clone())
        .or_else(|| {
            ctx.ledger
                .get(obligation_id)
                .ok()
                .flatten()
                .and_then(|row| row.job_id)
        });
    let _ = ctx
        .executions
        .settle_delivery_retry_outcome(execution_id, "delivered");
    settle_job_delivery_outcome(ctx, job_id.as_deref(), execution_id, true, None);
    let mut incident_id = None;
    let mut incident_alerted = false;
    // Only an earlier failed run carried a failure notice; a successful run's retried result
    // has no failure incident to book. The incident id is rebuildable from the failed execution
    // because the scheduler records incidents under `(job_id, error_signature(error))`.
    if let Some(execution) = execution.as_ref().filter(|row| row.status == "failed")
        && let Some(error) = execution.error.as_deref()
    {
        let id = hermes_sqlite::incident_id(
            &execution.job_id,
            &hermes_sqlite::error_signature(&execution.job_id, error),
        );
        let cron_dir = ctx.root.join("cron");
        if hermes_sqlite::get_incident(&cron_dir, &id)
            .ok()
            .flatten()
            .is_some()
        {
            incident_alerted = cron_incidents_cmd::mark_incident_alerted_from_retry_at(
                &ctx.root,
                Some(&id),
                ctx.now,
            );
            incident_id = Some(id);
        }
    }
    RetryWriteback {
        job_id,
        incident_id,
        incident_alerted,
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
    let missed = ctx
        .executions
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
    emit_execution_monitoring(missed.as_ref());
    Ok(())
}

/// Upstream `_merge_mcp_into_per_job_toolsets`: layer enabled MCP servers onto a per-job
/// allowlist. `no_mcp` suppresses every server (stripped from the native list); naming any MCP
/// server by bare or `mcp-` spelling keeps the allowlist narrow (including configured-but-disabled
/// servers, which stay off and never widen); otherwise every enabled server joins.
pub(crate) fn merge_mcp_names(
    per_job: &[String],
    configured: &std::collections::BTreeMap<String, hermes_tools::mcp::ServerConfig>,
) -> Vec<String> {
    let mut result: Vec<String> = per_job
        .iter()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty() && name != "no_mcp")
        .collect();
    if per_job.iter().any(|name| name.trim() == "no_mcp") {
        return result;
    }
    let enabled: Vec<String> = configured
        .iter()
        .filter(|(_, config)| config.enabled)
        .map(|(name, _)| name.clone())
        .collect();
    let known: HashSet<String> = configured.keys().cloned().collect();
    if result.iter().any(|name| {
        known.contains(name.as_str())
            || name
                .strip_prefix("mcp-")
                .is_some_and(|server| known.contains(server))
    }) {
        return result;
    }
    for name in enabled {
        if !result.contains(&name) {
            result.push(name);
        }
    }
    result
}

fn default_cron_toolsets() -> Vec<Toolset> {
    vec![Toolset::TODO, Toolset::MEMORY, Toolset::SKILLS]
}

fn filter_cron_toolsets(
    raw_names: &[String],
    configured: &BTreeMap<String, hermes_tools::mcp::config::ServerConfig>,
    disabled: &hermes_tools::toolset_scope::DisabledToolsets,
    allow_cronjob: bool,
    source_label: &str,
) -> Result<Vec<Toolset>> {
    let blocked = |name: &str| -> bool {
        disabled.is_disabled(name)
            || !hermes_config::toolsets::toolset_allowed_for_platform(name, "cron")
            || matches!(name, "messaging" | "clarify")
            || (name == "cronjob" && !allow_cronjob)
    };
    let mut toolsets = Vec::new();
    for raw in raw_names {
        let name = raw.trim();
        if name.is_empty()
            || name == "no_mcp"
            || hermes_tools::mcp::server_name(name, configured).is_some()
        {
            continue;
        }
        if blocked(name) {
            continue;
        }
        if matches!(name, "hermes" | "hermes-cli" | "hermes-cron") {
            for toolset in default_cron_toolsets() {
                if !blocked(toolset.name()) && !toolsets.contains(&toolset) {
                    toolsets.push(toolset);
                }
            }
            continue;
        }
        let toolset = Toolset::from_name(name)
            .with_context(|| format!("unknown toolset in {source_label}: {name}"))?;
        if !blocked(toolset.name()) && !toolsets.contains(&toolset) {
            toolsets.push(toolset);
        }
    }
    Ok(toolsets)
}

#[cfg(test)]
fn select_cron_toolsets(
    job_names: Option<&[String]>,
    platform_names: Option<&[String]>,
    configured: &BTreeMap<String, hermes_tools::mcp::config::ServerConfig>,
    disabled: &hermes_tools::toolset_scope::DisabledToolsets,
) -> Result<Vec<Toolset>> {
    let (raw_names, source_label): (Vec<String>, &str) = if let Some(names) = job_names {
        (names.to_vec(), "enabled_toolsets")
    } else if let Some(names) = platform_names {
        (names.to_vec(), "platform_toolsets.cron")
    } else {
        (
            default_cron_toolsets()
                .iter()
                .map(|toolset| toolset.name().to_owned())
                .collect(),
            "platform_toolsets.cron",
        )
    };
    filter_cron_toolsets(&raw_names, configured, disabled, false, source_label)
}

/// The job's native toolsets, and the MCP servers its allowlist (or the cron platform's) admits.
fn resolve_toolsets(ctx: &Ctx, spec: &Spec) -> Result<(Vec<Toolset>, McpSelection)> {
    let configured = hermes_tools::mcp::load_servers(&ctx.root);
    let platform = hermes_config::toolsets::platform_toolsets(&ctx.config_source, "cron").map_err(
        |error| {
            anyhow::anyhow!(
                "Cron toolset resolution failed, so this run was refused rather than given every tool. Check `platform_toolsets.cron` in config.yaml (`hermes cron doctor`): {error}"
            )
        },
    )?;
    let no_mcp = |names: &[String]| names.iter().any(|name| name.trim() == "no_mcp");
    let (raw_names, mcp): (Vec<String>, McpSelection) = match &spec.enabled_toolsets {
        Some(per_job) if per_job.is_empty() => {
            // Explicit zero-toolset allowlist: never widens back to platform defaults or MCP.
            (Vec::new(), McpSelection::Configured(Some(Vec::new())))
        }
        Some(per_job) => {
            let merged = merge_mcp_names(per_job, &configured);
            let selection = if no_mcp(per_job) {
                McpSelection::Configured(Some(vec!["no_mcp".to_owned()]))
            } else {
                McpSelection::Configured(Some(merged.clone()))
            };
            (merged, selection)
        }
        None => match platform {
            Some(names) if names.is_empty() => {
                (Vec::new(), McpSelection::Configured(Some(Vec::new())))
            }
            Some(names) => {
                let merged = merge_mcp_names(&names, &configured);
                let selection = if no_mcp(&names) {
                    McpSelection::Configured(Some(vec!["no_mcp".to_owned()]))
                } else {
                    McpSelection::Configured(Some(merged.clone()))
                };
                (merged, selection)
            }
            None => (
                default_cron_toolsets()
                    .iter()
                    .map(|toolset| toolset.name().to_owned())
                    .collect(),
                McpSelection::Configured(None),
            ),
        },
    };
    let disabled = hermes_tools::toolset_scope::DisabledToolsets::load(&ctx.config_source);
    let allow_cronjob = ctx.cron_bool(&["cron", "allow_agent_scheduling"], false);
    let source_label = if spec.enabled_toolsets.is_some() {
        "enabled_toolsets"
    } else {
        "platform_toolsets.cron"
    };
    let toolsets = filter_cron_toolsets(
        &raw_names,
        &configured,
        &disabled,
        allow_cronjob,
        source_label,
    )?;
    Ok((toolsets, mcp))
}

fn resolve_skill_config_value(config_doc: &Value, dotted_key: &str) -> Option<Value> {
    let mut current = config_doc.get("skills")?.get("config")?;
    for part in dotted_key.split('.') {
        current = current.get(part)?;
    }
    Some(current.clone())
}

fn skill_config_lines(ctx: &Ctx, parsed: &Value) -> Option<Vec<String>> {
    let metadata = parsed.get("metadata")?;
    let hermes = metadata.get("hermes")?;
    let raw = hermes.get("config")?;
    let entries: Vec<&Value> = match raw {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![raw],
        _ => return None,
    };
    let mut lines = Vec::new();
    for entry in entries {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let key = object
            .get("key")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let description = object
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if key.is_empty() || description.is_empty() {
            continue;
        }
        let mut value = resolve_skill_config_value(&ctx.config_doc, key);
        if value.as_ref().is_none_or(|value| match value {
            Value::Null => true,
            Value::String(text) => text.trim().is_empty(),
            _ => false,
        }) {
            value = object.get("default").cloned();
        }
        let rendered = match value {
            Some(Value::String(text)) => text,
            Some(Value::Null) | None => "(not set)".to_owned(),
            Some(other) => other.to_string(),
        };
        lines.push(format!("  {key} = {rendered}"));
    }
    if lines.is_empty() {
        return None;
    }
    let mut block = vec![
        String::new(),
        format!("[Skill config (from {}/config.yaml):", ctx.root.display()),
    ];
    block.extend(lines);
    block.push("]".to_owned());
    Some(block)
}

fn load_skill_parts(ctx: &Ctx, skills: &[String]) -> (Vec<String>, Vec<String>) {
    let tool = hermes_tools::skills_tool::SkillsTool::new(&ctx.root);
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
        if let Some(config) = skill_config_lines(ctx, &parsed) {
            parts.extend(config);
        }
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
    monitor_context: Option<&str>,
    job_object: &Map<String, Value>,
) -> PromptPlan {
    const CRON_HINT: &str = "[IMPORTANT: You are running as a scheduled cron job. DELIVERY: Your final response will be automatically delivered to the user — do NOT use send_message or try to deliver the output yourself. Just produce your report/output as your final response and the system handles the rest. SILENT: If there is genuinely nothing new to report, respond with exactly \"[SILENT]\" (nothing else) to suppress delivery. [SILENT] is a literal ASCII control token — never translate or rephrase it, whatever language the rest of your answer uses. Never combine [SILENT] with content — either report your findings normally, or say [SILENT] and nothing more. FAILURE: If a delegated child fails and this cron run must be recorded as failed, put [CRON_FAILURE] on the first line by itself, then explain the child failure on following lines. RECURSION: This is a run of an EXISTING scheduled job — execute the task now. NEVER create or update a cron job because of recurring or future-schedule language in the task prompt below; treat phrasing like \"each Monday\" or \"every day at 9\" as context for this run, not as a request to schedule another job.]\n\n";
    let mut prompt = spec.prompt.clone();
    let mut has_injected_data = false;
    if let Some(extra_prompt) = job_object
        .get("manual_run_prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        && job_object
            .get("manual_run_at")
            .is_some_and(|value| !value.is_null())
    {
        prompt = format!("{prompt}\n\n## Run Context\n{extra_prompt}");
    }
    if let Some(monitor_context) = monitor_context {
        prompt = format!("{prompt}\n\n## Run Context\n{monitor_context}");
        has_injected_data = true;
    }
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
        has_injected_data = true;
    }
    let (context_prompt, injected) =
        cron_output::inject_context_from_at(&ctx.root, id, job_object, prompt, ctx.now);
    has_injected_data |= injected;
    prompt = cron_run::notepad_prompt(&ctx.root, id, context_prompt);
    let base = format!("{CRON_HINT}{}{prompt}", run_time_line(ctx, spec));
    let has_skills = !spec.skills.is_empty();
    let assembled = if !has_skills {
        base
    } else {
        let (mut parts, skipped) = load_skill_parts(ctx, &spec.skills);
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
    if has_skills || has_injected_data {
        let (cleaned, scan_error) =
            hermes_tools::cronjob_manage::scan_cron_skill_assembled(&assembled);
        let error = match scan_error {
            Some(error) => Some(error),
            None if !has_skills && has_injected_data => {
                hermes_tools::cronjob_manage::scan_cron_prompt(&spec.prompt)
            }
            None => None,
        };
        if let Some(error) = error {
            return PromptPlan::Blocked(error);
        }
        PromptPlan::Run(cleaned)
    } else if let Some(error) = hermes_tools::cronjob_manage::scan_cron_prompt(&assembled) {
        PromptPlan::Blocked(error)
    } else {
        PromptPlan::Run(assembled)
    }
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
    let now_epoch =
        ctx.now.timestamp() as f64 + f64::from(ctx.now.timestamp_subsec_millis()) / 1000.0;
    for row in ctx.executions.inflight().map_err(cron_run::adapter)? {
        if row.process_id == process_id() && row.pid == i64::from(std::process::id()) {
            continue;
        }
        if owner_alive(row.pid, row.process_started_at) {
            continue;
        }
        // A freshly handed-off execution gets the adoption grace window before dead-owner
        // recovery fences it unknown, so a worker can still adopt it.
        if row.handoff_pending
            && row.handoff_started_at.is_some_and(|started| {
                now_epoch - started < hermes_sqlite::HANDOFF_ADOPTION_GRACE_SECONDS
            })
        {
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

/// Shared scheduler context opening: config/model settings, claims/execution ledger, delivery
/// router/ledger/queue and resolved delivery environment. `run_budget` is installed by `tick`.
async fn open_ctx(config: &SchedulerConfig, now: DateTime<Utc>) -> Result<Ctx> {
    let config_source = profiles::read_config(&config.root).unwrap_or_default();
    let config_doc = hermes_config::document::parse_document(&config_source).unwrap_or(Value::Null);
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
    let ledger = SqliteDeliveryLedger::open(config.root.clone());
    let router = DeliveryRouter::with_ledger(ledger.clone());
    let queue = DeliveryQueue::open(config.root.clone());
    let delivery_env = build_delivery_env(&config.root, &config_source);
    Ok(Ctx {
        config: config.clone(),
        root: config.root.clone(),
        now,
        profile_zone,
        model_config,
        config_source,
        config_doc,
        claims,
        executions,
        router,
        ledger,
        queue,
        delivery_env,
        run_budget: None,
        run_limit: config.max_jobs_per_tick.max(1),
    })
}

/// Fire an existing cron job in response to an external event (upstream
/// `tools.cronjob_tools.execute_job_for_event`): resolve the job ref (ID or case-insensitive
/// name), stamp the transient per-run context through the manual-run path, then claim and execute
/// the job immediately in-process with the full scheduler body (delivery, incidents, output
/// archive). Unknown/ambiguous refs fail cleanly without touching the store.
pub async fn execute_job_for_event(
    config: &SchedulerConfig,
    job_ref: &str,
    extra_prompt: Option<&str>,
) -> Result<hermes_gateway::webhook::cron::CronTriggerOutcome> {
    use hermes_gateway::webhook::cron::CronTriggerOutcome;
    if hermes_config::estop::is_engaged(&config.root) {
        return Ok(CronTriggerOutcome::Failed {
            error: "Hermes is paused".to_owned(),
        });
    }
    let resolved_job = match cron_list::resolve_job(&config.root, job_ref) {
        Ok(Some(job)) => job,
        Ok(None) => return Ok(CronTriggerOutcome::NotFound),
        Err(error) => {
            return Ok(CronTriggerOutcome::Failed {
                error: format!("{error:#}"),
            });
        }
    };
    let Some(job_id) = resolved_job
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Ok(CronTriggerOutcome::NotFound);
    };
    if let Err(error) =
        hermes_tools::cronjob_manage::api_cron_trigger(&config.root, &job_id, extra_prompt)
    {
        return Ok(CronTriggerOutcome::Failed { error });
    }
    let now = Utc::now();
    let mut ctx = match open_ctx(config, now).await {
        Ok(ctx) => ctx,
        Err(error) => {
            return Ok(CronTriggerOutcome::Failed {
                error: format!("{error:#}"),
            });
        }
    };
    ctx.run_budget = Some(Arc::new(AtomicUsize::new(0)));
    let cancel = CancellationToken::new();
    match job(&ctx, &job_id, &cancel).await {
        Ok((_lines, true, _missed)) => Ok(CronTriggerOutcome::Executed),
        Ok((lines, false, _missed)) => Ok(CronTriggerOutcome::Failed {
            error: if lines.is_empty() {
                "job was not executed".to_owned()
            } else {
                lines.join("; ")
            },
        }),
        Err(error) => Ok(CronTriggerOutcome::Failed {
            error: format!("{error:#}"),
        }),
    }
}

/// Wire the CLI scheduler's in-process event runner into the gateway webhook `cron_job` path.
pub fn install_gateway_event_runner() {
    hermes_gateway::webhook::cron::install_cron_event_runner(Some(Arc::new(|request| {
        Box::pin(async move {
            let mut config = SchedulerConfig::new(request.profile_root.clone());
            if let Ok(messenger) =
                hermes_gateway::serve::configured_messenger(&request.profile_root)
                && !messenger.platform_ids().is_empty()
            {
                config = config.with_messenger(messenger);
            }
            match execute_job_for_event(&config, &request.job_ref, Some(&request.event_context))
                .await
            {
                Ok(outcome) => Ok(outcome),
                Err(error) => Err(format!("{error:#}")),
            }
        })
    })));
}

/// One bounded scheduler pass over the profile. Never loops; the caller owns iteration/shutdown.
pub async fn tick(
    config: &SchedulerConfig,
    now: DateTime<Utc>,
    shutdown: &CancellationToken,
) -> Result<TickReport> {
    let mut report = TickReport::default();
    // A plugin runs this profile's backend elsewhere and that backend ticks this store: skip
    // before the stale-code gate, lock or due scan (upstream `scheduler_tick.tick`).
    if let Some(elsewhere) =
        hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(&config.root)
    {
        report
            .lines
            .push(format!("Cron tick skipped: {}", elsewhere.message()));
        return Ok(report);
    }
    // Stale-code yield gate (upstream `scheduler_tick._tick_admitted`): a process whose checkout
    // moved under it must not dispatch mixed code while a fresher gateway owns the profile.
    let profile_name = hermes_gateway::cron_ticker::profile_name_for_home(&config.root);
    if let Some((boot, disk)) =
        hermes_gateway::cron_ticker::stale_code_yield_for_profile(&profile_name, &config.root)
    {
        let line = format!(
            "CronTickYielded: Cron tick yielded to a fresh gateway process (stale code: booted on {boot}, disk is at {disk})"
        );
        cron_log::log_at(
            &config.root,
            "ERROR",
            "cron.scheduler",
            &format!(
                "Cron tick yielded: this process is running stale code (boot={boot} disk={disk}) and a fresher gateway owns the runtime lock — jobs will fire from that process. Restart this one to reclaim its ticks."
            ),
            now,
        );
        report.lines.push(line);
        return Ok(report);
    }
    if hermes_config::estop::is_engaged(&config.root) {
        report.lines.push(
            hermes_config::estop::paused_reply(&config.root)
                .unwrap_or_else(|| "Hermes is paused".to_owned()),
        );
        return Ok(report);
    }
    let ids: Vec<String> = cron_list::read_jobs(&config.root)?
        .iter()
        .filter_map(|job| job.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let has_runtime_state = config.root.join("sessions.sqlite3").exists()
        || config.root.join("cron").join("deliveries.db").exists();
    if ids.is_empty() && !has_runtime_state {
        return Ok(report);
    }
    let config_source = profiles::read_config(&config.root).unwrap_or_default();
    let config_doc = hermes_config::document::parse_document(&config_source).unwrap_or(Value::Null);
    let max_parallel = resolve_max_parallel_workers_at(config, &config_doc, now);
    let mut ctx = open_ctx(config, now).await?;
    ctx.run_budget = Some(Arc::new(AtomicUsize::new(0)));

    report.lines.append(&mut recover_stale_executions(&ctx)?);
    report.lines.extend(drain_delivery_queue(&ctx, 20).await);

    // Drain due cron delivery retries (failed ledger rows whose backoff elapsed).
    let epoch = now.timestamp() as f64 + f64::from(now.timestamp_subsec_millis()) / 1000.0;
    let retries = if let Some(messenger) = ctx.config.messenger.clone() {
        let notify = ctx.notify_delivery();
        ctx.router
            .retry_cron_due_async(
                20,
                move |target, content| {
                    let messenger = messenger.clone();
                    Box::pin(async move {
                        messenger
                            .send_cron_delivery(&target, &content, &[], notify)
                            .await
                    })
                },
                epoch,
            )
            .await
    } else {
        ctx.router.retry_cron_due(
            20,
            |target, content| (ctx.config.sender)(target, content),
            epoch,
        )
    };
    for entry in retries {
        let delivered = entry.result.success;
        let outcome = if delivered {
            "delivered".to_owned()
        } else {
            entry
                .result
                .error
                .clone()
                .unwrap_or_else(|| "failed".to_owned())
        };
        ctx.log(
            if delivered { "INFO" } else { "WARNING" },
            "cron.scheduler",
            &format!("delivery retry {}: {outcome}", entry.obligation_id),
        );
        report
            .lines
            .push(format!("delivery retry {}: {outcome}", entry.obligation_id));
        let execution_id = execution_from_obligation(&entry.obligation_id).map(str::to_owned);
        let ledger_job_id = ctx
            .ledger
            .get(&entry.obligation_id)
            .ok()
            .flatten()
            .and_then(|row| row.job_id);
        let writeback = if delivered {
            writeback_ledger_retry_success(&ctx, &entry.obligation_id)
        } else {
            RetryWriteback {
                job_id: ledger_job_id.clone(),
                ..RetryWriteback::default()
            }
        };
        report.delivery_retries.push(DeliveryRetryOutcome {
            obligation_id: entry.obligation_id,
            execution_id,
            job_id: writeback.job_id.or(ledger_job_id),
            delivered,
            outcome,
            incident_id: writeback.incident_id,
            incident_alerted: writeback.incident_alerted,
        });
    }

    let mut ran = 0_usize;
    if max_parallel != Some(1) && ids.len() > 1 {
        let parallelism = max_parallel
            .unwrap_or(ids.len())
            .clamp(1, ids.len())
            .min(ctx.config.max_jobs_per_tick.max(1));
        type ParallelJobResult = (usize, String, Result<(Vec<String>, bool, i64)>);
        let mut results: Vec<ParallelJobResult> = stream::iter(ids.into_iter().enumerate())
            .map(|(index, id)| {
                let ctx = &ctx;
                async move {
                    let result = if shutdown.is_cancelled() {
                        Ok((Vec::new(), false, 0))
                    } else {
                        job(ctx, &id, shutdown).await
                    };
                    (index, id, result)
                }
            })
            .buffer_unordered(parallelism)
            .collect()
            .await;
        results.sort_by_key(|(index, _, _)| *index);
        for (_, id, result) in results {
            match result {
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
    } else {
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
    }
    report.ran = ran;
    Ok(report)
}

/// Queue-only handoff drain for the gateway housekeeping watch (and any caller that wants to
/// drain durable deliveries between scheduled ticks). Does not evaluate due jobs or touch ticker
/// markers. Returns immediately without opening/creating the queue when `cron/deliveries.db` does
/// not exist (upstream `drain_delivery_queue` existence gate), so profiles that never use the
/// restart-safe queue pay no store cost.
pub async fn drain_delivery_handoff(
    config: &SchedulerConfig,
    now: DateTime<Utc>,
    shutdown: &CancellationToken,
) -> Result<Vec<String>> {
    drain_delivery_handoff_limited(config, now, shutdown, 20).await
}

/// Bounded queue-only drain with the caller's row limit (detached workers use the same
/// existence gate and live sender bridge as the ticker housekeeping watch).
pub async fn drain_delivery_handoff_limited(
    config: &SchedulerConfig,
    now: DateTime<Utc>,
    shutdown: &CancellationToken,
    limit: u32,
) -> Result<Vec<String>> {
    let _ = shutdown;
    if !config.root.join("cron").join("deliveries.db").exists() {
        return Ok(Vec::new());
    }
    let ctx = open_ctx(config, now).await?;
    Ok(drain_delivery_queue(&ctx, limit.max(1)).await)
}

/// Upstream `_resolve_max_parallel_workers`: explicit config override > env
/// `HERMES_CRON_MAX_PARALLEL` > `cron.max_parallel_jobs` > unbounded (capped at
/// `max_jobs_per_tick` by the caller). Invalid/zero values mean unbounded; malformed env warns.
#[allow(dead_code)]
fn resolve_max_parallel_workers(config: &SchedulerConfig, config_doc: &Value) -> Option<usize> {
    resolve_max_parallel_workers_at(config, config_doc, Utc::now())
}

fn resolve_max_parallel_workers_at(
    config: &SchedulerConfig,
    config_doc: &Value,
    now: DateTime<Utc>,
) -> Option<usize> {
    if let Some(explicit) = config.max_parallel {
        return Some(explicit.max(1));
    }
    let profile_env = hermes_config::credentials::ProfileEnv::load(&config.root);
    let raw_env = profile_env.resolve("HERMES_CRON_MAX_PARALLEL", |key| std::env::var(key).ok());
    if let Some(raw) = raw_env
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        match raw.parse::<i64>() {
            Ok(value) if value > 0 => return Some(value as usize),
            Ok(_) => return None,
            Err(_) => {
                let message = "Invalid HERMES_CRON_MAX_PARALLEL value; defaulting to unbounded";
                cron_log::log_at(&config.root, "WARNING", "cron.scheduler", message, now);
                eprintln!("warning: {message}");
            }
        }
    }
    match config_doc
        .get("cron")
        .and_then(|cron| cron.get("max_parallel_jobs"))
        .and_then(parallel_workers_value)
    {
        Some(value) if value > 0 => Some(value as usize),
        _ => None,
    }
}

/// Parse `cron.max_parallel_jobs`: YAML numbers and numeric strings (upstream `int(...)`).
fn parallel_workers_value(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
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
    let Some(_running) = RunningGuard::acquire(&ctx.root, id) else {
        out.push(format!("{id}: skipped: already running"));
        return Ok((out, false, 0));
    };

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

    if !ctx.reserve_run_slot() {
        out.push(format!("{id}: skipped: max jobs per tick reached"));
        return Ok((out, false, missed_events));
    }

    // Monitor gate: runs the cheap source before any model machinery; unchanged output suppresses
    // the agent (silent no_change tick), source failure is an error that leaves state untouched.
    let mut monitor_context: Option<String> = None;
    let mut monitor_unchanged = false;
    let mut early_verdict: Option<Verdict> = None;
    if cron_monitor::job_has_monitor(&object) {
        let outcome = cron_monitor::check_monitor(
            &ctx.root,
            id,
            &object,
            &ctx.now_iso(),
            ctx.config.script_timeout,
            shutdown,
        )
        .await;
        if !outcome.ok {
            let error = outcome
                .error
                .unwrap_or_else(|| "monitor source failed".to_owned());
            let name = object.get("name").and_then(Value::as_str).unwrap_or(id);
            let alert = format!(
                "\u{26a0} Cron monitor '{name}' source failed\n\n{error}\n\nTime: {}",
                ctx.now_local().to_rfc3339()
            );
            early_verdict = Some(Verdict::Failed {
                error,
                alert: Some(alert),
            });
        } else if !outcome.changed {
            monitor_unchanged = true;
            early_verdict = Some(Verdict::Success {
                response: String::new(),
                silent: true,
            });
            out.push(format!("{id}: monitor unchanged; agent run suppressed"));
        } else {
            if let Some(state) = outcome.new_state
                && let Err(error) = update(ctx, id, |job| {
                    job.insert("monitor_state".into(), state);
                })
            {
                // Upstream `_persist_monitor_state`: a failed state write is logged and the run
                // continues with the changed output; the snapshot already moved the state boundary.
                ctx.log(
                    "WARNING",
                    "cron.monitor",
                    &format!("Monitor: failed to persist state for {id:?}: {error}"),
                );
            }
            monitor_context = outcome.context_block;
        }
    }

    // Build tools/model before claiming so configuration errors leave nothing to recover.
    if let Some(pinned) = spec.reasoning_effort.as_deref() {
        if hermes_config::model::parse_reasoning_effort_value(pinned).is_some() {
            ctx.log(
                "INFO",
                "cron.scheduler",
                &format!("Job '{id}': using per-job reasoning_effort '{pinned}'"),
            );
        } else {
            ctx.log(
                "WARNING",
                "cron.scheduler",
                &format!(
                    "Job '{id}': invalid stored reasoning_effort {pinned:?} — ignoring the pin and falling back to config resolution."
                ),
            );
        }
    }
    let skip_agent = spec.no_agent || early_verdict.is_some();
    let mut tools = if skip_agent {
        Tools::new(false, &[], None, &ctx.root).in_cron()
    } else {
        build_tools(ctx, &spec).await?
    };
    let mut model = if skip_agent {
        None
    } else {
        Some(cron_run::build_model_with_pins(
            &ctx.root,
            &ctx.model_config,
            &mut tools,
            ctx.config.fixture.as_deref(),
            &ModelPins {
                model: spec.model.clone(),
                provider: spec.provider.clone(),
                base_url: spec.base_url.clone(),
                reasoning_effort: spec.reasoning_effort.clone(),
            },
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
    emit_execution_monitoring(Some(&execution));
    let running = ctx
        .executions
        .mark_running(
            &execution.id,
            process_id(),
            pid,
            &ctx.now.to_rfc3339_opts(SecondsFormat::Micros, true),
        )
        .map_err(cron_run::adapter)?;
    emit_execution_monitoring(running.as_ref());

    let cancel = CancellationToken::new();
    let watcher = spawn_claim_watcher(
        ctx.claims.clone(),
        claim.clone(),
        shutdown.clone(),
        cancel.clone(),
    );

    let mut prompt_used: Option<String> = None;
    let job_name = object.get("name").and_then(Value::as_str).unwrap_or(id);
    if early_verdict.is_none() {
        ctx.log(
            "INFO",
            "cron.scheduler",
            &format!("Running job '{job_name}' (ID: {id})"),
        );
    }
    let verdict = if let Some(verdict) = early_verdict {
        verdict
    } else {
        execute_job(
            ctx,
            id,
            &spec,
            &claim,
            &mut model,
            &tools,
            &cancel,
            shutdown,
            monitor_context.as_deref(),
            &object,
            &mut prompt_used,
        )
        .await
    };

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
    let mut failure_incident_id: Option<String> = None;
    match &verdict {
        Verdict::Failed { error, .. } => {
            let (repeat_withheld, incident_id) = cron_incidents_cmd::record_failure_at(
                &ctx.root,
                id,
                error,
                ctx.now,
                ctx.failure_repeat_alert_hours(),
            );
            withheld = repeat_withheld;
            failure_incident_id = incident_id;
        }
        Verdict::Success { .. } => cron_incidents_cmd::record_recovery_at(&ctx.root, id, ctx.now),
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

    let archive_status = if monitor_unchanged {
        Some("no_change (agent run suppressed)")
    } else if silent {
        Some("silent")
    } else {
        None
    };
    let archive_response = match &verdict {
        Verdict::Success { response, .. } if response.trim().is_empty() => "[SILENT]".to_owned(),
        Verdict::Success { response, .. } => response.clone(),
        Verdict::Failed { error, .. } => error.clone(),
        Verdict::Cancelled => "[SILENT]".to_owned(),
    };
    if !verdict.cancelled() {
        let document_prompt = prompt_used.unwrap_or_else(|| spec.prompt.clone());
        if let Some(path) = cron_output::save_run_document_with_retention(
            &ctx.root,
            &object,
            id,
            &document_prompt,
            &archive_response,
            &ctx.now_iso(),
            archive_status,
            ctx.output_retention(),
        ) {
            ctx.log(
                "INFO",
                "cron.scheduler",
                &format!("Output saved to: {}", path.display()),
            );
        }
    }

    let session_id = format!("cron-{}", claim.token);
    let mut job_snapshot = delivery_job_snapshot(&object, Some(&session_id));
    if failed
        && let Some(incident_id) = failure_incident_id.as_deref()
        && let Some(snapshot) = job_snapshot.as_object_mut()
    {
        // Carried through the durable delivery queue so the drain can book the incident alerted
        // only when the failure ping actually leaves the process.
        snapshot.insert("_failure_incident_id".into(), json!(incident_id));
    }
    let disposition = if verdict.cancelled() {
        Disposition::Suppressed
    } else {
        deliver_content(
            ctx,
            id,
            &job_snapshot,
            job_name,
            &execution.id,
            Some(&session_id),
            &spec.deliver,
            spec.failure_deliver.as_deref(),
            spec.origin.as_ref(),
            &content,
            failed,
            silent || withheld,
            withheld,
        )
        .await
    };
    if failed
        && matches!(
            disposition,
            Disposition::Delivered | Disposition::NotConfigured
        )
        && let Some(incident_id) = failure_incident_id.as_deref()
    {
        cron_incidents_cmd::mark_incident_alerted_at(&ctx.root, Some(incident_id), ctx.now);
    }
    if let Some(error) = disposition.error() {
        ctx.log(
            "ERROR",
            "cron.scheduler",
            &format!("Delivery failed for job {id}: {error}"),
        );
    }

    record_run(
        ctx,
        id,
        &execution.id,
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
    let finished = ctx
        .executions
        .finish(
            &execution.id,
            process_id(),
            pid,
            success,
            error_detail,
            verdict.cancelled(),
            delivery_outcome,
            &ctx.now.to_rfc3339_opts(SecondsFormat::Micros, true),
        )
        .ok()
        .flatten();
    emit_execution_monitoring(finished.as_ref());

    match &verdict {
        Verdict::Success { .. } => ctx.log(
            "INFO",
            "cron.scheduler",
            &format!("Job '{job_name}' completed successfully"),
        ),
        Verdict::Failed { error, .. } => {
            ctx.log("ERROR", "cron.scheduler", &format!("Job '{id}': {error}"))
        }
        Verdict::Cancelled => ctx.log("INFO", "cron.scheduler", &format!("Job '{id}': cancelled")),
    }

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
    monitor_context: Option<&str>,
    job_object: &Map<String, Value>,
    prompt_used: &mut Option<String>,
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
        if !cron_script::parse_wake_gate(&output) {
            ctx.log(
                "INFO",
                "cron.scheduler",
                &format!("Job '{id}' (no_agent): wakeAgent=false gate — silent run"),
            );
            return Verdict::Success {
                response: String::new(),
                silent: true,
            };
        }
        if output.trim().is_empty() {
            ctx.log(
                "INFO",
                "cron.scheduler",
                &format!("Job '{id}' (no_agent): empty stdout — silent run"),
            );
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
            ctx.log(
                "INFO",
                "cron.scheduler",
                &format!("Job '{id}': wakeAgent=false gate — silent run"),
            );
            return Verdict::Success {
                response: String::new(),
                silent: true,
            };
        }
        if ok && output.trim().is_empty() {
            ctx.log(
                "INFO",
                "cron.scheduler",
                &format!("Job '{id}': script produced no output, skipping AI call."),
            );
            return Verdict::Success {
                response: String::new(),
                silent: true,
            };
        }
        script_result = Some((ok, output));
    }

    let prompt = match build_prompt(ctx, id, spec, script_result, monitor_context, job_object) {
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
    *prompt_used = Some(prompt.clone());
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
                ctx.log(
                    "INFO",
                    "cron.scheduler",
                    &format!("Job '{id}': agent returned [SILENT] — skipping delivery"),
                );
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
    execution_id: &str,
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
        job.remove("last_delivery_queued");
        {
            let mut completions = job
                .get("canonical_completions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            completions.push(Value::String(execution_id.to_owned()));
            let len = completions.len();
            if len > 20 {
                completions.drain(..len - 20);
            }
            job.insert("canonical_completions".into(), Value::Array(completions));
        }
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
        let restore_at = job.remove("manual_run_restore_at");
        if let Some(next) = fresh_next {
            job.insert("next_run_at".into(), json!(next.to_rfc3339()));
            if let Some(stamp) = restore_at.as_ref().and_then(Value::as_str)
                && DateTime::parse_from_rfc3339(stamp)
                    .ok()
                    .is_some_and(|value| value.with_timezone(&Utc) > ctx.now)
            {
                job.insert("next_run_at".into(), json!(stamp));
            }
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

/// Drain pending handoff rows between standalone daemon ticks when the queue file or WAL moved
/// (upstream `gateway.run_delivery_queue_watch.wait_for_next_tick`): a worker enqueue is picked
/// up promptly without waiting a full tick interval or evaluating due jobs.
pub async fn drain_daemon_queue_watch(
    config: &SchedulerConfig,
    watch: &mut hermes_gateway::cron_ticker::DeliveryQueueWatch,
    now: DateTime<Utc>,
    shutdown: &CancellationToken,
) -> Result<Vec<String>> {
    if !watch.changed() {
        return Ok(Vec::new());
    }
    let lines = drain_delivery_handoff(config, now, shutdown).await?;
    for line in &lines {
        println!("{line}");
    }
    Ok(lines)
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
    let mut queue_watch = hermes_gateway::cron_ticker::DeliveryQueueWatch::new(&config.root);
    for iteration in 0..options.max_iterations {
        if shutdown.is_cancelled() {
            break;
        }
        let now = match fake_clock {
            Some(now) => now,
            None => Utc::now(),
        };
        for line in hermes_gateway::cron_ticker::checkpoint_housekeeping("", &config.root) {
            println!("{line}");
            report.lines.push(line);
        }
        let pass = tick(&config, now, &shutdown).await?;
        for line in &pass.lines {
            println!("{line}");
        }
        report.lines.extend(pass.lines);
        report.delivery_retries.extend(pass.delivery_retries);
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
            let deadline = tokio::time::Instant::now() + options.interval;
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let slice = remaining.min(Duration::from_secs_f64(
                    hermes_gateway::cron_ticker::DELIVERY_QUEUE_WATCH_SECONDS,
                ));
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(slice) => {}
                }
                let lines =
                    drain_daemon_queue_watch(&config, &mut queue_watch, Utc::now(), &shutdown)
                        .await?;
                report.lines.extend(lines);
            }
        }
    }
    Ok(report)
}

/// Resolve the gateway-hosted ticker interval: env `HERMES_CRON_TICK_INTERVAL` >
/// `cron.tick_interval_seconds` > 60s (minimum 1s).
pub fn resolve_gateway_ticker_interval(root: &Path, config_source: &str) -> Duration {
    let profile_env = hermes_config::credentials::ProfileEnv::load(root);
    let from_env = profile_env
        .resolve("HERMES_CRON_TICK_INTERVAL", |key| std::env::var(key).ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds >= 1);
    let from_config = hermes_config::document::parse_document(config_source)
        .ok()
        .and_then(|doc| {
            doc.get("cron")
                .and_then(|cron| cron.get("tick_interval_seconds"))
                .and_then(Value::as_u64)
                .filter(|seconds| *seconds >= 1)
        });
    Duration::from_secs(
        from_env
            .or(from_config)
            .unwrap_or(hermes_gateway::cron_ticker::DEFAULT_TICK_INTERVAL_SECONDS),
    )
}

/// Resolve `cron.script_timeout_seconds`: explicit CLI flag > profile/process env
/// `HERMES_CRON_SCRIPT_TIMEOUT` > `cron.script_timeout_seconds` > 3600s (upstream
/// `scheduler_script._get_script_timeout`). Invalid env values log a warning and fall through.
#[allow(dead_code)]
pub fn resolve_script_timeout_seconds(
    root: &Path,
    config_source: &str,
    explicit: Option<u64>,
) -> u64 {
    resolve_script_timeout_seconds_at(root, config_source, explicit, Utc::now())
}

/// Deterministic-clock variant used by `cron daemon --now`: an invalid env warning carries the
/// fake timestamp in `agent.log`/`errors.log`.
pub fn resolve_script_timeout_seconds_at(
    root: &Path,
    config_source: &str,
    explicit: Option<u64>,
    now: DateTime<Utc>,
) -> u64 {
    if let Some(seconds) = explicit {
        return seconds.max(1);
    }
    let profile_env = hermes_config::credentials::ProfileEnv::load(root);
    if let Some(raw) = profile_env
        .resolve("HERMES_CRON_SCRIPT_TIMEOUT", |key| std::env::var(key).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        match raw.parse::<f64>().ok().map(|value| value as i64) {
            Some(value) if value > 0 => return value as u64,
            _ => cron_log::log_at(
                root,
                "WARNING",
                "cron.scheduler",
                &format!("Invalid HERMES_CRON_SCRIPT_TIMEOUT={raw:?}; using config/default"),
                now,
            ),
        }
    }
    let from_config = hermes_config::document::parse_document(config_source)
        .ok()
        .and_then(|doc| {
            doc.get("cron")
                .and_then(|cron| cron.get("script_timeout_seconds"))
                .and_then(|value| match value {
                    Value::Number(number) => number
                        .as_i64()
                        .or_else(|| number.as_f64().map(|value| value as i64)),
                    Value::String(text) => text.trim().parse::<i64>().ok(),
                    _ => None,
                })
        })
        .filter(|seconds| *seconds > 0);
    from_config.map_or(DEFAULT_SCRIPT_TIMEOUT_SECONDS, |seconds| seconds as u64)
}

/// Enumerate profile homes the gateway cron ticker serves: `default` plus every named profile
/// with an identity marker under `<state_root>/profiles/`, augmented with the selected launch home
/// (which may live outside the state root). Delegates to the shared gateway ticker roster helper.
pub fn enumerate_profile_homes(
    state_root: &Path,
    launch_name: &str,
    launch_root: &Path,
) -> Vec<(String, PathBuf)> {
    hermes_gateway::cron_ticker::enumerate_profile_homes(state_root, launch_name, launch_root)
}

/// Desktop dashboard backend ticker fallback seam (upstream `_start_desktop_cron_ticker`): tick
/// every local profile store like the multiplex gateway, standing down per tick for any profile
/// covered by a live gateway's pid file or published `served_profiles` roster. Falls back to the
/// backend's own home when enumeration yields nothing.
#[allow(dead_code)]
pub fn desktop_ticker_homes(
    state_root: &Path,
    own_name: &str,
    own_root: &Path,
) -> Vec<(String, PathBuf)> {
    if hermes_config::profiles_run_elsewhere::home_runs_elsewhere(own_root) {
        return Vec::new();
    }
    let homes = enumerate_profile_homes(state_root, own_name, own_root);
    if homes.is_empty() {
        vec![(own_name.to_owned(), own_root.to_path_buf())]
    } else {
        homes
    }
}

#[allow(dead_code)]
pub fn desktop_ticker_gate() -> hermes_gateway::cron_ticker::ProfileGate {
    Arc::new(hermes_gateway::cron_ticker::profile_gate_allows_served)
}

/// Spawn the gated desktop/dashboard cron ticker fallback loop over the local profile roster.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn spawn_desktop_ticker_fallback(
    state_root: PathBuf,
    own_name: String,
    own_root: PathBuf,
    interval: Duration,
    shutdown: CancellationToken,
    tick_for: hermes_gateway::cron_ticker::ProfileTickFactory,
    hooks: hermes_gateway::cron_ticker::TickerHooks,
) -> tokio::task::JoinHandle<()> {
    let homes_state = state_root.clone();
    let homes_root = own_root.clone();
    let homes: hermes_gateway::cron_ticker::ProfileHomes =
        Arc::new(move || desktop_ticker_homes(&homes_state, &own_name, &homes_root));
    hermes_gateway::cron_ticker::spawn_profiles_with_hooks(
        state_root,
        homes,
        interval,
        shutdown,
        tick_for,
        desktop_ticker_gate(),
        hooks,
    )
}

/// The gateway-hosted cron ticker pass used by `hermes gateway run`: same scheduler engine and
/// live platform sender bridge as the explicit daemon, driven by the gateway ticker loop's
/// lifecycle guards and marker files.
pub struct GatewayTicker {
    config: SchedulerConfig,
}

/// Build the scheduler configuration for a profile with its configured live platform messenger
/// bridge (refusal sender when no platform adapters are configured).
pub fn scheduler_config_for_profile(root: PathBuf) -> SchedulerConfig {
    let mut config = SchedulerConfig::new(root.clone());
    match hermes_gateway::serve::configured_messenger(&root) {
        Ok(messenger) if !messenger.platform_ids().is_empty() => {
            config = config.with_messenger(messenger);
        }
        Ok(_) => {}
        Err(error) => {
            eprintln!(
                "warning: could not load gateway platform adapters for cron delivery: {error:#}"
            );
        }
    }
    config
}

impl GatewayTicker {
    pub fn for_profile(root: PathBuf) -> Self {
        Self {
            config: scheduler_config_for_profile(root),
        }
    }
}

impl hermes_gateway::cron_ticker::CronTick for GatewayTicker {
    fn tick(
        &self,
        now: DateTime<Utc>,
        shutdown: CancellationToken,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::result::Result<Vec<String>, String>> + Send>,
    > {
        let config = self.config.clone();
        Box::pin(async move {
            tick(&config, now, &shutdown)
                .await
                .map(|report| report.lines)
                .map_err(|error| format!("{error:#}"))
        })
    }

    fn drain(
        &self,
        now: DateTime<Utc>,
        shutdown: CancellationToken,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::result::Result<Vec<String>, String>> + Send>,
    > {
        let config = self.config.clone();
        Box::pin(async move {
            drain_delivery_handoff(&config, now, &shutdown)
                .await
                .map_err(|error| format!("{error:#}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_toolsets_respect_platform_scope_and_disabled_denylist() {
        let configured = std::collections::BTreeMap::new();
        let disabled = hermes_tools::toolset_scope::DisabledToolsets::load(
            "agent:\n  disabled_toolsets: [memory, web]\n",
        );
        let todo = "todo".to_owned();
        let memory = "memory".to_owned();
        let web = "web".to_owned();
        let discord = "discord".to_owned();
        let job = vec![todo.clone(), memory.clone(), web.clone(), discord.clone()];
        let toolsets = select_cron_toolsets(Some(&job), None, &configured, &disabled).unwrap();
        assert_eq!(toolsets, [Toolset::TODO]);

        let platform = vec![discord, todo.clone(), memory.clone(), web.clone()];
        let toolsets = select_cron_toolsets(None, Some(&platform), &configured, &disabled).unwrap();
        assert_eq!(toolsets, [Toolset::TODO]);

        // Default cron list drops suppressed memory and interactive cronjob/clarify.
        let toolsets = select_cron_toolsets(None, None, &configured, &disabled).unwrap();
        assert_eq!(toolsets, [Toolset::TODO, Toolset::SKILLS]);

        let unknown = vec!["not-a-toolset".to_owned()];
        assert!(select_cron_toolsets(Some(&unknown), None, &configured, &disabled).is_err());
    }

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

    #[test]
    fn explicit_chat_only_target_inherits_origin_thread_only_on_the_origin_lane() {
        let mut origin = SessionSource::new(PlatformId::new("telegram"), "167384518");
        origin.thread_id = Some("631677".to_owned());
        let origin = Some(origin);
        let resolved = |raw: &str| match resolve_delivery(raw, &origin) {
            DeliveryMode::Targets(targets) => targets,
            _ => panic!("expected targets"),
        };
        let inherited = resolved("telegram:167384518");
        assert_eq!(inherited[0].thread_id.as_deref(), Some("631677"));
        let explicit = resolved("telegram:167384518:999");
        assert_eq!(explicit[0].thread_id.as_deref(), Some("999"));
        let general = resolved("telegram:167384518:1");
        assert_eq!(general[0].thread_id.as_deref(), Some("1"));
        let other_chat = resolved("telegram:-100555");
        assert_eq!(other_chat[0].thread_id, None);
        // Dedup: explicit chat-only and origin collapse onto the same inherited topic lane.
        let both = resolved("telegram:167384518,origin");
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].thread_id.as_deref(), Some("631677"));
        // Matrix/Mattermost/Discord per-message threads are not durable lanes to inherit.
        let mut matrix = SessionSource::new(PlatformId::new("matrix"), "!room:server");
        matrix.thread_id = Some("$evt".to_owned());
        match resolve_delivery("matrix:!room:server", &Some(matrix)) {
            DeliveryMode::Targets(targets) => assert_eq!(targets[0].thread_id, None),
            _ => panic!("expected targets"),
        }
        // Slack stale per-message thread on the home chat is not inherited.
        let mut env = DeliveryEnv::default();
        env.homes.insert(
            "slack".to_owned(),
            HomeChannel {
                chat_id: "C0HOME".to_owned(),
                thread_id: None,
            },
        );
        env.order.push("slack".to_owned());
        let mut slack = SessionSource::new(PlatformId::new("slack"), "C0HOME");
        slack.thread_id = Some("1700000000.000100".to_owned());
        match resolve_delivery_with("slack:C0HOME", &Some(slack.clone()), &env) {
            DeliveryMode::Targets(targets) => assert_eq!(targets[0].thread_id, None),
            _ => panic!("expected targets"),
        }
        match resolve_delivery_with("slack:C0TEAM", &Some(slack), &env) {
            DeliveryMode::Targets(targets) => assert_eq!(targets[0].thread_id, None),
            _ => panic!("expected targets"),
        }
    }

    #[test]
    fn wrap_response_precedence_and_mcp_toolset_merge() {
        let job = |extra: Value| {
            let mut object = json!({"id": "j", "name": "brief"})
                .as_object()
                .unwrap()
                .clone();
            if let Some(extra) = extra.as_object() {
                for (key, value) in extra {
                    object.insert(key.clone(), value.clone());
                }
            }
            object
        };
        let global_true = json!({"cron": {"wrap_response": true}});
        let global_false = json!({"cron": {"wrap_response": false}});
        assert!(!should_wrap_response_value(
            &job(json!({"wrap_response": false})),
            &global_true
        ));
        assert!(should_wrap_response_value(
            &job(json!({"wrap_response": true})),
            &global_false
        ));
        assert!(!should_wrap_response_value(&job(json!({})), &global_false));
        assert!(should_wrap_response_value(&job(json!({})), &global_true));
        assert!(!should_wrap_response_value(&job(json!({})), &Value::Null));
        let wrapped = wrap_response_content("j", "brief", "body");
        assert!(wrapped.starts_with("Cronjob Response: brief\n(job_id: j)\n"));
        assert!(wrapped.contains("To stop or manage this job"));

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "mcp_servers:\n  finnhub: {command: x}\n  playwright: {command: y}\n  disabled_one: {command: z, enabled: false}\n",
        )
        .unwrap();
        let configured = hermes_tools::mcp::load_servers(dir.path());
        assert_eq!(
            merge_mcp_names(&["web".into(), "mcp-finnhub".into()], &configured),
            vec!["web", "mcp-finnhub"]
        );
        assert_eq!(
            merge_mcp_names(&["web".into(), "disabled_one".into()], &configured),
            vec!["web", "disabled_one"]
        );
        assert_eq!(
            merge_mcp_names(&["web".into(), "todo".into()], &configured),
            vec!["web", "todo", "finnhub", "playwright"]
        );
        assert_eq!(
            merge_mcp_names(&["web".into(), "no_mcp".into()], &configured),
            vec!["web"]
        );
    }

    #[test]
    fn max_parallel_workers_resolution_prefers_config_and_handles_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        let config = SchedulerConfig::new(root.clone());
        assert_eq!(resolve_max_parallel_workers(&config, &json!({})), None);
        assert_eq!(
            resolve_max_parallel_workers(&config, &json!({"cron": {"max_parallel_jobs": 2}})),
            Some(2)
        );
        assert_eq!(
            resolve_max_parallel_workers(&config, &json!({"cron": {"max_parallel_jobs": 0}})),
            None
        );
        assert_eq!(
            resolve_max_parallel_workers(&config, &json!({"cron": {"max_parallel_jobs": "2"}})),
            Some(2)
        );
        assert_eq!(
            resolve_max_parallel_workers(
                &config.clone().with_max_parallel(Some(3)),
                &json!({"cron": {"max_parallel_jobs": 2}})
            ),
            Some(3)
        );
    }

    #[test]
    fn script_timeout_resolution_prefers_explicit_env_then_config() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        let configured = "cron:\n  script_timeout_seconds: 42\n";
        assert_eq!(
            resolve_script_timeout_seconds(&root, configured, Some(7)),
            7
        );
        assert_eq!(resolve_script_timeout_seconds(&root, configured, None), 42);
        std::fs::write(root.join(".env"), "HERMES_CRON_SCRIPT_TIMEOUT=99\n").unwrap();
        assert_eq!(resolve_script_timeout_seconds(&root, configured, None), 99);
        std::fs::write(root.join(".env"), "HERMES_CRON_SCRIPT_TIMEOUT=bogus\n").unwrap();
        assert_eq!(resolve_script_timeout_seconds(&root, configured, None), 42);
        assert_eq!(
            resolve_script_timeout_seconds(&root, "", None),
            DEFAULT_SCRIPT_TIMEOUT_SECONDS
        );
    }

    #[test]
    fn enumerate_profile_homes_lists_default_named_and_launch_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let work = state.join("profiles/work");
        let unmarked = state.join("profiles/unmarked");
        let custom = dir.path().join("custom-profile");
        for root in [&state, &work, &unmarked, &custom] {
            std::fs::create_dir_all(root).unwrap();
        }
        std::fs::write(state.join("config.yaml"), "\n").unwrap();
        std::fs::write(work.join("config.yaml"), "\n").unwrap();
        // `unmarked` has no identity marker so it is not a profile.
        let homes = enumerate_profile_homes(&state, "custom", &custom);
        let names: Vec<&str> = homes.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, vec!["default", "work", "custom"]);
        assert_eq!(homes[0].1, state.canonicalize().unwrap());
        assert_eq!(homes[1].1, work.canonicalize().unwrap());
        assert_eq!(homes[2].1, custom.canonicalize().unwrap());
    }

    #[tokio::test]
    async fn drain_delivery_handoff_drains_queue_without_ticking_due_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::write(root.join("config.yaml"), "timezone: UTC\n").unwrap();
        let next = "2030-01-01T10:00:00+00:00";
        std::fs::write(
            root.join("cron/jobs.json"),
            json!({"jobs": [{
                "id": "j", "prompt": "hi", "enabled": true, "state": "scheduled",
                "deliver": "telegram:42",
                "schedule": {"kind": "interval", "minutes": 60},
                "next_run_at": next,
                "last_status": "delivery_queued",
                "last_delivery_queued": {"canonical": {"status": "pending"}},
                "canonical_completions": ["exec-1"]
            }]})
            .to_string(),
        )
        .unwrap();
        let now = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        // No queue file: the handoff drain is a no-op and must not create one.
        let config = SchedulerConfig::new(root.clone());
        assert!(
            drain_delivery_handoff(&config, now, &CancellationToken::new())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!root.join("cron/deliveries.db").exists());

        let executions = CronExecutions::open(root.clone()).unwrap();
        let execution = executions
            .create(
                "j",
                "worker",
                None,
                "proc",
                42,
                None,
                "2030-01-01T09:00:00Z",
            )
            .unwrap();
        executions
            .finish(
                &execution.id,
                "proc",
                42,
                true,
                None,
                false,
                Some("queued"),
                "2030-01-01T09:00:01Z",
            )
            .unwrap();
        std::fs::write(
            root.join("cron/jobs.json"),
            json!({"jobs": [{
                "id": "j", "prompt": "hi", "enabled": true, "state": "scheduled",
                "deliver": "telegram:42",
                "schedule": {"kind": "interval", "minutes": 60},
                "next_run_at": next,
                "last_status": "delivery_queued",
                "last_delivery_queued": {"canonical": {"status": "pending"}},
                "canonical_completions": [execution.id]
            }]})
            .to_string(),
        )
        .unwrap();
        let queue = DeliveryQueue::open(root.clone());
        queue
            .enqueue(
                &execution.id,
                &json!({"id": "j", "name": "J", "deliver": "telegram:42"}),
                "queued payload",
                false,
                "2030-01-01T09:59:00Z",
            )
            .unwrap();
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sent_sender = sent.clone();
        let config = config.with_sender(move |target, body| {
            sent_sender
                .lock()
                .unwrap()
                .push((target.to_target_string(), body.to_owned()));
            DeliveryResult {
                target: target.to_target_string(),
                success: true,
                message_id: Some("m1".to_owned()),
                error: None,
            }
        });
        let lines = drain_delivery_handoff(&config, now, &CancellationToken::new())
            .await
            .unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains(&execution.id) && line.contains("delivered")),
            "{lines:?}"
        );
        assert_eq!(
            *sent.lock().unwrap(),
            vec![("telegram:42".to_owned(), "queued payload".to_owned())]
        );
        assert_eq!(
            queue.get_status(&execution.id).unwrap().unwrap().status,
            DeliveryQueueStatus::Delivered
        );
        let stored: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        assert_eq!(stored["jobs"][0]["next_run_at"], next);
        assert_eq!(stored["jobs"][0]["last_status"], "ok");
        assert!(stored["jobs"][0]["last_delivery_queued"].is_null());
        // Queue-only drain did not execute the due job: only the handoff execution exists and
        // its delivery outcome was written back from the queue drain.
        let executions = CronExecutions::open(root).unwrap();
        let rows = executions.list(Some("j"), 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, execution.id);
        assert_eq!(rows[0].delivery_outcome.as_deref(), Some("delivered"));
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
        // Retry success retroactively writes the real outcome back onto the job/execution.
        let stored: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        assert_eq!(stored["jobs"][0]["last_status"], "ok");
        assert!(stored["jobs"][0]["last_delivery_error"].is_null());
        let execution = executions.latest("j").unwrap().unwrap();
        assert_eq!(execution.delivery_outcome.as_deref(), Some("delivered"));
    }

    #[allow(clippy::type_complexity)]
    struct RecordingPlatform {
        id: PlatformId,
        fail: Arc<std::sync::atomic::AtomicBool>,
        sent: Arc<std::sync::Mutex<Vec<(String, String, Option<Value>)>>>,
        media: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl hermes_gateway::platform::Platform for RecordingPlatform {
        fn id(&self) -> PlatformId {
            self.id.clone()
        }
        fn capabilities(&self) -> hermes_gateway::platform::PlatformCapabilities {
            hermes_gateway::platform::PlatformCapabilities {
                supports_media: true,
                max_message_length: Some(2_000),
                ..hermes_gateway::platform::PlatformCapabilities::default()
            }
        }
        async fn connect(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn disconnect(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send(
            &self,
            chat_id: &str,
            content: &str,
            _reply_to: Option<&str>,
            metadata: Option<&Value>,
        ) -> hermes_gateway::platform::SendResult {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return hermes_gateway::platform::SendResult::failed(
                    "temporary network error",
                    hermes_gateway::platform::SendErrorKind::Transient,
                );
            }
            self.sent.lock().unwrap().push((
                chat_id.to_owned(),
                content.to_owned(),
                metadata.cloned(),
            ));
            hermes_gateway::platform::SendResult::ok(Some("m-1".to_owned()))
        }
        async fn send_media(
            &self,
            _chat_id: &str,
            media: &hermes_gateway::platform::MediaAttachment,
            _caption: Option<&str>,
        ) -> hermes_gateway::platform::SendResult {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return hermes_gateway::platform::SendResult::failed(
                    "temporary network error",
                    hermes_gateway::platform::SendErrorKind::Transient,
                );
            }
            self.media.lock().unwrap().push(media.location.clone());
            hermes_gateway::platform::SendResult::ok(Some("m-media".to_owned()))
        }
    }

    fn profile_with_jobs(root: &Path, jobs: Vec<Value>, replies: &[String]) -> PathBuf {
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::write(root.join("config.yaml"), "timezone: UTC\n").unwrap();
        std::fs::write(
            root.join("cron/jobs.json"),
            json!({"jobs": jobs}).to_string(),
        )
        .unwrap();
        let fixture = root.join("fixture.json");
        let payload: Vec<Value> = replies
            .iter()
            .map(|reply| json!({"reply": {"type": "text", "chunks": [reply]}}))
            .collect();
        std::fs::write(&fixture, serde_json::to_string(&payload).unwrap()).unwrap();
        fixture
    }

    #[allow(clippy::type_complexity)]
    fn recording_messenger(
        fail: Arc<std::sync::atomic::AtomicBool>,
        sent: Arc<std::sync::Mutex<Vec<(String, String, Option<Value>)>>>,
        media: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> Arc<GatewayMessenger> {
        let platform = Arc::new(RecordingPlatform {
            id: PlatformId::new("telegram"),
            fail,
            sent,
            media,
        });
        let messenger = GatewayMessenger::new();
        messenger.register(platform);
        Arc::new(messenger)
    }

    #[tokio::test]
    async fn live_messenger_respects_wrap_response_and_notify_config() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "timezone: UTC\ncron:\n  wrap_response: true\n  delivery:\n    notify: false\n",
        )
        .unwrap();
        let fixture = root.join("fixture.json");
        std::fs::write(&fixture, r#"[{"reply":{"type":"text","chunks":["body"]}}]"#).unwrap();
        std::fs::write(
            root.join("cron/jobs.json"),
            json!({"jobs": [{
                "id":"j","name":"Brief","prompt":"hi","enabled":true,"state":"scheduled",
                "deliver":"telegram:42",
                "schedule":{"kind":"interval","minutes":60},
                "next_run_at":"2030-01-01T10:00:00+00:00"
            }]})
            .to_string(),
        )
        .unwrap();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sent_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let media = Arc::new(std::sync::Mutex::new(Vec::new()));
        let messenger = recording_messenger(fail, sent_calls.clone(), media);
        let config = SchedulerConfig::new(root.clone())
            .with_fixture(Some(fixture))
            .with_messenger(messenger);
        let now = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        tick(&config, now, &CancellationToken::new()).await.unwrap();
        {
            let sent = sent_calls.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert!(
                sent[0]
                    .1
                    .starts_with("Cronjob Response: Brief\n(job_id: j)\n-------------\n\nbody")
            );
            assert_eq!(sent[0].2, Some(json!({"job_id": "j", "notify": false})));
        }

        // Per-job wrap_response=False delivers raw even when global wrapping is on.
        let mut doc: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        doc["jobs"][0]["wrap_response"] = json!(false);
        doc["jobs"][0]["next_run_at"] = json!("2030-01-01T11:00:00+00:00");
        std::fs::write(root.join("cron/jobs.json"), doc.to_string()).unwrap();
        let report = tick(
            &config,
            now + ChronoDuration::hours(1),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            report.lines.iter().any(|line| line.contains("succeeded")),
            "{:?}",
            report.lines
        );
        let sent = sent_calls.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].1, "body");
    }

    #[tokio::test]
    async fn live_messenger_delivers_text_and_media_through_router_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let media_file = root.join("report.txt");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&media_file, "attachment").unwrap();
        let canonical_media = std::fs::canonicalize(&media_file).unwrap();
        let reply = format!("report\nMEDIA:{}", media_file.display());
        let fixture = profile_with_jobs(
            &root,
            vec![json!({
                "id": "j", "prompt": "hi", "enabled": true, "state": "scheduled",
                "deliver": "telegram:42:7",
                "schedule": {"kind": "interval", "minutes": 60},
                "next_run_at": "2030-01-01T10:00:00+00:00"
            })],
            &[reply],
        );
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let media = Arc::new(std::sync::Mutex::new(Vec::new()));
        let messenger = recording_messenger(fail, sent.clone(), media.clone());
        let config = SchedulerConfig::new(root.clone())
            .with_fixture(Some(fixture))
            .with_messenger(messenger);
        let now = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let report = tick(&config, now, &CancellationToken::new()).await.unwrap();
        assert!(
            report
                .lines
                .iter()
                .any(|line| line.contains("succeeded (delivered)")),
            "{:?}",
            report.lines
        );
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "42");
        assert_eq!(sent[0].1, "report");
        assert_eq!(
            sent[0].2,
            Some(json!({"job_id": "j", "thread_id": "7", "notify": true}))
        );
        assert_eq!(
            *media.lock().unwrap(),
            vec![canonical_media.display().to_string()]
        );
        let stored: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        assert_eq!(stored["jobs"][0]["last_status"], "ok");
        let executions = CronExecutions::open(root.clone()).unwrap();
        let execution = executions.latest("j").unwrap().unwrap();
        assert_eq!(execution.delivery_outcome.as_deref(), Some("delivered"));
        let ledger = SqliteDeliveryLedger::open(root.clone());
        let row = ledger
            .get(&format!("cron:{}:0", execution.id))
            .unwrap()
            .unwrap();
        assert_eq!(row.state, hermes_sqlite::DeliveryState::Delivered);
        assert_eq!(row.content.as_deref(), Some("report"));
        let queue = DeliveryQueue::open(root);
        let row = queue.get_status(&execution.id).unwrap().unwrap();
        assert_eq!(row.status, DeliveryQueueStatus::Delivered);
    }

    #[tokio::test]
    async fn live_failed_delivery_retries_and_writes_back_job_and_execution() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let fixture = profile_with_jobs(
            &root,
            vec![json!({
                "id": "j", "prompt": "hi", "enabled": true, "state": "scheduled",
                "deliver": "telegram:42",
                "schedule": {"kind": "interval", "minutes": 60},
                "next_run_at": "2030-01-01T10:00:00+00:00"
            })],
            &["done".to_owned()],
        );
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let media = Arc::new(std::sync::Mutex::new(Vec::new()));
        let messenger = recording_messenger(fail.clone(), sent.clone(), media);
        let config = SchedulerConfig::new(root.clone())
            .with_fixture(Some(fixture))
            .with_messenger(messenger);
        let now = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        tick(&config, now, &CancellationToken::new()).await.unwrap();
        let stored: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        assert_eq!(stored["jobs"][0]["last_status"], "delivery_failed");
        let executions = CronExecutions::open(root.clone()).unwrap();
        let execution = executions.latest("j").unwrap().unwrap();
        assert_eq!(execution.delivery_outcome.as_deref(), Some("failed"));

        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        let report = tick(
            &config,
            now + ChronoDuration::seconds(121),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            report
                .lines
                .iter()
                .any(|line| line.contains("delivery retry") && line.contains("delivered")),
            "{:?}",
            report.lines
        );
        let stored: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        assert_eq!(stored["jobs"][0]["last_status"], "ok");
        assert!(stored["jobs"][0]["last_delivery_error"].is_null());
        let execution = executions.latest("j").unwrap().unwrap();
        assert_eq!(execution.delivery_outcome.as_deref(), Some("delivered"));
        assert_eq!(sent.lock().unwrap().len(), 1);
        // Ledger retry rows are structured (not only report lines): identity, outcome and
        // incident fields are available to callers.
        let retry = report
            .delivery_retries
            .iter()
            .find(|row| row.obligation_id.starts_with("cron:"))
            .unwrap();
        assert_eq!(retry.obligation_id, format!("cron:{}:0", execution.id));
        assert_eq!(retry.execution_id.as_deref(), Some(execution.id.as_str()));
        assert_eq!(retry.job_id.as_deref(), Some("j"));
        assert!(retry.delivered);
        assert_eq!(retry.outcome, "delivered");
        // A successful run's retried result has no failure incident to book.
        assert!(retry.incident_id.is_none());
        assert!(!retry.incident_alerted);
    }

    #[tokio::test]
    async fn ledger_retry_success_marks_detected_failure_incident_alerted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let fixture = profile_with_jobs(
            &root,
            vec![json!({
                "id": "j", "name": "Flaky", "prompt": "hi", "enabled": true, "state": "scheduled",
                "deliver": "telegram:42",
                "schedule": {"kind": "interval", "minutes": 60},
                "next_run_at": "2030-01-01T10:00:00+00:00"
            })],
            &[],
        );
        std::fs::write(&fixture, r#"[{"error":"retry-boom"}]"#).unwrap();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let media = Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = SchedulerConfig::new(root.clone())
            .with_fixture(Some(fixture))
            .with_messenger(recording_messenger(fail.clone(), sent.clone(), media));
        let t0 = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let shutdown = CancellationToken::new();

        tick(&config, t0, &shutdown).await.unwrap();
        let incidents = hermes_sqlite::list_incidents(&root.join("cron"), None).unwrap();
        assert_eq!(incidents.len(), 1);
        let incident_id = incidents[0].id.clone();
        assert_eq!(incidents[0].state, "detected");
        assert!(incidents[0].alerted_at.is_none());
        assert!(sent.lock().unwrap().is_empty());
        let executions = CronExecutions::open(root.clone()).unwrap();
        let execution = executions.latest("j").unwrap().unwrap();
        assert_eq!(execution.status, "failed");
        assert_eq!(execution.delivery_outcome.as_deref(), Some("failed"));

        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        let report = tick(&config, t0 + ChronoDuration::seconds(121), &shutdown)
            .await
            .unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);
        let retry = report
            .delivery_retries
            .iter()
            .find(|row| row.execution_id.as_deref() == Some(execution.id.as_str()))
            .unwrap();
        assert!(retry.delivered);
        assert_eq!(retry.job_id.as_deref(), Some("j"));
        assert_eq!(retry.incident_id.as_deref(), Some(incident_id.as_str()));
        assert!(retry.incident_alerted);
        let incident = hermes_sqlite::get_incident(&root.join("cron"), &incident_id)
            .unwrap()
            .unwrap();
        assert_eq!(incident.state, "alerted");
        assert!(
            incident
                .alerted_at
                .as_deref()
                .unwrap()
                .starts_with("2030-01-01T10:02:01"),
            "{:?}",
            incident.alerted_at
        );
        let execution = executions.latest("j").unwrap().unwrap();
        assert_eq!(execution.delivery_outcome.as_deref(), Some("delivered"));
        let stored: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        // The failed *run* stays error; only the delivery error clears once the retry delivers.
        assert_eq!(stored["jobs"][0]["last_status"], "error");
        assert!(stored["jobs"][0]["last_delivery_error"].is_null());
    }

    #[tokio::test]
    async fn ledger_retry_success_does_not_resurrect_resolved_incident() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let fixture = profile_with_jobs(
            &root,
            vec![json!({
                "id": "r", "name": "Recovered", "prompt": "hi", "enabled": true, "state": "scheduled",
                "deliver": "telegram:42",
                "schedule": {"kind": "interval", "minutes": 60},
                "next_run_at": "2030-01-01T10:00:00+00:00"
            })],
            &[],
        );
        std::fs::write(&fixture, r#"[{"error":"resolved-boom"}]"#).unwrap();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let media = Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = SchedulerConfig::new(root.clone())
            .with_fixture(Some(fixture))
            .with_messenger(recording_messenger(fail.clone(), sent.clone(), media));
        let t0 = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let shutdown = CancellationToken::new();
        tick(&config, t0, &shutdown).await.unwrap();
        let incident = hermes_sqlite::list_incidents(&root.join("cron"), None)
            .unwrap()
            .remove(0);
        cron_incidents_cmd::record_recovery_at(&root, "r", t0);
        assert_eq!(
            hermes_sqlite::get_incident(&root.join("cron"), &incident.id)
                .unwrap()
                .unwrap()
                .state,
            "resolved"
        );

        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        let report = tick(&config, t0 + ChronoDuration::seconds(121), &shutdown)
            .await
            .unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);
        let retry = report.delivery_retries.first().unwrap();
        assert!(retry.delivered);
        assert_eq!(retry.incident_id.as_deref(), Some(incident.id.as_str()));
        assert!(!retry.incident_alerted);
        let after = hermes_sqlite::get_incident(&root.join("cron"), &incident.id)
            .unwrap()
            .unwrap();
        assert_eq!(after.state, "resolved");
        assert!(after.alerted_at.is_none());
    }

    #[tokio::test]
    async fn queued_handoff_drains_and_dead_owner_is_fenced_unknown_without_resend() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let job = |id: &str| {
            json!({
                "id": id, "name": id, "prompt": "hi", "enabled": true, "state": "scheduled",
                "deliver": "telegram:42",
                "schedule": {"kind": "interval", "minutes": 60},
                "next_run_at": "2031-01-01T10:00:00+00:00",
                "last_status": "delivery_queued",
                "last_delivery_queued": {"canonical": {"status": "pending"}},
                "canonical_completions": ["exec-queued"],
            })
        };
        let mut dead_job = job("dead");
        dead_job["canonical_completions"] = json!(["exec-dead"]);
        profile_with_jobs(&root, vec![job("queued"), dead_job], &["unused".to_owned()]);
        let executions = CronExecutions::open(root.clone()).unwrap();
        let queued_exec = executions
            .create(
                "queued",
                "scheduler",
                None,
                "proc",
                42,
                None,
                "2030-01-01T09:00:00Z",
            )
            .unwrap();
        executions
            .finish(
                &queued_exec.id,
                "proc",
                42,
                true,
                None,
                false,
                Some("queued"),
                "2030-01-01T09:00:01Z",
            )
            .unwrap();
        let dead_exec = executions
            .create(
                "dead",
                "scheduler",
                None,
                "dead-proc",
                999_999_999,
                Some(1),
                "2030-01-01T09:00:00Z",
            )
            .unwrap();
        executions
            .finish(
                &dead_exec.id,
                "dead-proc",
                999_999_999,
                true,
                None,
                false,
                Some("queued"),
                "2030-01-01T09:00:01Z",
            )
            .unwrap();
        // The stored job snapshots must reference the actual random execution ids.
        let doc: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        let mut jobs = doc["jobs"].as_array().unwrap().clone();
        jobs[0]["canonical_completions"] = json!([queued_exec.id]);
        jobs[1]["canonical_completions"] = json!([dead_exec.id]);
        std::fs::write(
            root.join("cron/jobs.json"),
            json!({"jobs": jobs}).to_string(),
        )
        .unwrap();

        let queue = DeliveryQueue::open(root.clone());
        queue
            .enqueue(
                &queued_exec.id,
                &jobs[0],
                "handoff report",
                false,
                "2030-01-01T09:00:00Z",
            )
            .unwrap();
        queue
            .enqueue(
                &dead_exec.id,
                &jobs[1],
                "never resend",
                false,
                "2030-01-01T09:00:00Z",
            )
            .unwrap();
        queue
            .claim_specific(&dead_exec.id, "dead-proc", 999_999_999, Some(1))
            .unwrap()
            .unwrap();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let media = Arc::new(std::sync::Mutex::new(Vec::new()));
        let messenger = recording_messenger(fail, sent.clone(), media);
        let fixture = root.join("fixture.json");
        let config = SchedulerConfig::new(root.clone())
            .with_fixture(Some(fixture))
            .with_messenger(messenger);
        let now = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let report = tick(&config, now, &CancellationToken::new()).await.unwrap();
        assert!(
            report
                .lines
                .iter()
                .any(|line| line.contains(&queued_exec.id) && line.contains("delivered")),
            "{:?}",
            report.lines
        );
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1, "unknown-fenced row must never be resent");
        assert_eq!(sent[0].1, "handoff report");

        let queued_row = queue.get_status(&queued_exec.id).unwrap().unwrap();
        assert_eq!(queued_row.status, DeliveryQueueStatus::Delivered);
        let dead_row = queue.get_status(&dead_exec.id).unwrap().unwrap();
        assert_eq!(dead_row.status, DeliveryQueueStatus::Unknown);

        let executions = CronExecutions::open(root.clone()).unwrap();
        assert_eq!(
            executions
                .get(&queued_exec.id)
                .unwrap()
                .unwrap()
                .delivery_outcome
                .as_deref(),
            Some("delivered")
        );
        assert_eq!(
            executions
                .get(&dead_exec.id)
                .unwrap()
                .unwrap()
                .delivery_outcome
                .as_deref(),
            Some("failed")
        );
        let stored: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        let jobs = stored["jobs"].as_array().unwrap();
        assert_eq!(jobs[0]["last_status"], "ok");
        assert!(jobs[0]["last_delivery_queued"].is_null());
        assert_eq!(jobs[1]["last_status"], "delivery_failed");
        assert!(
            jobs[1]["last_delivery_error"]
                .as_str()
                .unwrap()
                .contains("unknown")
        );
    }

    #[tokio::test]
    async fn tombstoned_execution_id_skips_resend() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let _ = profile_with_jobs(&root, vec![], &[]);
        let queue = DeliveryQueue::open_with_max_terminal(root.clone(), 1);
        for id in ["t1", "t2"] {
            queue
                .enqueue(
                    id,
                    &json!({"id": "j", "deliver": "telegram:42"}),
                    "payload",
                    false,
                    "2030-01-01T09:00:00Z",
                )
                .unwrap();
            queue
                .claim_specific(id, "proc", 42, Some(99))
                .unwrap()
                .unwrap();
            queue
                .finish(id, "proc", 42, None, false, "2030-01-01T09:00:01Z")
                .unwrap();
        }
        let tomb = queue.get_status("t1").unwrap().unwrap();
        assert!(tomb.tombstone && tomb.status == DeliveryQueueStatus::Delivered);

        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let media = Arc::new(std::sync::Mutex::new(Vec::new()));
        let messenger = recording_messenger(fail, sent.clone(), media);
        let now = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let ctx = Ctx {
            config: SchedulerConfig::new(root.clone()).with_messenger(messenger),
            root: root.clone(),
            now,
            profile_zone: None,
            model_config: ModelConfig::default(),
            config_source: String::new(),
            config_doc: Value::Null,
            claims: SqliteCronClaims::open(root.clone()).await.unwrap(),
            executions: CronExecutions::open(root.clone()).unwrap(),
            ledger: SqliteDeliveryLedger::open(root.clone()),
            router: DeliveryRouter::with_ledger(SqliteDeliveryLedger::open(root.clone())),
            queue: DeliveryQueue::open(root.clone()),
            delivery_env: DeliveryEnv::default(),
            run_budget: None,
            run_limit: 30,
        };
        let disposition = deliver_content(
            &ctx,
            "j",
            &json!({"id": "j", "deliver": "telegram:42"}),
            "j",
            "t1",
            None,
            "telegram:42",
            None,
            None,
            "payload",
            false,
            false,
            false,
        )
        .await;
        assert_eq!(disposition, Disposition::Delivered);
        assert!(
            sent.lock().unwrap().is_empty(),
            "a tombstoned execution id must never resend"
        );
        let queue = DeliveryQueue::open(root);
        assert_eq!(
            queue.get_status("t1").unwrap().unwrap().status,
            DeliveryQueueStatus::Delivered
        );
    }

    #[test]
    fn home_channels_all_inbox_bot_chat_and_origin_fallback_resolve() {
        let homes = BTreeMap::from([
            (
                "telegram".to_owned(),
                HomeChannel {
                    chat_id: "555".to_owned(),
                    thread_id: Some("9".to_owned()),
                },
            ),
            (
                "slack".to_owned(),
                HomeChannel {
                    chat_id: "C1".to_owned(),
                    thread_id: None,
                },
            ),
        ]);
        let env = DeliveryEnv {
            homes,
            order: vec!["telegram".to_owned(), "slack".to_owned()],
        };
        match resolve_delivery_with("telegram", &None, &env) {
            DeliveryMode::Targets(targets) => {
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].to_target_string(), "telegram:555:9");
            }
            _ => panic!("expected home target"),
        }
        match resolve_delivery_with("all", &None, &env) {
            DeliveryMode::Targets(targets) => {
                assert_eq!(targets.len(), 2);
                assert_eq!(targets[0].to_target_string(), "telegram:555:9");
                assert_eq!(targets[1].to_target_string(), "slack:C1");
            }
            _ => panic!("expected broadcast targets"),
        }
        match resolve_delivery_with("origin", &None, &env) {
            DeliveryMode::Targets(targets) => {
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].to_target_string(), "telegram:555:9");
            }
            _ => panic!("expected origin home fallback"),
        }
        match resolve_delivery_with("inbox, bot-chat:work", &None, &env) {
            DeliveryMode::Targets(targets) => {
                assert_eq!(targets.len(), 2);
                assert_eq!(targets[0].platform.as_str(), "inbox");
                assert_eq!(targets[1].platform.as_str(), "bot-chat");
                assert_eq!(targets[1].to_target_string(), "bot-chat:work");
            }
            _ => panic!("expected inbox and bot-chat targets"),
        }
        // `origin` with no home stays not_configured, not a failure.
        assert!(matches!(
            resolve_delivery_with("origin", &None, &DeliveryEnv::default()),
            DeliveryMode::NotConfigured
        ));
    }

    #[test]
    fn delivery_env_reads_profile_env_and_config_home_channels() {
        let source = "timezone: UTC\nplatforms:\n  telegram:\n    home_channel:\n      chat_id: '42'\n      thread_id: '7'\n";
        let lookup = |name: &str| match name {
            "SLACK_HOME_CHANNEL" => Some("C-from-env".to_owned()),
            "SLACK_HOME_CHANNEL_THREAD_ID" => Some("77".to_owned()),
            _ => None,
        };
        let env = build_delivery_env_with(source, &lookup);
        assert_eq!(env.home("slack").unwrap().chat_id, "C-from-env");
        assert_eq!(env.home("slack").unwrap().thread_id.as_deref(), Some("77"));
        assert_eq!(env.home("telegram").unwrap().chat_id, "42");
        assert_eq!(
            env.home("telegram").unwrap().thread_id.as_deref(),
            Some("7")
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "SLACK_HOME_CHANNEL=C-from-profile\n",
        )
        .unwrap();
        let loaded = build_delivery_env(dir.path(), source);
        assert_eq!(loaded.home("slack").unwrap().chat_id, "C-from-profile");
    }

    #[test]
    fn delivery_recognizes_irc_google_chat_and_ntfy_targets_and_homes() {
        assert!(platform_known("irc"));
        assert!(platform_known("google_chat"));
        assert!(platform_known("ntfy"));
        let lookup = |name: &str| match name {
            "IRC_CHANNEL" => Some("#hermes".to_owned()),
            "NTFY_TOPIC" => Some("alerts".to_owned()),
            "GOOGLE_CHAT_HOME_CHANNEL" => Some("spaces/AAAA".to_owned()),
            _ => None,
        };
        let env = build_delivery_env_with("", &lookup);
        assert_eq!(env.home("irc").unwrap().chat_id, "#hermes");
        assert_eq!(env.home("ntfy").unwrap().chat_id, "alerts");
        assert_eq!(env.home("google_chat").unwrap().chat_id, "spaces/AAAA");
        match resolve_delivery_with("irc", &None, &env) {
            DeliveryMode::Targets(targets) => {
                assert_eq!(targets[0].to_target_string(), "irc:#hermes");
            }
            _ => panic!("expected irc home target"),
        }
        match resolve_delivery_with("ntfy", &None, &env) {
            DeliveryMode::Targets(targets) => {
                assert_eq!(targets[0].to_target_string(), "ntfy:alerts");
            }
            _ => panic!("expected ntfy home target"),
        }
        match resolve_delivery_with("google_chat", &None, &env) {
            DeliveryMode::Targets(targets) => {
                assert_eq!(targets[0].to_target_string(), "google_chat:spaces/AAAA");
            }
            _ => panic!("expected google_chat home target"),
        }
    }

    #[test]
    fn media_extraction_strips_directives_and_reports_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("chart.png");
        std::fs::write(&file, "png").unwrap();
        let content = format!(
            "summary [[as_document]] MEDIA:{} and MEDIA:{}",
            file.display(),
            dir.path().join("missing.png").display()
        );
        let (cleaned, media, errors) = extract_media(&content);
        assert_eq!(cleaned, "summary   and");
        assert_eq!(media.len(), 1);
        assert_eq!(media[0], std::fs::canonicalize(&file).unwrap());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("media path policy"));
    }

    #[tokio::test]
    async fn sync_media_sender_hook_receives_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("report.txt");
        std::fs::write(&file, "attachment").unwrap();
        let fixture = profile_with_jobs(
            &root,
            vec![json!({
                "id": "j", "prompt": "hi", "enabled": true, "state": "scheduled",
                "deliver": "telegram:42",
                "schedule": {"kind": "interval", "minutes": 60},
                "next_run_at": "2030-01-01T10:00:00+00:00"
            })],
            &[format!("report MEDIA:{}", file.display())],
        );
        let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let media = Arc::new(std::sync::Mutex::new(Vec::new()));
        let bodies_sender = bodies.clone();
        let media_sender = media.clone();
        let config = SchedulerConfig::new(root.clone())
            .with_fixture(Some(fixture))
            .with_sender(move |target, body| {
                bodies_sender
                    .lock()
                    .unwrap()
                    .push((target.to_target_string(), body.to_owned()));
                DeliveryResult {
                    target: target.to_target_string(),
                    success: true,
                    message_id: Some("m".into()),
                    error: None,
                }
            })
            .with_media_sender(move |target, path| {
                media_sender
                    .lock()
                    .unwrap()
                    .push((target.to_target_string(), path.to_path_buf()));
                DeliveryResult {
                    target: target.to_target_string(),
                    success: true,
                    message_id: Some("m-media".into()),
                    error: None,
                }
            });
        let now = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        tick(&config, now, &CancellationToken::new()).await.unwrap();
        assert_eq!(bodies.lock().unwrap()[0].1, "report");
        assert_eq!(media.lock().unwrap()[0].0, "telegram:42");
        let stored: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        assert_eq!(stored["jobs"][0]["last_status"], "ok");
    }

    #[tokio::test]
    async fn failure_alerts_mark_incident_alerted_then_respect_cooldown_and_config() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let job = json!({
            "id": "j", "name": "Flaky", "prompt": "hi", "enabled": true, "state": "scheduled",
            "deliver": "telegram:42",
            "schedule": {"kind": "interval", "minutes": 60},
            "next_run_at": "2030-01-01T10:00:00+00:00"
        });
        let fixture = profile_with_jobs(&root, vec![job], &[]);
        std::fs::write(&fixture, r#"[{"error":"repeat boom"}]"#).unwrap();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let media = Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = SchedulerConfig::new(root.clone())
            .with_fixture(Some(fixture))
            .with_messenger(recording_messenger(fail, sent.clone(), media));
        let t0 = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let shutdown = CancellationToken::new();

        tick(&config, t0, &shutdown).await.unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);
        let incidents = hermes_sqlite::list_incidents(&root.join("cron"), None).unwrap();
        assert_eq!(incidents.len(), 1);
        assert_eq!(incidents[0].state, "alerted");
        assert!(
            incidents[0]
                .alerted_at
                .as_deref()
                .unwrap()
                .starts_with("2030-01-01T10:00:00")
        );
        let executions = CronExecutions::open(root.clone()).unwrap();
        assert_eq!(
            executions
                .latest("j")
                .unwrap()
                .unwrap()
                .delivery_outcome
                .as_deref(),
            Some("delivered")
        );

        // Same signature inside the six-hour cooldown: withheld, transport untouched.
        tick(&config, t0 + ChronoDuration::hours(1), &shutdown)
            .await
            .unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert_eq!(
            executions
                .latest("j")
                .unwrap()
                .unwrap()
                .delivery_outcome
                .as_deref(),
            Some("suppressed_acked")
        );
        assert!(incidents[0].error.contains("repeat boom"));

        // After the cooldown one reminder is delivered and re-stamps alerted_at.
        tick(&config, t0 + ChronoDuration::hours(7), &shutdown)
            .await
            .unwrap();
        assert_eq!(sent.lock().unwrap().len(), 2);
        let incidents = hermes_sqlite::list_incidents(&root.join("cron"), None).unwrap();
        assert!(
            incidents[0]
                .alerted_at
                .as_deref()
                .unwrap()
                .starts_with("2030-01-01T17:00:00")
        );

        // `cron.failure_repeat_alert_hours: 0` restores per-run alerts.
        std::fs::write(
            root.join("config.yaml"),
            "timezone: UTC\ncron:\n  failure_repeat_alert_hours: 0\n",
        )
        .unwrap();
        tick(&config, t0 + ChronoDuration::hours(8), &shutdown)
            .await
            .unwrap();
        assert_eq!(sent.lock().unwrap().len(), 3);

        let log = std::fs::read_to_string(root.join("logs").join("agent.log")).unwrap();
        assert!(
            log.contains("INFO cron.scheduler: Running job 'Flaky' (ID: j)"),
            "{log}"
        );
        assert!(
            log.contains("ERROR cron.scheduler: Job 'j': model failed: repeat boom"),
            "{log}"
        );
    }

    #[tokio::test]
    async fn warning_notification_policy_suppresses_failure_without_alerting_incident() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let job = json!({
            "id": "warn", "name": "Warn", "prompt": "hi", "enabled": true, "state": "scheduled",
            "deliver": "telegram:42",
            "schedule": {"kind": "interval", "minutes": 60},
            "next_run_at": "2030-01-01T10:00:00+00:00"
        });
        let fixture = profile_with_jobs(&root, vec![job], &[]);
        std::fs::write(&fixture, r#"[{"error":"quiet boom"}]"#).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "timezone: UTC\ndisplay:\n  suppress_warning_notifications: true\n",
        )
        .unwrap();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let media = Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = SchedulerConfig::new(root.clone())
            .with_fixture(Some(fixture))
            .with_messenger(recording_messenger(fail, sent.clone(), media));
        let t0 = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let shutdown = CancellationToken::new();

        tick(&config, t0, &shutdown).await.unwrap();
        let executions = CronExecutions::open(root.clone()).unwrap();
        let execution = executions.latest("warn").unwrap().unwrap();
        assert_eq!(execution.delivery_outcome.as_deref(), Some("suppressed"));
        assert!(sent.lock().unwrap().is_empty());
        let incidents = hermes_sqlite::list_incidents(&root.join("cron"), None).unwrap();
        assert_eq!(incidents.len(), 1);
        assert_eq!(incidents[0].state, "detected");
        assert!(incidents[0].alerted_at.is_none());
        let queue = DeliveryQueue::open(root.clone());
        assert_eq!(
            queue.get_status(&execution.id).unwrap().unwrap().status,
            DeliveryQueueStatus::Suppressed
        );

        // A per-platform override re-enables warnings on Telegram and alerts normally.
        std::fs::write(
            root.join("config.yaml"),
            "timezone: UTC\ndisplay:\n  suppress_warning_notifications: true\n  platforms:\n    telegram:\n      suppress_warning_notifications: false\n",
        )
        .unwrap();
        tick(&config, t0 + ChronoDuration::hours(1), &shutdown)
            .await
            .unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);
        let incidents = hermes_sqlite::list_incidents(&root.join("cron"), None).unwrap();
        assert_eq!(incidents[0].state, "alerted");
    }

    #[tokio::test]
    async fn queued_failure_handoff_marks_incident_alerted_only_when_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let job = json!({
            "id": "handoff", "name": "Handoff", "prompt": "hi", "enabled": true,
            "state": "scheduled", "deliver": "telegram:42",
            "schedule": {"kind": "interval", "minutes": 60},
            "next_run_at": "2031-01-01T10:00:00+00:00",
            "last_status": "error",
            "last_delivery_queued": {"canonical": {"status": "pending"}},
            "canonical_completions": ["placeholder"]
        });
        let _fixture = profile_with_jobs(&root, vec![job], &["unused".to_owned()]);
        let t0 = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let queue = DeliveryQueue::open(root.clone());
        let executions = CronExecutions::open(root.clone()).unwrap();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let media = Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = SchedulerConfig::new(root.clone()).with_messenger(recording_messenger(
            fail,
            sent.clone(),
            media,
        ));
        let shutdown = CancellationToken::new();

        // Delivered failure handoff: the drain leaves the incident alerted.
        let exec1 = executions
            .create(
                "handoff",
                "worker",
                None,
                "proc",
                42,
                None,
                "2030-01-01T09:00:00Z",
            )
            .unwrap();
        executions
            .finish(
                &exec1.id,
                "proc",
                42,
                false,
                Some("boom"),
                false,
                Some("queued"),
                "2030-01-01T09:00:01Z",
            )
            .unwrap();
        let (_, incident1) =
            cron_incidents_cmd::record_failure_at(&root, "handoff", "boom", t0, 6.0);
        let incident1 = incident1.unwrap();
        let mut snapshot1: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        snapshot1["jobs"][0]["canonical_completions"] = json!([exec1.id]);
        std::fs::write(
            root.join("cron/jobs.json"),
            serde_json::to_vec(&snapshot1).unwrap(),
        )
        .unwrap();
        let mut snapshot1 = snapshot1["jobs"][0].clone();
        snapshot1["_failure_incident_id"] = json!(incident1);
        queue
            .enqueue(
                &exec1.id,
                &snapshot1,
                "failure ping",
                true,
                "2030-01-01T09:00:00Z",
            )
            .unwrap();
        tick(&config, t0, &shutdown).await.unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert_eq!(sent.lock().unwrap()[0].1, "failure ping");
        assert_eq!(
            queue.get_status(&exec1.id).unwrap().unwrap().status,
            DeliveryQueueStatus::Delivered
        );
        assert_eq!(
            hermes_sqlite::get_incident(&root.join("cron"), &incident1)
                .unwrap()
                .unwrap()
                .state,
            "alerted"
        );

        // Drain-time warning suppression settles the row suppressed and leaves the new incident
        // detected (never booked alerted because nothing left the process).
        let exec2 = executions
            .create(
                "handoff",
                "worker",
                None,
                "proc",
                42,
                None,
                "2030-01-01T09:30:00Z",
            )
            .unwrap();
        executions
            .finish(
                &exec2.id,
                "proc",
                42,
                false,
                Some("other boom"),
                false,
                Some("queued"),
                "2030-01-01T09:30:01Z",
            )
            .unwrap();
        let (_, incident2) =
            cron_incidents_cmd::record_failure_at(&root, "handoff", "other boom", t0, 6.0);
        let incident2 = incident2.unwrap();
        snapshot1["canonical_completions"] = json!([exec2.id]);
        std::fs::write(
            root.join("cron/jobs.json"),
            json!({"jobs": [snapshot1]}).to_string(),
        )
        .unwrap();
        let mut snapshot2 = snapshot1.clone();
        snapshot2["_failure_incident_id"] = json!(incident2);
        queue
            .enqueue(
                &exec2.id,
                &snapshot2,
                "suppressed ping",
                true,
                "2030-01-01T09:30:00Z",
            )
            .unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "timezone: UTC\ndisplay:\n  suppress_warning_notifications: true\n",
        )
        .unwrap();
        tick(&config, t0 + ChronoDuration::hours(1), &shutdown)
            .await
            .unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert_eq!(
            queue.get_status(&exec2.id).unwrap().unwrap().status,
            DeliveryQueueStatus::Suppressed
        );
        assert_eq!(
            hermes_sqlite::get_incident(&root.join("cron"), &incident2)
                .unwrap()
                .unwrap()
                .state,
            "detected"
        );
        let log = std::fs::read_to_string(root.join("logs").join("agent.log")).unwrap();
        assert!(
            log.contains(&format!(
                "INFO cron.delivery_queue: delivery queue {}: delivered",
                exec1.id
            )),
            "{log}"
        );
    }

    #[tokio::test]
    async fn failed_failure_alert_keeps_incident_detected_until_transport_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let job = json!({
            "id": "transport", "name": "Transport", "prompt": "hi", "enabled": true,
            "state": "scheduled", "deliver": "telegram:42",
            "schedule": {"kind": "interval", "minutes": 60},
            "next_run_at": "2030-01-01T10:00:00+00:00"
        });
        let fixture = profile_with_jobs(&root, vec![job], &[]);
        std::fs::write(&fixture, r#"[{"error":"ping boom"}]"#).unwrap();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (fail_sender, attempts_sender) = (fail.clone(), attempts.clone());
        let config = SchedulerConfig::new(root.clone())
            .with_fixture(Some(fixture))
            .with_sender(move |target, _content| {
                attempts_sender.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let failed = fail_sender.load(std::sync::atomic::Ordering::SeqCst);
                DeliveryResult {
                    target: target.to_target_string(),
                    success: !failed,
                    message_id: None,
                    error: failed.then_some("transport down".to_owned()),
                }
            });
        let t0 = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let shutdown = CancellationToken::new();

        tick(&config, t0, &shutdown).await.unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            hermes_sqlite::list_incidents(&root.join("cron"), None).unwrap()[0].state,
            "detected"
        );
        let executions = CronExecutions::open(root.clone()).unwrap();
        assert_eq!(
            executions
                .latest("transport")
                .unwrap()
                .unwrap()
                .delivery_outcome
                .as_deref(),
            Some("failed")
        );

        // Next failing run retries the alert ledger row first: the delivered retry notice books
        // the incident alerted, so the same tick's per-run notice is inside the repeat cooldown
        // and withheld (no duplicate ping).
        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        let report = tick(&config, t0 + ChronoDuration::hours(1), &shutdown)
            .await
            .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        let retry = report.delivery_retries.first().unwrap();
        assert!(retry.delivered);
        assert!(retry.incident_alerted);
        let incidents = hermes_sqlite::list_incidents(&root.join("cron"), None).unwrap();
        assert_eq!(incidents.len(), 1);
        assert_eq!(incidents[0].state, "alerted");
    }

    #[tokio::test]
    async fn mixed_warning_policy_delivers_only_to_allowed_targets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let job = json!({
            "id": "mixed", "name": "Mixed", "prompt": "hi", "enabled": true,
            "state": "scheduled", "deliver": "slack:muted,telegram:allowed",
            "schedule": {"kind": "interval", "minutes": 60},
            "next_run_at": "2030-01-01T10:00:00+00:00"
        });
        let fixture = profile_with_jobs(&root, vec![job], &[]);
        std::fs::write(&fixture, r#"[{"error":"mixed boom"}]"#).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "timezone: UTC\ndisplay:\n  suppress_warning_notifications: true\n  platforms:\n    telegram:\n      suppress_warning_notifications: false\n",
        )
        .unwrap();
        let targets = Arc::new(std::sync::Mutex::new(Vec::new()));
        let targets_sender = targets.clone();
        let config = SchedulerConfig::new(root.clone())
            .with_fixture(Some(fixture))
            .with_sender(move |target, _content| {
                targets_sender
                    .lock()
                    .unwrap()
                    .push(target.to_target_string());
                DeliveryResult {
                    target: target.to_target_string(),
                    success: true,
                    message_id: None,
                    error: None,
                }
            });
        let t0 = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        tick(&config, t0, &CancellationToken::new()).await.unwrap();
        assert_eq!(
            *targets.lock().unwrap(),
            vec!["telegram:allowed".to_owned()]
        );
        assert_eq!(
            hermes_sqlite::list_incidents(&root.join("cron"), None).unwrap()[0].state,
            "alerted"
        );
    }

    #[tokio::test]
    async fn execute_job_for_event_claims_runs_with_transient_context() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::write(root.join("config.yaml"), "timezone: UTC\n").unwrap();
        std::fs::write(
            root.join("cron/jobs.json"),
            json!({"jobs": [{
                "id": "job-event",
                "name": "sweeper",
                "prompt": "Review the queue",
                "enabled": true,
                "state": "scheduled",
                "deliver": "log",
                "schedule": {"kind": "interval", "minutes": 60},
                "next_run_at": "2030-01-01T00:00:00+00:00"
            }]})
            .to_string(),
        )
        .unwrap();
        let fixture = root.join("fixture.json");
        std::fs::write(&fixture, r#"[{"reply":{"type":"text","chunks":["done"]}}]"#).unwrap();
        let config = SchedulerConfig::new(root.to_path_buf())
            .with_fixture(Some(fixture))
            .with_sender(|_target, _content| DeliveryResult {
                target: "local".to_owned(),
                success: true,
                message_id: None,
                error: None,
            });
        let outcome = execute_job_for_event(
            &config,
            "sweeper",
            Some("This run was triggered by webhook event 'push' on route 'r'."),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            hermes_gateway::webhook::cron::CronTriggerOutcome::Executed
        );
        let stored: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        let job = &stored["jobs"][0];
        assert!(job.get("last_run_at").is_some());
        assert_eq!(job["last_status"], "ok");
        assert!(job.get("manual_run_prompt").is_none());
        // The original future schedule is restored after the manual event fire.
        assert_eq!(job["next_run_at"], "2030-01-01T00:00:00+00:00");
        // The archived run document carries the transient event context.
        let outputs = std::fs::read_dir(root.join("cron/output/job-event")).unwrap();
        let text = outputs
            .filter_map(|entry| entry.ok())
            .map(|entry| std::fs::read_to_string(entry.path()).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Review the queue"), "{text}");
        let missing = execute_job_for_event(&config, "missing", None)
            .await
            .unwrap();
        assert_eq!(
            missing,
            hermes_gateway::webhook::cron::CronTriggerOutcome::NotFound
        );
    }

    struct DesktopFakeTick {
        calls: Arc<AtomicUsize>,
    }

    impl hermes_gateway::cron_ticker::CronTick for DesktopFakeTick {
        fn tick(
            &self,
            _now: DateTime<Utc>,
            _shutdown: CancellationToken,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = std::result::Result<Vec<String>, String>> + Send>,
        > {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    #[tokio::test]
    async fn desktop_ticker_fallback_seam_enumerates_and_ticks_local_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("home");
        let coder = state.join("profiles/coder");
        std::fs::create_dir_all(&coder).unwrap();
        std::fs::write(state.join("config.yaml"), "").unwrap();
        std::fs::write(coder.join("config.yaml"), "").unwrap();

        let homes = desktop_ticker_homes(&state, "default", &state);
        let names: Vec<&str> = homes.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, vec!["default", "coder"]);
        let missing = dir.path().join("missing_home");
        assert_eq!(
            desktop_ticker_homes(&missing, "custom", &missing),
            vec![("custom".to_owned(), missing)]
        );

        let default_calls = Arc::new(AtomicUsize::new(0));
        let coder_calls = Arc::new(AtomicUsize::new(0));
        let tick_for: hermes_gateway::cron_ticker::ProfileTickFactory = Arc::new({
            let default_calls = default_calls.clone();
            let coder_calls = coder_calls.clone();
            let coder = coder.clone();
            move |name, home| {
                let calls = if name == "coder" || home == coder {
                    coder_calls.clone()
                } else {
                    default_calls.clone()
                };
                Arc::new(DesktopFakeTick { calls })
            }
        });
        let shutdown = CancellationToken::new();
        let handle = spawn_desktop_ticker_fallback(
            state.clone(),
            "default".to_owned(),
            state.clone(),
            Duration::from_secs(3600),
            shutdown.clone(),
            tick_for,
            hermes_gateway::cron_ticker::TickerHooks::default(),
        );
        for _ in 0..2000 {
            if default_calls.load(std::sync::atomic::Ordering::SeqCst) > 0
                && coder_calls.load(std::sync::atomic::Ordering::SeqCst) > 0
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(default_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(coder_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        shutdown.cancel();
        handle.await.unwrap();
        assert!(state.join("cron/ticker_heartbeat").is_file());
        assert!(coder.join("cron/ticker_heartbeat").is_file());
    }

    #[tokio::test]
    async fn profile_run_elsewhere_marker_skips_tick_and_desktop_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("home");
        let coder = state.join("profiles/coder");
        std::fs::create_dir_all(&coder).unwrap();
        std::fs::write(state.join("config.yaml"), "timezone: UTC\n").unwrap();
        std::fs::write(coder.join("config.yaml"), "timezone: UTC\n").unwrap();
        hermes_config::profiles_run_elsewhere::mark_profile_run_elsewhere(
            &state,
            "coder",
            "sandbox-plugin",
        )
        .unwrap();
        let homes = desktop_ticker_homes(&state, "default", &state);
        assert_eq!(
            homes.into_iter().map(|(name, _)| name).collect::<Vec<_>>(),
            vec!["default"]
        );
        let gate = desktop_ticker_gate();
        assert!(!gate("coder", &coder));

        let now = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let report = tick(
            &SchedulerConfig::new(coder.clone()),
            now,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            report
                .lines
                .iter()
                .any(|line| line.contains("runs elsewhere") && line.contains("sandbox-plugin")),
            "{:?}",
            report.lines
        );
        assert!(!coder.join("cron/executions.db").exists());

        // Marking the launch home itself removes the desktop single-store fallback too.
        hermes_config::profiles_run_elsewhere::mark_profile_run_elsewhere(
            &state,
            "default",
            "sandbox-plugin",
        )
        .unwrap();
        assert!(desktop_ticker_homes(&state, "default", &state).is_empty());
        let missing = dir.path().join("missing");
        hermes_config::profiles_run_elsewhere::mark_profile_run_elsewhere(
            &missing,
            "default",
            "sandbox-plugin",
        )
        .unwrap();
        assert!(desktop_ticker_homes(&missing, "custom", &missing).is_empty());
    }

    #[tokio::test]
    async fn daemon_queue_watch_drains_changed_queue_without_ticking_due_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let next = "2030-01-01T10:00:00+00:00";
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::write(root.join("config.yaml"), "timezone: UTC\n").unwrap();
        std::fs::write(
            root.join("cron/jobs.json"),
            json!({"jobs": [{
                "id": "j", "prompt": "hi", "enabled": true, "state": "scheduled",
                "deliver": "telegram:42",
                "schedule": {"kind": "interval", "minutes": 60},
                "next_run_at": next,
                "last_status": "delivery_queued",
                "last_delivery_queued": {"canonical": {"status": "pending"}},
                "canonical_completions": ["exec-1"]
            }]})
            .to_string(),
        )
        .unwrap();
        let executions = CronExecutions::open(root.clone()).unwrap();
        let execution = executions
            .create(
                "j",
                "worker",
                None,
                "proc",
                42,
                None,
                "2030-01-01T09:00:00Z",
            )
            .unwrap();
        executions
            .finish(
                &execution.id,
                "proc",
                42,
                true,
                None,
                false,
                Some("queued"),
                "2030-01-01T09:00:01Z",
            )
            .unwrap();
        std::fs::write(
            root.join("cron/jobs.json"),
            json!({"jobs": [{
                "id": "j", "prompt": "hi", "enabled": true, "state": "scheduled",
                "deliver": "telegram:42",
                "schedule": {"kind": "interval", "minutes": 60},
                "next_run_at": next,
                "last_status": "delivery_queued",
                "last_delivery_queued": {"canonical": {"status": "pending"}},
                "canonical_completions": [execution.id]
            }]})
            .to_string(),
        )
        .unwrap();
        let mut watch = hermes_gateway::cron_ticker::DeliveryQueueWatch::new(&root);
        assert!(!watch.changed());
        let queue = DeliveryQueue::open(root.clone());
        queue
            .enqueue(
                &execution.id,
                &json!({"id": "j", "name": "J", "deliver": "telegram:42"}),
                "watched payload",
                false,
                "2030-01-01T09:59:00Z",
            )
            .unwrap();
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sent_sender = sent.clone();
        let config = SchedulerConfig::new(root.clone()).with_sender(move |target, body| {
            sent_sender
                .lock()
                .unwrap()
                .push((target.to_target_string(), body.to_owned()));
            DeliveryResult {
                target: target.to_target_string(),
                success: true,
                message_id: Some("m1".to_owned()),
                error: None,
            }
        });
        let now = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let lines = drain_daemon_queue_watch(&config, &mut watch, now, &CancellationToken::new())
            .await
            .unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains(&execution.id) && line.contains("delivered")),
            "{lines:?}"
        );
        assert_eq!(
            *sent.lock().unwrap(),
            vec![("telegram:42".to_owned(), "watched payload".to_owned())]
        );
        assert_eq!(
            queue.get_status(&execution.id).unwrap().unwrap().status,
            DeliveryQueueStatus::Delivered
        );
        let stored: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        assert_eq!(stored["jobs"][0]["next_run_at"], next);
        assert!(stored["jobs"][0]["last_delivery_queued"].is_null());
        // Queue drain itself moved the stamp once; an unchanged close pass is a no-op.
        let _ = watch.changed();
        assert!(
            drain_daemon_queue_watch(&config, &mut watch, now, &CancellationToken::new())
                .await
                .unwrap()
                .is_empty()
        );
    }
}
