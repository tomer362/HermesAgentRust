//! Explicit prompt-only execution. JSON is read-only; SQLite fences Rust runs.
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use clap::ValueEnum;
use hermes_config::model::{ModelConfig, ReasoningConfig, parse_reasoning_effort_value};
use hermes_contracts::SessionId;
use hermes_runtime::{Session, TurnInput, TurnLimits, run_turn_with_policy};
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

/// Upstream `resolve_job_ref`: exact ID, then case-insensitive name; ambiguous names error.
fn lookup(root: &std::path::Path, reference: &str) -> Result<Value> {
    cron_list::resolve_job(root, reference)?
        .with_context(|| format!("Job with ID or name '{reference}' not found"))
}

/// The occurrence `cron outcome` inspects by default: the job's newest recorded attempt, else the
/// stored `next_run_at`.
fn occurrence(root: &std::path::Path, value: &Value) -> Result<String> {
    if let Some(id) = value.get("id").and_then(Value::as_str)
        && let Some(latest) = hermes_sqlite::cron_run_history(root, Some(id), 1)
            .map_err(adapter)?
            .into_iter()
            .next()
    {
        return Ok(latest.occurrence);
    }
    let next = value
        .get("next_run_at")
        .and_then(Value::as_str)
        .context("job has no recorded attempt or next_run_at; supply --occurrence")?;
    Ok(DateTime::parse_from_rfc3339(next)
        .context("next_run_at must include an offset")?
        .with_timezone(&Utc)
        .to_rfc3339())
}

/// Fields the Rust scheduler understands. Anything else is refused rather than silently
/// dropped; `cron create` writes most of these as null/empty defaults.
pub(crate) const KNOWN_FIELDS: &[&str] = &[
    "id",
    "name",
    "prompt",
    "enabled",
    "state",
    "paused_at",
    "paused_reason",
    "schedule",
    "schedule_display",
    "next_run_at",
    "last_run_at",
    "created_at",
    "updated_at",
    "catch_up",
    "grace_minutes",
    "repeat",
    "failure_streak",
    "last_status",
    "last_error",
    "last_failure",
    "last_run_silent",
    "last_dispatch",
    "deliver",
    "timezone",
    // Written by `cron create`; execution-affecting ones are checked by `require_prompt_only`.
    "skills",
    "skill",
    "model",
    "provider",
    "base_url",
    "script",
    "no_agent",
    "monitor_script",
    "monitor_url",
    "monitor_state",
    "context_from",
    "origin",
    "enabled_toolsets",
    "workdir",
    "interpreter",
    "wrap_response",
    "failure_deliver",
    "reasoning_effort",
    "last_delivery_error",
    "last_delivery_unverified",
    "last_delivery_queued",
    "last_fire_error",
    "pending_slot",
    "manual_run_at",
    "canonical_completions",
];

fn is_blank(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.trim().is_empty(),
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::Bool(flag)) => !flag,
        Some(_) => false,
    }
}

/// The Rust scheduler runs prompt-only jobs. `cron create` writes `no_agent: false`,
/// `skills: []` and null pins for such jobs, which are accepted; any non-default
/// execution-affecting field is refused with a message naming the field and the fix.
pub(crate) fn require_prompt_only(object: &serde_json::Map<String, Value>) -> Result<()> {
    for key in object.keys() {
        ensure!(
            KNOWN_FIELDS.contains(&key.as_str()) || object[key].is_null(),
            "unsupported job field: {key}"
        );
    }
    let refuse = |key: &str, what: &str, fix: &str| -> Result<()> {
        ensure!(
            is_blank(object.get(key)),
            "job {what}, which the Rust scheduler cannot run (it runs prompt-only jobs); {fix}"
        );
        Ok(())
    };
    refuse(
        "skills",
        "attaches skills",
        "detach them with `hermes cron edit <job> --clear-skills`",
    )?;
    refuse(
        "skill",
        "attaches a skill",
        "detach it with `hermes cron edit <job> --clear-skills`",
    )?;
    refuse(
        "script",
        "runs a script",
        "clear it with `hermes cron edit <job> --script ''`",
    )?;
    refuse(
        "no_agent",
        "is a no-agent script job",
        "switch it with `hermes cron edit <job> --agent`",
    )?;
    refuse(
        "monitor_script",
        "has a monitor script",
        "clear it with `hermes cron edit <job> --monitor-script ''`",
    )?;
    refuse(
        "monitor_url",
        "has a monitor URL",
        "clear it with `hermes cron edit <job> --monitor-url ''`",
    )?;
    refuse(
        "context_from",
        "uses context_from/continuity",
        "turn it off with `hermes cron edit <job> --no-continuity`",
    )?;
    refuse(
        "model",
        "pins a model",
        "release it with `hermes cron edit <job> --unpin`",
    )?;
    refuse(
        "provider",
        "pins a provider",
        "release it with `hermes cron edit <job> --unpin`",
    )?;
    refuse(
        "base_url",
        "pins a base URL",
        "it can only be cleared by editing jobs.json",
    )?;
    refuse(
        "workdir",
        "sets a workdir",
        "clear it with `hermes cron edit <job> --workdir ''`",
    )?;
    refuse(
        "interpreter",
        "sets an interpreter",
        "clear it with `hermes cron edit <job> --interpreter ''`",
    )?;
    refuse(
        "reasoning_effort",
        "pins a reasoning effort",
        "clear it with `hermes cron edit <job> --reasoning-effort ''`",
    )?;
    ensure!(
        object.get("enabled_toolsets").is_none_or(Value::is_null),
        "job restricts enabled_toolsets, which the Rust scheduler cannot honor"
    );
    ensure!(
        object
            .get("failure_deliver")
            .is_none_or(|v| v.is_null() || matches!(v.as_str(), Some("" | "local"))),
        "unsupported job field: failure_deliver"
    );
    ensure!(
        object
            .get("deliver")
            .is_none_or(|v| v.is_null() || v.as_str() == Some("local")),
        "unsupported job field: deliver"
    );
    Ok(())
}

pub(crate) fn adapter(error: hermes_runtime::AdapterError) -> anyhow::Error {
    anyhow::Error::from_boxed(error)
}

/// Per-job model route pins accepted by the scheduler daemon (`cron/jobs.py` job fields).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ModelPins {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub reasoning_effort: Option<String>,
}

/// Apply job pins over the profile config (`per-job pin > cron.model[_provider] > profile`).
/// Returns the effective config and the parsed reasoning pin when one is valid; an unparseable
/// stored pin is ignored so config resolution still applies (upstream warns and falls back).
pub(crate) fn apply_model_pins(
    config: &ModelConfig,
    pins: &ModelPins,
) -> (ModelConfig, Option<ReasoningConfig>) {
    let mut effective = config.clone();
    if let Some(model) = pins
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        effective.model = Some(model.to_owned());
    } else if let Some(model) = config
        .cron_model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        effective.model = Some(model.to_owned());
    }
    if let Some(provider) = pins
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        effective.provider = Some(provider.to_owned());
    } else if let Some(provider) = config
        .cron_model_provider
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        effective.provider = Some(provider.to_owned());
    }
    if let Some(base_url) = pins
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        effective.base_url = Some(base_url.to_owned());
    }
    let reasoning = pins
        .reasoning_effort
        .as_deref()
        .and_then(parse_reasoning_effort_value);
    (effective, reasoning)
}

pub(crate) fn build_model_with_pins(
    root: &std::path::Path,
    config: &ModelConfig,
    tools: &mut Tools,
    fixture: Option<&std::path::Path>,
    pins: &ModelPins,
) -> Result<ChatModel> {
    if let Some(path) = fixture {
        return Ok(ChatModel::Fixture(FixtureModel::open(path)?));
    }
    let (config, pinned_reasoning) = apply_model_pins(config, pins);
    let custom = crate::providers::main_route_for_profile(
        Some(root),
        &config,
        pins.base_url.as_deref(),
        None,
    );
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
    let reasoning = pinned_reasoning.or_else(|| config.reasoning_for_model(&model));
    let provider = custom
        .as_ref()
        .map(|route| route.provider.clone())
        .or_else(|| {
            config
                .provider
                .clone()
                .filter(|name| !name.eq_ignore_ascii_case("auto"))
        });
    tools.set_prompt_identity(hermes_tools::PromptIdentity::new(
        Some(model.clone()),
        provider,
        "cron",
    ));
    let mode = match &custom {
        Some(route) => route.mode,
        None => ApiMode::resolve_for(
            config.provider.as_deref(),
            None,
            config.api_mode.as_deref(),
            base_url,
            config.model.as_deref(),
        )?,
    };
    let definitions = tools.definitions()?;
    let soul = profiles::read_soul(root)?;
    let static_prefix = tools.static_system_prefix(soul.as_deref());
    let system = tools.system_prompt(soul);
    let main_model_name = model.clone();
    let provider_name = custom
        .as_ref()
        .map(|route| route.provider.clone())
        .or_else(|| {
            config
                .provider
                .clone()
                .filter(|name| !name.eq_ignore_ascii_case("auto"))
        });
    let built = crate::providers::build(crate::providers::Build {
        base_url,
        model,
        mode,
        stream: false,
        definitions,
        session_system_prompt: system.clone(),
        system_prompt: system,
        static_system_prefix: static_prefix,
        provider: provider_name.as_deref(),
        session_source: Some("cron"),
        custom_providers: Some(&config.custom_providers),
        cache_ttl: config.cache_ttl,
        route_ttl_ceilings: &config.route_ttl_ceilings,
        reasoning,
    })?
    .with_native_options(&config.native)
    .with_default_headers(&config.default_headers)?;
    let built = match &custom {
        Some(route) => crate::providers::finish(built, route)?,
        None => built,
    };
    let pool_key =
        hermes_providers::pool::route_pool_key(config.provider.as_deref(), custom.as_ref());
    let built = built.with_pool(hermes_providers::pool::lease(root, pool_key.as_deref()))?;
    Ok(crate::auxiliary::apply_for_native_with_headers(
        root,
        None,
        built,
        &main_model_name,
        &config.compression,
        &config.custom_providers,
        &config.native,
        &config.default_headers,
    ))
}

pub(crate) fn build_model(
    root: &std::path::Path,
    config: &ModelConfig,
    tools: &mut Tools,
    fixture: Option<&std::path::Path>,
) -> Result<ChatModel> {
    build_model_with_pins(root, config, tools, fixture, &ModelPins::default())
}

/// Run one prompt turn under an already-held claim. The outer error means the turn never
/// dispatched (claim released) or the claim was lost; the inner result is the turn outcome,
/// already recorded on the claim.
/// Prepend the job's durable notepad to its prompt, or leave the prompt byte-identical when empty.
pub(crate) fn notepad_prompt(root: &Path, job_id: &str, prompt: String) -> String {
    let Ok(notepad) = hermes_sqlite::CronNotepad::open(root) else {
        return prompt;
    };
    let Ok(notes) = notepad.list(job_id) else {
        return prompt;
    };
    if notes.is_empty() {
        return prompt;
    }
    let mut section = format!(
        "## Job notepad (persistent across runs)\nThis durable scratchpad survives between scheduled runs of this job. Update it via the CLI, e.g.:\n`hermes cron notepad {job_id} set <key> <value>` (also: get/delete/list; `hermes cron notepad {job_id} delete <key>` removes an entry).\n\n"
    );
    for note in notes {
        section.push_str(&format!("- {}: {}\n", note.key, note.value));
    }
    section.push('\n');
    format!("{section}{prompt}")
}

pub(crate) async fn execute_claimed(
    root: PathBuf,
    claims: &SqliteCronClaims,
    claim: &hermes_sqlite::CronClaim,
    model: &mut ChatModel,
    tools: &Tools,
    config: &ModelConfig,
    prompt: String,
) -> Result<Result<String>> {
    // The job's durable notepad is injected ahead of its prompt (cron/scheduler_prompt.py:356).
    let prompt = notepad_prompt(&root, &claim.job_id, prompt);
    execute_claimed_prepared(root, claims, claim, model, tools, config, prompt).await
}

/// Run one prompt turn under an already-held claim with a fully assembled prompt (the scheduler
/// injects notepad, skills and script context itself). The notepad is not prepended again.
pub(crate) async fn execute_claimed_prepared(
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
    // Persist the prompt and tools[] pin this run sends, as upstream does for every session it
    // builds one for.
    if let Some(prompt) = model.system_prompt() {
        hermes_sqlite::pin_system_prompt(root.clone(), session.id().clone(), prompt.to_owned())
            .await
            .map_err(adapter)?;
    }
    let pin = serde_json::json!({
        "version": hermes_tools::TOOL_PIN_VERSION,
        "tools": tools.definitions()?,
    });
    hermes_sqlite::pin_session_tool_pin(root.clone(), session.id().clone(), pin)
        .await
        .map_err(adapter)?;
    let (tx, mut rx) = mpsc::channel(32);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    // `hermes cron cancel` releases this exact claim and records a terminal `cancelled` outcome
    // (hermes_sqlite::SqliteCronClaims::cancel); the watcher turns that into a live interrupt.
    let cancel = CancellationToken::new();
    let watcher = {
        let (claims, claim, cancel) = (claims.clone(), claim.clone(), cancel.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                match claims.get(&claim.job_id).await {
                    Ok(Some(current)) if current.token == claim.token => {}
                    Ok(_) => {
                        cancel.cancel();
                        return;
                    }
                    Err(_) => {}
                }
            }
        })
    };
    let policy = hermes_runtime::reliability::ReliabilityPolicy::legacy()
        .with_reasoning_redactor(hermes_tools::redact::reasoning_redactor_for_profile(&root));
    let result = run_turn_with_policy(
        &mut session,
        model,
        tools,
        TurnInput::New(prompt),
        tx,
        cancel.clone(),
        TurnLimits {
            max_model_calls: config.max_turns.unwrap_or(32),
            timeout: Duration::from_secs(60),
            compaction: None,
            max_input_tokens: None,
        },
        policy,
    )
    .await;
    watcher.abort();
    drain.await?;
    let outcome = if result.is_ok() {
        CronOutcome::Succeeded
    } else {
        CronOutcome::Failed
    };
    if !claims.finish(claim, outcome).await.map_err(adapter)? {
        // The claim is gone: a token-fenced cancel owns the terminal outcome.
        if claims
            .outcome(&claim.job_id, &claim.occurrence)
            .await
            .map_err(adapter)?
            == Some(CronOutcome::Cancelled)
        {
            return Ok(Err(anyhow::Error::new(Cancelled)));
        }
        bail!("claim lost before completion; inspect session and claim");
    }
    Ok(result
        .map(|completed| completed.response)
        .map_err(anyhow::Error::from))
}

/// The run was stopped by `hermes cron cancel`; not a failure.
#[derive(Debug)]
pub(crate) struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("run cancelled")
    }
}

impl std::error::Error for Cancelled {}

pub async fn status(root: PathBuf, id: &str, explicit: Option<&str>) -> Result<()> {
    let occurrence = match explicit {
        Some(value) => DateTime::parse_from_rfc3339(value)
            .context("occurrence must include an offset")?
            .with_timezone(&Utc)
            .to_rfc3339(),
        None => occurrence(&root, &lookup(&root, id)?)?,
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

#[cfg(test)]
mod notepad_tests {
    use super::*;

    #[test]
    fn model_pins_override_profile_and_fall_back_to_cron_defaults() {
        let config = hermes_config::model::ModelConfig::parse(
            "model:\n  default: main-model\n  provider: openrouter\n  base_url: https://openrouter.ai/api/v1\ncron:\n  model: cron-default\n  model_provider: openrouter\nagent:\n  reasoning_effort: low\n",
        )
        .unwrap();
        let pinned = apply_model_pins(
            &config,
            &ModelPins {
                model: Some("pinned-model".into()),
                provider: Some("custombox".into()),
                base_url: Some("https://box.example/v1".into()),
                reasoning_effort: Some("high".into()),
            },
        )
        .0;
        assert_eq!(pinned.model.as_deref(), Some("pinned-model"));
        assert_eq!(pinned.provider.as_deref(), Some("custombox"));
        assert_eq!(pinned.base_url.as_deref(), Some("https://box.example/v1"));
        let (_, reasoning) = apply_model_pins(
            &config,
            &ModelPins {
                reasoning_effort: Some("high".into()),
                ..ModelPins::default()
            },
        );
        assert_eq!(
            reasoning,
            Some(hermes_config::model::ReasoningConfig::Effort("high".into()))
        );
        let (defaults, no_reasoning) = apply_model_pins(&config, &ModelPins::default());
        assert_eq!(defaults.model.as_deref(), Some("cron-default"));
        assert_eq!(defaults.provider.as_deref(), Some("openrouter"));
        assert_eq!(no_reasoning, None);
        let (_, invalid) = apply_model_pins(
            &config,
            &ModelPins {
                reasoning_effort: Some("bogus".into()),
                ..ModelPins::default()
            },
        );
        assert_eq!(invalid, None, "invalid pin falls back to config resolution");
    }

    #[test]
    fn prepends_non_empty_notepads_and_leaves_empty_ones_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(notepad_prompt(root, "job", "hello".to_owned()), "hello");
        let notepad = hermes_sqlite::CronNotepad::open(root).unwrap();
        notepad.set("job", "cursor", "42").unwrap();
        notepad.set("job", "state", "ready").unwrap();
        let prompt = notepad_prompt(root, "job", "hello".to_owned());
        assert!(prompt.starts_with("## Job notepad (persistent across runs)"));
        assert!(prompt.contains("- cursor: 42"));
        assert!(prompt.contains("- state: ready"));
        assert!(prompt.ends_with("hello"));
        assert_eq!(notepad_prompt(root, "other", "hello".to_owned()), "hello");
    }
}
