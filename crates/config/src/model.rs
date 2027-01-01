use std::collections::BTreeMap;
use std::io;
use std::sync::OnceLock;

use saphyr::{Scalar, Yaml};

use crate::yaml::{document_for, field, scalar};

/// Parsed `agent.reasoning_effort` (`hermes_constants.parse_reasoning_effort`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReasoningConfig {
    Disabled,
    Effort(String),
}

const VALID_EFFORTS: [&str; 7] = ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

/// `compression.*` settings of the pinned `DEFAULT_CONFIG`; `None` keeps the upstream default.
#[derive(Clone, Default)]
pub struct CompressionConfig {
    pub enabled: Option<bool>,
    pub threshold: Option<f64>,
    pub threshold_tokens: Option<u64>,
    pub protect_first_n: Option<usize>,
    pub protect_last_n: Option<usize>,
    pub abort_on_summary_failure: Option<bool>,
    /// `compression.target_ratio` (`summary_target_ratio`, default 0.20, clamped 0.10..=0.80).
    pub target_ratio: Option<f64>,
    /// `compression.tail_mode`: `"lean"` (default) or `"legacy"`.
    pub tail_mode: Option<String>,
    /// `compression.min_tail_user_messages` (default 1).
    pub min_tail_user_messages: Option<usize>,
    /// `compression.model_thresholds`: model/provider-scoped threshold overrides.
    pub model_thresholds: Vec<(String, f64)>,
    /// `compression.micro_compact*` (off by default).
    pub micro_compact: Option<bool>,
    pub micro_compact_every_n_turns: Option<usize>,
    pub micro_compact_defrag_threshold_tokens: Option<u64>,
    /// `compression.codex_responses_native` (opt-in) and its absolute threshold.
    pub codex_responses_native: Option<bool>,
    pub codex_responses_compact_threshold: Option<u64>,
    /// `compression.checkpoint_required`.
    pub checkpoint_required: Option<bool>,
    /// `compression.hygiene_*`: gateway pre-agent hygiene knobs and timeouts.
    pub hygiene_hard_message_limit: Option<usize>,
    pub hygiene_timeout_seconds: Option<f64>,
    pub hygiene_total_ceiling_seconds: Option<f64>,
    pub hygiene_failure_cooldown_seconds: Option<f64>,
    pub hygiene_max_turn_hold_seconds: Option<f64>,
    /// `compression.context_*`: in-agent progress-aware compression timeouts.
    pub context_timeout_seconds: Option<f64>,
    pub context_total_ceiling_seconds: Option<f64>,
    /// `auxiliary.compression.model` on the main route (provider `auto`, no `base_url` or
    /// `api_key`): the distinct summary model.
    pub summary_model: Option<String>,
    /// `auxiliary.compression` when it names its own endpoint (a non-`auto` provider, a
    /// `base_url` or an `api_key`).
    pub auxiliary: Option<AuxiliaryRoute>,
}

/// A task's own endpoint from `auxiliary.<task>.{provider,model,base_url,api_key,key_env,
/// api_mode}` (`_resolve_task_provider_model`). Every field is trimmed; empty is unset.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AuxiliaryRoute {
    /// Lower-cased provider name; never `auto`.
    pub provider: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    /// Name of the environment variable that holds the key (`key_env` / `api_key_env`).
    pub key_env: Option<String>,
    pub api_mode: Option<String>,
    /// Native cloud overrides from `auxiliary.<task>.*` (fall back to the main `NativeConfig`).
    pub region: Option<String>,
    pub deployment: Option<String>,
    pub api_version: Option<String>,
    pub auth_mode: Option<String>,
    pub credentials: Option<String>,
    pub profile: Option<String>,
    pub project_id: Option<String>,
    pub entra_scope: Option<String>,
}

impl AuxiliaryRoute {
    /// Merge this task's native overrides over the profile's main [`NativeConfig`].
    pub fn merged_native(&self, base: &NativeConfig) -> NativeConfig {
        let pick =
            |over: &Option<String>, main: &Option<String>| over.clone().or_else(|| main.clone());
        NativeConfig {
            region: pick(&self.region, &base.region),
            deployment: pick(&self.deployment, &base.deployment),
            api_version: pick(&self.api_version, &base.api_version),
            auth_mode: self
                .auth_mode
                .as_ref()
                .map(|value| value.to_ascii_lowercase())
                .or_else(|| base.auth_mode.clone()),
            credentials: pick(&self.credentials, &base.credentials),
            profile: pick(&self.profile, &base.profile),
            api_key: base.api_key.clone(),
            key_env: base.key_env.clone(),
            project_id: pick(&self.project_id, &base.project_id),
            entra_scope: pick(&self.entra_scope, &base.entra_scope),
            guardrail_identifier: base.guardrail_identifier.clone(),
            guardrail_version: base.guardrail_version.clone(),
            guardrail_stream_processing_mode: base.guardrail_stream_processing_mode.clone(),
            guardrail_trace: base.guardrail_trace.clone(),
        }
    }
}

/// `agent.empty_response_guard` (`resolve_guard_settings`): deterministic-empty and
/// cost-aware retry budget settings; malformed values keep the upstream defaults.
#[derive(Clone, Debug, PartialEq)]
pub struct EmptyResponseGuardConfig {
    pub enabled: bool,
    pub cost_threshold_usd: f64,
}

impl Default for EmptyResponseGuardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cost_threshold_usd: 0.25,
        }
    }
}

/// Parse `agent.empty_response_guard`, accepting YAML string booleans and numeric strings
/// like upstream's tolerant `resolve_guard_settings`.
fn parse_empty_response_guard(root: &Yaml<'_>) -> EmptyResponseGuardConfig {
    let mut config = EmptyResponseGuardConfig::default();
    let Some(section) = field(root, "agent").and_then(|agent| field(agent, "empty_response_guard"))
    else {
        return config;
    };
    if let Some(enabled) = field(section, "enabled") {
        match scalar(enabled) {
            Some(Scalar::Boolean(value)) => config.enabled = value,
            Some(Scalar::String(value)) => {
                let value = value.trim().to_ascii_lowercase();
                config.enabled = !matches!(value.as_str(), "0" | "false" | "no" | "off");
            }
            _ => {}
        }
    }
    if let Some(threshold) = field(section, "cost_threshold_usd") {
        let value = match scalar(threshold) {
            Some(Scalar::FloatingPoint(value)) => Some(f64::from(value)),
            Some(Scalar::Integer(value)) => Some(value as f64),
            Some(Scalar::String(value)) => value.trim().parse::<f64>().ok(),
            _ => None,
        };
        if value.is_some_and(|value| value.is_finite() && value > 0.0) {
            config.cost_threshold_usd = value.unwrap();
        }
    }
    config
}

/// `prompt_caching.cache_ttl` (`agent_init._init_prompt_cache_config`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CacheTtl {
    /// The shipped default: the tier follows who paces the session.
    #[default]
    Auto,
    /// `5m` pin, and any unrecognised non-disabling value.
    FiveMinutes,
    /// `1h` pin.
    OneHour,
    /// `false`, `null`, `off`, `none`, `no`, `disabled`: no `cache_control` markers.
    Disabled,
}

/// A declared maximum prompt-cache TTL for a route. An invalid configured value is retained as
/// `None`, matching upstream's rule that a matching but invalid override suppresses profile data.
pub type CacheTtlCeilings = BTreeMap<String, Option<CacheTtl>>;

#[derive(Clone, Default)]
pub struct ModelConfig {
    /// `agent.empty_response_guard`: deterministic-empty and cost-aware retry budget settings.
    pub empty_response_guard: EmptyResponseGuardConfig,
    /// `prompt_caching.cache_ttl`.
    pub cache_ttl: CacheTtl,
    /// `prompt_caching.route_ttl_ceilings`, keyed by provider name or route hostname.
    pub route_ttl_ceilings: CacheTtlCeilings,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_mode: Option<String>,
    /// Profile wall-clock timezone used by cron schedules, when explicitly configured.
    pub timezone: Option<String>,
    /// `cron.catch_up_missed`; `None` keeps upstream's default of `true`.
    pub cron_catch_up_missed: Option<bool>,
    /// `cron.retry_unreachable`; `None` keeps upstream's default of `true`.
    pub cron_retry_unreachable: Option<bool>,
    /// `cron.model`: cron-wide default model for unpinned jobs.
    pub cron_model: Option<String>,
    /// `cron.model_provider`: cron-wide default provider for unpinned jobs.
    pub cron_model_provider: Option<String>,
    /// Selected-profile turn budget, where `usize::MAX` represents unlimited.
    pub max_turns: Option<usize>,
    /// `None` keeps the transport default (enabled, medium).
    pub reasoning: Option<ReasoningConfig>,
    /// `agent.service_tier` normalized to the canonical tier word (`priority`, `ultrafast`,
    /// `auto`, `cold`); `None` for unset/normal/unknown words.
    pub service_tier: Option<String>,
    /// `agent.reasoning_overrides`, kept in profile order for Python-compatible reverse matches.
    reasoning_overrides: Vec<(String, Option<ReasoningConfig>)>,
    pub compression: CompressionConfig,
    /// `model.context_length`: the window used by the compaction trigger.
    pub context_length: Option<u64>,
    /// `model.max_tokens`: the output reservation subtracted from the window.
    pub max_tokens: Option<u64>,
    /// `model.provider`, trimmed; `None` when unset.
    pub provider: Option<String>,
    /// `model.default_headers` merged with the `model.extra_headers` alias (alias wins).
    /// Values may carry credentials and must never be logged.
    pub default_headers: Vec<(String, String)>,
    /// `model.persist_switch_by_default`: a `/model` switch persists without `--global`.
    pub persist_switch_by_default: bool,
    /// `providers:` / `custom_providers:` entries a provider name may select.
    pub custom_providers: crate::providers::CustomProviders,
    /// Native provider settings (Bedrock/Vertex/Gemini/Azure).
    pub native: NativeConfig,
    /// `display.show_reasoning` / `display.reasoning_full` plus platform overrides.
    pub display: crate::display::ReasoningDisplayConfig,
}

/// Native cloud-provider settings shared by the Bedrock, Vertex/Gemini and Azure adapters.
///
/// Parsed from `model.{region,deployment,api_version,auth_mode,credentials,profile,api_key,key_env}`
/// plus the upstream `bedrock.*` / `vertex.*` sections. Empty values are unset; credentials and
/// key values are never logged.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NativeConfig {
    /// `model.region`, else `bedrock.region` / `vertex.region`.
    pub region: Option<String>,
    /// `model.deployment` / `model.deployment_name` (Azure Foundry deployment name).
    pub deployment: Option<String>,
    /// `model.api_version` / `model.azure_api_version` (Azure `api-version`).
    pub api_version: Option<String>,
    /// `model.auth_mode` (`api_key`, `entra_id`, `bearer`, ...).
    pub auth_mode: Option<String>,
    /// `model.credentials` / `model.credentials_path` (e.g. AWS credentials or Vertex SA path).
    pub credentials: Option<String>,
    /// `model.profile` / `model.aws_profile` (AWS shared-config profile name).
    pub profile: Option<String>,
    /// `model.api_key`: an inline credential for providers that do not use a key pool.
    pub api_key: Option<String>,
    /// `model.key_env` / `model.api_key_env`: env variable holding the inline credential.
    pub key_env: Option<String>,
    /// `vertex.project_id` / `model.project_id`.
    pub project_id: Option<String>,
    /// `model.entra.scope` / `model.entra_scope` (Azure Entra token scope).
    pub entra_scope: Option<String>,
    /// `bedrock.guardrail.*`.
    pub guardrail_identifier: Option<String>,
    pub guardrail_version: Option<String>,
    pub guardrail_stream_processing_mode: Option<String>,
    pub guardrail_trace: Option<String>,
}

impl NativeConfig {
    pub fn has_guardrail(&self) -> bool {
        self.guardrail_identifier.is_some() && self.guardrail_version.is_some()
    }
}

fn parse_native_config(root: &Yaml<'_>) -> NativeConfig {
    let model = field(root, "model");
    let bedrock = field(root, "bedrock");
    let guardrail = bedrock.and_then(|section| field(section, "guardrail"));
    let vertex = field(root, "vertex");
    let entra = model.and_then(|m| field(m, "entra"));
    let first = |candidates: &[Option<String>]| candidates.iter().flatten().next().cloned();
    let region = first(&[
        model.and_then(|m| field(m, "region")).and_then(text),
        bedrock.and_then(|b| field(b, "region")).and_then(text),
        vertex.and_then(|v| field(v, "region")).and_then(text),
    ]);
    let auth_mode = model
        .and_then(|m| field(m, "auth_mode"))
        .and_then(text)
        .map(|value| value.to_ascii_lowercase());
    NativeConfig {
        region,
        deployment: first(&[
            model.and_then(|m| field(m, "deployment")).and_then(text),
            model
                .and_then(|m| field(m, "deployment_name"))
                .and_then(text),
        ]),
        api_version: first(&[
            model.and_then(|m| field(m, "api_version")).and_then(text),
            model
                .and_then(|m| field(m, "azure_api_version"))
                .and_then(text),
        ]),
        auth_mode,
        credentials: first(&[
            model.and_then(|m| field(m, "credentials")).and_then(text),
            model
                .and_then(|m| field(m, "credentials_path"))
                .and_then(text),
            model
                .and_then(|m| field(m, "credentials_file"))
                .and_then(text),
        ]),
        profile: first(&[
            model.and_then(|m| field(m, "profile")).and_then(text),
            model.and_then(|m| field(m, "aws_profile")).and_then(text),
        ]),
        api_key: model.and_then(|m| field(m, "api_key")).and_then(text),
        key_env: first(&[
            model.and_then(|m| field(m, "key_env")).and_then(text),
            model.and_then(|m| field(m, "api_key_env")).and_then(text),
        ]),
        project_id: first(&[
            model.and_then(|m| field(m, "project_id")).and_then(text),
            vertex.and_then(|v| field(v, "project_id")).and_then(text),
        ]),
        entra_scope: first(&[
            model.and_then(|m| field(m, "entra_scope")).and_then(text),
            entra.and_then(|e| field(e, "scope")).and_then(text),
        ]),
        guardrail_identifier: guardrail
            .and_then(|g| field(g, "guardrail_identifier"))
            .and_then(text),
        guardrail_version: guardrail
            .and_then(|g| field(g, "guardrail_version"))
            .and_then(text),
        guardrail_stream_processing_mode: guardrail
            .and_then(|g| field(g, "stream_processing_mode"))
            .and_then(text),
        guardrail_trace: guardrail.and_then(|g| field(g, "trace")).and_then(text),
    }
}

fn positive(node: &Yaml<'_>) -> Option<u64> {
    match scalar(node)? {
        Scalar::Integer(value) if value > 0 => u64::try_from(value).ok(),
        _ => None,
    }
}

/// The summary model of `auxiliary.compression`, when it names a model on the main route.
fn parse_summary_model(root: &Yaml<'_>) -> Option<String> {
    let route = field(field(root, "auxiliary")?, "compression")?;
    let setting = |key| {
        field(route, key)
            .and_then(text)
            .filter(|v| !v.trim().is_empty())
    };
    if setting("provider").is_some_and(|provider| !provider.trim().eq_ignore_ascii_case("auto"))
        || setting("base_url").is_some()
        || setting("api_key").is_some()
    {
        return None;
    }
    setting("model").map(|model| model.trim().to_owned())
}

/// The own-endpoint route of `auxiliary.compression`, when it has one.
fn parse_auxiliary_route(root: &Yaml<'_>) -> Option<AuxiliaryRoute> {
    parse_task_route(root, "compression")
}

/// The own-endpoint route of `auxiliary.<task>`, when it has one.
pub(crate) fn parse_task_route(root: &Yaml<'_>, task: &str) -> Option<AuxiliaryRoute> {
    let route = field(field(root, "auxiliary")?, task)?;
    let setting = |key: &str| {
        field(route, key)
            .and_then(text)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let provider = setting("provider")
        .map(|provider| provider.to_ascii_lowercase())
        .filter(|provider| provider != "auto");
    let base_url = setting("base_url");
    let api_key = setting("api_key");
    if provider.is_none() && base_url.is_none() && api_key.is_none() {
        return None;
    }
    let model = setting("model").filter(|model| !model.eq_ignore_ascii_case("auto"));
    Some(AuxiliaryRoute {
        provider,
        model,
        base_url,
        api_key,
        key_env: setting("key_env").or_else(|| setting("api_key_env")),
        api_mode: setting("api_mode"),
        region: setting("region"),
        deployment: setting("deployment").or_else(|| setting("deployment_name")),
        api_version: setting("api_version").or_else(|| setting("azure_api_version")),
        auth_mode: setting("auth_mode").map(|value| value.to_ascii_lowercase()),
        credentials: setting("credentials")
            .or_else(|| setting("credentials_path"))
            .or_else(|| setting("credentials_file")),
        profile: setting("profile").or_else(|| setting("aws_profile")),
        project_id: setting("project_id"),
        entra_scope: setting("entra_scope").or_else(|| {
            field(route, "entra")
                .and_then(|entra| field(entra, "scope"))
                .and_then(text)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        }),
    })
}

fn parse_truthy(value: Option<&Yaml<'_>>) -> Option<bool> {
    match value.and_then(scalar)? {
        Scalar::Boolean(value) => Some(value),
        Scalar::Integer(value) => Some(value != 0),
        Scalar::String(value) => {
            let value = value.trim().to_ascii_lowercase();
            Some(!matches!(
                value.as_str(),
                "0" | "false" | "no" | "off" | "none" | ""
            ))
        }
        _ => None,
    }
}

fn parse_model_thresholds(section: &Yaml<'_>) -> Vec<(String, f64)> {
    let Some(mapping) = field(section, "model_thresholds").and_then(Yaml::as_mapping) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for (key, value) in mapping {
        let Some(key) = string_key(key) else {
            continue;
        };
        let threshold = match scalar(value) {
            Some(Scalar::FloatingPoint(value)) => Some(value.into_inner()),
            Some(Scalar::Integer(value)) => Some(value as f64),
            _ => None,
        };
        if let Some(threshold) = threshold.filter(|value| value.is_finite() && *value > 0.0) {
            entries.push((key, threshold));
        }
    }
    entries
}

fn parse_compression(root: &Yaml<'_>) -> CompressionConfig {
    let summary_model = parse_summary_model(root);
    let auxiliary = parse_auxiliary_route(root);
    let Some(section) = field(root, "compression") else {
        return CompressionConfig {
            summary_model,
            auxiliary,
            ..CompressionConfig::default()
        };
    };
    let number = |key| match field(section, key).and_then(scalar)? {
        Scalar::FloatingPoint(value) => Some(value.into_inner()),
        Scalar::Integer(value) => Some(value as f64),
        Scalar::String(value) => value.trim().parse::<f64>().ok(),
        _ => None,
    };
    let count = |key| match field(section, key).and_then(scalar)? {
        Scalar::Integer(value) => usize::try_from(value).ok(),
        Scalar::String(value) => value.trim().parse::<usize>().ok(),
        _ => None,
    };
    CompressionConfig {
        enabled: parse_truthy(field(section, "enabled")),
        threshold: number("threshold").filter(|value| value.is_finite()),
        threshold_tokens: field(section, "threshold_tokens").and_then(positive),
        protect_first_n: count("protect_first_n"),
        protect_last_n: count("protect_last_n"),
        abort_on_summary_failure: parse_truthy(field(section, "abort_on_summary_failure")),
        target_ratio: number("target_ratio").filter(|value| value.is_finite()),
        tail_mode: field(section, "tail_mode")
            .and_then(text)
            .map(|value| value.trim().to_owned()),
        min_tail_user_messages: count("min_tail_user_messages"),
        model_thresholds: parse_model_thresholds(section),
        micro_compact: parse_truthy(field(section, "micro_compact")),
        micro_compact_every_n_turns: count("micro_compact_every_n_turns"),
        micro_compact_defrag_threshold_tokens: field(
            section,
            "micro_compact_defrag_threshold_tokens",
        )
        .and_then(positive),
        codex_responses_native: parse_truthy(field(section, "codex_responses_native")),
        codex_responses_compact_threshold: field(section, "codex_responses_compact_threshold")
            .and_then(positive),
        checkpoint_required: parse_truthy(field(section, "checkpoint_required")),
        hygiene_hard_message_limit: count("hygiene_hard_message_limit").filter(|value| *value > 0),
        hygiene_timeout_seconds: number("hygiene_timeout_seconds")
            .filter(|value| value.is_finite() && *value > 0.0),
        hygiene_total_ceiling_seconds: number("hygiene_total_ceiling_seconds")
            .filter(|value| value.is_finite() && *value > 0.0),
        hygiene_failure_cooldown_seconds: number("hygiene_failure_cooldown_seconds")
            .filter(|value| value.is_finite() && *value >= 0.0),
        hygiene_max_turn_hold_seconds: number("hygiene_max_turn_hold_seconds")
            .filter(|value| value.is_finite() && *value > 0.0),
        context_timeout_seconds: number("context_timeout_seconds")
            .filter(|value| value.is_finite()),
        context_total_ceiling_seconds: number("context_total_ceiling_seconds")
            .filter(|value| value.is_finite() && *value > 0.0),
        summary_model,
        auxiliary,
    }
}

impl ModelConfig {
    pub fn parse(source: &str) -> io::Result<Self> {
        let Some(root) = document_for(source)? else {
            return Ok(Self::default());
        };
        let model = field(&root, "model");
        let agent = field(&root, "agent");
        let max_turns = agent
            .and_then(|agent| field(agent, "max_turns"))
            .or_else(|| field(&root, "max_turns"))
            .map(turn_limit);
        let reasoning = agent
            .and_then(|agent| field(agent, "reasoning_effort"))
            .and_then(parse_reasoning_effort);
        let reasoning_overrides = agent
            .and_then(|agent| field(agent, "reasoning_overrides"))
            .and_then(Yaml::as_mapping)
            .map(|mapping| {
                mapping
                    .iter()
                    .filter_map(|(key, value)| {
                        Some((string_key(key)?, parse_reasoning_effort(value)))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let model_setting = |key| model.and_then(|model| field(model, key)).and_then(text);
        let model_name = model.and_then(|model| {
            text(model).or_else(|| {
                ["default", "model", "name"].iter().find_map(|key| {
                    let candidate = field(model, key)?;
                    text(candidate)
                        .or_else(|| field(candidate, "model").and_then(text))
                        .or_else(|| field(candidate, "default").and_then(text))
                })
            })
        });
        let base_url = model_setting("base_url")
            .or_else(|| field(&root, "base_url").and_then(text))
            .or_else(|| field(&root, "api_base").and_then(text))
            .or_else(|| model_setting("api_base"));
        Ok(Self {
            empty_response_guard: parse_empty_response_guard(&root),
            cache_ttl: parse_cache_ttl(&root),
            route_ttl_ceilings: parse_route_ttl_ceilings(&root),
            model: model_name,
            base_url,
            api_mode: model_setting("api_mode"),
            timezone: field(&root, "timezone").and_then(text),
            cron_catch_up_missed: field(&root, "cron")
                .and_then(|section| field(section, "catch_up_missed"))
                .and_then(scalar)
                .and_then(|value| match value {
                    Scalar::Boolean(value) => Some(value),
                    _ => None,
                }),
            cron_retry_unreachable: field(&root, "cron")
                .and_then(|section| field(section, "retry_unreachable"))
                .and_then(scalar)
                .and_then(|value| match value {
                    Scalar::Boolean(value) => Some(value),
                    _ => None,
                }),
            cron_model: field(&root, "cron")
                .and_then(|section| field(section, "model"))
                .and_then(text),
            cron_model_provider: field(&root, "cron")
                .and_then(|section| field(section, "model_provider"))
                .and_then(text),
            max_turns,
            reasoning,
            service_tier: agent
                .and_then(|agent| field(agent, "service_tier"))
                .and_then(text)
                .and_then(|raw| parse_service_tier(&raw))
                .map(str::to_owned),
            reasoning_overrides,
            compression: parse_compression(&root),
            context_length: model
                .and_then(|model| field(model, "context_length"))
                .and_then(positive),
            max_tokens: model
                .and_then(|model| field(model, "max_tokens"))
                .and_then(positive),
            provider: model_setting("provider"),
            default_headers: parse_default_headers(&root),
            persist_switch_by_default: model
                .and_then(|model| field(model, "persist_switch_by_default"))
                .and_then(scalar)
                .is_some_and(|value| matches!(value, Scalar::Boolean(true))),
            custom_providers: crate::providers::parse(&root),
            native: parse_native_config(&root),
            display: crate::display::parse(&root),
        })
    }

    /// Resolve the per-model override before the profile-wide effort, matching
    /// `hermes_constants.resolve_reasoning_config` from the pinned Python tree.
    pub fn reasoning_for_model(&self, model: &str) -> Option<ReasoningConfig> {
        resolve_model_override(model, &self.reasoning_overrides).or_else(|| self.reasoning.clone())
    }

    /// Parse `config.yaml` and resolve secret references in every model/provider field
    /// (`${VAR}`, `${env:VAR}`, `${vault:NAME}`, `${secret:NAME}`), failing closed on vault
    /// errors.
    pub fn parse_for_profile(root: &std::path::Path, source: &str) -> io::Result<Self> {
        let mut config = Self::parse(source)?;
        config
            .resolve_secret_refs_for_profile(root)
            .map_err(io::Error::other)?;
        Ok(config)
    }

    /// Resolve secret references in model/provider fields in place.
    pub fn resolve_secret_refs_for_profile(
        &mut self,
        root: &std::path::Path,
    ) -> Result<(), String> {
        let resolver = crate::secret_refs::SecretResolver::for_profile(root);
        let resolve_opt = |slot: &mut Option<String>| -> Result<(), String> {
            resolver
                .resolve_optional(slot)
                .map_err(|error| error.to_string())
        };
        resolve_opt(&mut self.model)?;
        resolve_opt(&mut self.base_url)?;
        resolve_opt(&mut self.provider)?;
        resolve_opt(&mut self.api_mode)?;
        resolve_opt(&mut self.timezone)?;
        for (_, value) in &mut self.default_headers {
            *value = resolver
                .resolve_text(value)
                .map_err(|error| error.to_string())?;
        }
        for entry in &mut self.custom_providers.entries {
            entry.base_url = resolver
                .resolve_text(&entry.base_url)
                .map_err(|error| error.to_string())?;
            resolve_opt(&mut entry.api_key)?;
            resolve_opt(&mut entry.key_env)?;
            resolve_opt(&mut entry.api_mode)?;
            resolve_opt(&mut entry.model)?;
            resolve_opt(&mut entry.key_cmd)?;
            resolve_opt(&mut entry.session_affinity_header)?;
            resolve_opt(&mut entry.ssl_ca_cert)?;
            for (_, value) in &mut entry.extra_headers {
                *value = resolver
                    .resolve_text(value)
                    .map_err(|error| error.to_string())?;
            }
        }
        for slot in [
            &mut self.native.region,
            &mut self.native.deployment,
            &mut self.native.api_version,
            &mut self.native.auth_mode,
            &mut self.native.credentials,
            &mut self.native.profile,
            &mut self.native.api_key,
            &mut self.native.key_env,
            &mut self.native.project_id,
            &mut self.native.guardrail_identifier,
            &mut self.native.guardrail_version,
            &mut self.native.guardrail_stream_processing_mode,
            &mut self.native.guardrail_trace,
        ] {
            resolve_opt(slot)?;
        }
        if let Some(route) = self.compression.auxiliary.as_mut() {
            resolve_opt(&mut route.provider)?;
            resolve_opt(&mut route.model)?;
            resolve_opt(&mut route.base_url)?;
            resolve_opt(&mut route.api_key)?;
            resolve_opt(&mut route.key_env)?;
            resolve_opt(&mut route.api_mode)?;
        }
        resolve_opt(&mut self.compression.summary_model)?;
        Ok(())
    }
}

fn resolve_model_override(
    model: &str,
    overrides: &[(String, Option<ReasoningConfig>)],
) -> Option<ReasoningConfig> {
    if model.is_empty() || overrides.is_empty() {
        return None;
    }
    let variants = canonical_model_variants(model);
    for variant in &variants {
        if let Some((_, Some(config))) = overrides.iter().find(|(key, _)| key == variant) {
            return Some(config.clone());
        }
    }
    // Python preserves YAML mapping order here; custom provider keys can match a bare
    // model after fallback routing strips the provider prefix.
    for (key, config) in overrides {
        if config.is_none() || !key.contains('/') {
            continue;
        }
        let mut key_forms = canonical_model_variants(key.rsplit('/').next().unwrap_or(""));
        if key.matches('/').count() >= 2 {
            let stripped = key.split_once('/').map(|(_, tail)| tail).unwrap_or("");
            key_forms.extend(canonical_model_variants(stripped));
        }
        if key_forms.iter().any(|form| variants.contains(form)) {
            return config.clone();
        }
    }
    None
}

fn canonical_model_variants(model: &str) -> Vec<String> {
    fn add(seen: &mut Vec<String>, values: impl IntoIterator<Item = String>) {
        for value in values {
            if !value.is_empty() && !seen.contains(&value) {
                seen.push(value);
            }
        }
    }
    fn derivatives(model: &str) -> Vec<String> {
        let dashed = model.replace('.', "-");
        let dotted = model.replace('-', ".");
        let dash_to_dot = replace_numeric_dash_with_dot(model);
        let dot_to_dash = replace_numeric_dot_with_dash(model);
        let dash_to_dot_dashed = replace_numeric_dash_with_dot(&dashed);
        let dot_to_dash_dotted = replace_numeric_dot_with_dash(&dotted);
        vec![
            model.to_owned(),
            dashed,
            dotted,
            dash_to_dot,
            dot_to_dash,
            dash_to_dot_dashed,
            dot_to_dash_dotted,
        ]
    }
    let mut variants = Vec::new();
    add(&mut variants, derivatives(model));
    let parts: Vec<_> = model.split('/').collect();
    if parts.len() >= 2 {
        add(&mut variants, derivatives(parts[parts.len() - 1]));
    }
    if parts.len() >= 3 {
        add(&mut variants, derivatives(&parts[1..].join("/")));
    }
    const PROVIDERS: [&str; 12] = [
        "anthropic",
        "openai",
        "google",
        "openrouter",
        "groq",
        "mistral",
        "xai",
        "cohere",
        "perplexity",
        "together",
        "fireworks",
        "deepseek",
    ];
    let bare: Vec<_> = variants
        .iter()
        .filter(|v| !v.contains('/'))
        .cloned()
        .collect();
    for value in bare {
        add(
            &mut variants,
            PROVIDERS
                .iter()
                .map(|provider| format!("{provider}/{value}")),
        );
    }
    const AGGREGATORS: [&str; 5] = ["openrouter", "opencode", "fireworks", "groq", "together"];
    let provider_forms: Vec<_> = variants
        .iter()
        .filter(|v| v.matches('/').count() == 1)
        .cloned()
        .collect();
    for value in provider_forms {
        add(
            &mut variants,
            AGGREGATORS
                .iter()
                .map(|aggregator| format!("{aggregator}/{value}")),
        );
    }
    variants
}

fn replace_numeric_dash_with_dot(value: &str) -> String {
    static DASH_TO_DOT: OnceLock<regex::Regex> = OnceLock::new();
    DASH_TO_DOT
        .get_or_init(|| regex::Regex::new(r"(\d)-(\d)").expect("valid digit replacement regex"))
        .replace_all(value, "$1.$2")
        .into_owned()
}

fn replace_numeric_dot_with_dash(value: &str) -> String {
    static DOT_TO_DASH: OnceLock<regex::Regex> = OnceLock::new();
    DOT_TO_DASH
        .get_or_init(|| regex::Regex::new(r"(\d)\.(\d)").expect("valid digit replacement regex"))
        .replace_all(value, "$1-$2")
        .into_owned()
}

fn string_key(node: &Yaml<'_>) -> Option<String> {
    match scalar(node)? {
        Scalar::String(value) => Some(value.into_owned()),
        _ => None,
    }
}

fn parse_route_ttl_ceilings(root: &Yaml<'_>) -> CacheTtlCeilings {
    let Some(section) = field(root, "prompt_caching") else {
        return CacheTtlCeilings::new();
    };
    let Some(mapping) = field(section, "route_ttl_ceilings").and_then(Yaml::as_mapping) else {
        return CacheTtlCeilings::new();
    };
    mapping
        .iter()
        .filter_map(|(key, value)| {
            let key = text(key)?.trim().to_ascii_lowercase();
            if key.is_empty() {
                return None;
            }
            let ttl = match text(value).as_deref() {
                Some("5m") => Some(CacheTtl::FiveMinutes),
                Some("1h") => Some(CacheTtl::OneHour),
                _ => None,
            };
            Some((key, ttl))
        })
        .collect()
}

/// Mirrors `agent_init`: a missing or non-mapping section is `auto`; a present key with a
/// falsy or off-like value disables caching; other unknown values keep `5m`.
fn parse_cache_ttl(root: &Yaml<'_>) -> CacheTtl {
    let Some(node) = field(root, "prompt_caching").and_then(|section| field(section, "cache_ttl"))
    else {
        return CacheTtl::Auto;
    };
    match scalar(node) {
        Some(Scalar::Null | Scalar::Boolean(false)) => CacheTtl::Disabled,
        Some(Scalar::String(value)) => match value.as_ref() {
            "auto" => CacheTtl::Auto,
            "5m" => CacheTtl::FiveMinutes,
            "1h" => CacheTtl::OneHour,
            other => {
                if matches!(
                    other.to_lowercase().as_str(),
                    "off" | "false" | "disabled" | "no" | "none"
                ) {
                    CacheTtl::Disabled
                } else {
                    CacheTtl::FiveMinutes
                }
            }
        },
        _ => CacheTtl::FiveMinutes,
    }
}

/// `model.default_headers` with the `model.extra_headers` alias merged over it (upstream
/// `_apply_user_default_headers`: user values win over provider/SDK defaults).
fn parse_default_headers(root: &Yaml<'_>) -> Vec<(String, String)> {
    fn collect(node: Option<&Yaml<'_>>, out: &mut Vec<(String, String)>) {
        let Some(mapping) = node.and_then(Yaml::as_mapping) else {
            return;
        };
        for (key, value) in mapping {
            let Some(Scalar::String(key)) = scalar(key) else {
                continue;
            };
            let Some(value) = scalar(value) else {
                continue;
            };
            let text = match value {
                Scalar::String(value) => value.into_owned(),
                Scalar::Integer(value) => value.to_string(),
                Scalar::FloatingPoint(value) => value.into_inner().to_string(),
                Scalar::Boolean(true) => "True".to_owned(),
                Scalar::Boolean(false) => "False".to_owned(),
                Scalar::Null => continue,
            };
            let name = key.into_owned();
            if let Some((_, existing)) = out
                .iter_mut()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(&name))
            {
                *existing = text;
            } else {
                out.push((name, text));
            }
        }
    }
    let mut headers = Vec::new();
    let model = field(root, "model");
    collect(
        model.and_then(|model| field(model, "default_headers")),
        &mut headers,
    );
    collect(
        model.and_then(|model| field(model, "extra_headers")),
        &mut headers,
    );
    headers
}

/// Parse one wire/CLI reasoning effort string (`none`, `minimal`, `low`,
/// `medium`, `high`, `xhigh`, `max`, `ultra`; `false`/`off`/`disabled` disable).
pub fn parse_reasoning_effort_value(raw: &str) -> Option<ReasoningConfig> {
    let value = raw.trim().to_ascii_lowercase();
    match value.as_str() {
        "" => None,
        "none" | "false" | "off" | "disabled" => Some(ReasoningConfig::Disabled),
        level if VALID_EFFORTS.contains(&level) => Some(ReasoningConfig::Effort(level.to_owned())),
        _ => None,
    }
}

/// Parse `agent.service_tier` into the canonical tier word used by fast-mode routing.
///
/// `None` covers unset, normal/standard words and unknown values (upstream
/// `parse_service_tier`), while explicit client picks validate separately.
pub fn parse_service_tier(raw: &str) -> Option<&'static str> {
    let value = raw.trim().to_ascii_lowercase();
    match value.as_str() {
        "fast" | "priority" | "on" => Some("priority"),
        "ultrafast" | "ultra" => Some("ultrafast"),
        "auto" => Some("auto"),
        "cold" => Some("cold"),
        "normal" | "default" | "standard" | "off" | "none" | "" => None,
        _ => None,
    }
}

fn parse_reasoning_effort(node: &Yaml<'_>) -> Option<ReasoningConfig> {
    if node.is_mapping() {
        if matches!(
            field(node, "enabled").and_then(scalar),
            Some(Scalar::Boolean(false))
        ) {
            return Some(ReasoningConfig::Disabled);
        }
        let level = match field(node, "effort").and_then(scalar)? {
            Scalar::String(value) => value.trim().to_owned(),
            Scalar::Integer(value) if value != 0 => value.to_string(),
            _ => return None,
        };
        return (!level.is_empty()).then_some(ReasoningConfig::Effort(level));
    }
    let value = match scalar(node)? {
        Scalar::Boolean(false) => return Some(ReasoningConfig::Disabled),
        Scalar::String(value) => value.trim().to_ascii_lowercase(),
        _ => return None,
    };
    parse_reasoning_effort_value(&value)
}

fn turn_limit(node: &Yaml<'_>) -> usize {
    match scalar(node) {
        Some(Scalar::Integer(value)) => integer_limit(value as i128),
        Some(Scalar::FloatingPoint(value)) => float_limit(value.into_inner()),
        Some(Scalar::String(value)) => string_limit(&value),
        // Python rejects booleans and unknown types, then uses its unlimited default.
        _ => usize::MAX,
    }
}

fn integer_limit(value: i128) -> usize {
    if value <= 0 {
        usize::MAX
    } else {
        usize::try_from(value).unwrap_or(usize::MAX)
    }
}

fn float_limit(value: f64) -> usize {
    if !value.is_finite() || value <= 0.0 {
        return usize::MAX;
    }
    let truncated = value.trunc();
    if truncated == 0.0 {
        usize::MAX
    } else {
        truncated as usize
    }
}

fn string_limit(value: &str) -> usize {
    let value = value.trim();
    if matches!(
        value.to_ascii_lowercase().as_str(),
        "none" | "null" | "unlimited" | "infinite" | "infinity" | "inf" | "∞" | "-1" | "0"
    ) {
        return usize::MAX;
    }
    match value.parse::<i128>() {
        Ok(number) => integer_limit(number),
        Err(_) => value.parse::<f64>().map(float_limit).unwrap_or(usize::MAX),
    }
}

fn text(node: &Yaml<'_>) -> Option<String> {
    match scalar(node)? {
        Scalar::String(value) if !value.trim().is_empty() => Some(value.trim().to_owned()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{CacheTtl, EmptyResponseGuardConfig, ModelConfig};

    #[test]
    fn keeps_canonical_model_and_endpoint_fields_ahead_of_legacy_aliases() {
        let options = ModelConfig::parse(
            "api_base: https://root.example\nmodel: {default: {model: current}, name: legacy, base_url: https://current.example, api_base: https://legacy.example, api_mode: anthropic}",
        ).unwrap();
        assert_eq!(options.model.as_deref(), Some("current"));
        assert_eq!(options.base_url.as_deref(), Some("https://current.example"));
        assert_eq!(options.api_mode.as_deref(), Some("anthropic"));
        let legacy = ModelConfig::parse("model: legacy\nbase_url: https://root.example").unwrap();
        assert_eq!(legacy.model.as_deref(), Some("legacy"));
        assert_eq!(legacy.base_url.as_deref(), Some("https://root.example"));
    }

    #[test]
    fn parses_prompt_cache_route_ttl_ceilings_case_insensitively_and_keeps_invalid_values() {
        let config = ModelConfig::parse(
            "prompt_caching:\n  route_ttl_ceilings:\n    Anthropic: 5m\n    gateway: 1h\n    broken: 30m\n    malformed: false\n",
        ).unwrap();
        assert_eq!(
            config.route_ttl_ceilings.get("anthropic"),
            Some(&Some(CacheTtl::FiveMinutes))
        );
        assert_eq!(
            config.route_ttl_ceilings.get("gateway"),
            Some(&Some(CacheTtl::OneHour))
        );
        assert_eq!(config.route_ttl_ceilings.get("broken"), Some(&None));
        assert_eq!(config.route_ttl_ceilings.get("malformed"), Some(&None));
    }

    #[test]
    fn resolves_nested_and_legacy_turn_limits_like_pinned_python() {
        assert_eq!(
            ModelConfig::parse("agent: {max_turns: 8}\nmax_turns: 3")
                .unwrap()
                .max_turns,
            Some(8)
        );
        assert_eq!(
            ModelConfig::parse("max_turns: 3.9").unwrap().max_turns,
            Some(3)
        );
        assert_eq!(
            ModelConfig::parse("max_turns: '2.9'").unwrap().max_turns,
            Some(2)
        );
        assert_eq!(
            ModelConfig::parse("max_turns: 'unlimited'")
                .unwrap()
                .max_turns,
            Some(usize::MAX)
        );
        for (source, expected) in [
            ("{}", CacheTtl::Auto),
            ("prompt_caching: {}", CacheTtl::Auto),
            ("prompt_caching: [1]", CacheTtl::Auto),
            ("prompt_caching: {cache_ttl: auto}", CacheTtl::Auto),
            ("prompt_caching: {cache_ttl: 5m}", CacheTtl::FiveMinutes),
            ("prompt_caching: {cache_ttl: 1h}", CacheTtl::OneHour),
            ("prompt_caching: {cache_ttl: 2h}", CacheTtl::FiveMinutes),
            ("prompt_caching: {cache_ttl: AUTO}", CacheTtl::FiveMinutes),
            ("prompt_caching: {cache_ttl: 7}", CacheTtl::FiveMinutes),
            ("prompt_caching: {cache_ttl: off}", CacheTtl::Disabled),
            ("prompt_caching: {cache_ttl: 'None'}", CacheTtl::Disabled),
            ("prompt_caching: {cache_ttl: false}", CacheTtl::Disabled),
            ("prompt_caching: {cache_ttl: null}", CacheTtl::Disabled),
            ("prompt_caching: {cache_ttl: Disabled}", CacheTtl::Disabled),
        ] {
            assert_eq!(
                ModelConfig::parse(source).unwrap().cache_ttl,
                expected,
                "{source}"
            );
        }
        assert_eq!(
            ModelConfig::parse("max_turns: -1").unwrap().max_turns,
            Some(usize::MAX)
        );
        assert_eq!(
            ModelConfig::parse("max_turns: 'not a number'")
                .unwrap()
                .max_turns,
            Some(usize::MAX)
        );
        assert_eq!(
            ModelConfig::parse("max_turns: true").unwrap().max_turns,
            Some(usize::MAX)
        );
        assert_eq!(
            ModelConfig::parse("max_turns: '0.5'").unwrap().max_turns,
            Some(usize::MAX)
        );
        assert_eq!(
            ModelConfig::parse("agent: {max_turns: null}\nmax_turns: 9")
                .unwrap()
                .max_turns,
            Some(usize::MAX)
        );
        assert_eq!(ModelConfig::parse("model: test").unwrap().max_turns, None);
    }

    #[test]
    fn parses_compression_and_window_settings() {
        let config = ModelConfig::parse(
            "model: {default: m, context_length: 128000, max_tokens: 4096}\ncompression: {enabled: false, threshold: 0.6, threshold_tokens: 50000, protect_first_n: 2, protect_last_n: 5, abort_on_summary_failure: true}",
        )
        .unwrap();
        assert_eq!(config.context_length, Some(128_000));
        assert_eq!(config.max_tokens, Some(4096));
        assert_eq!(config.compression.enabled, Some(false));
        assert_eq!(config.compression.abort_on_summary_failure, Some(true));
        assert_eq!(config.compression.threshold, Some(0.6));
        assert_eq!(config.compression.threshold_tokens, Some(50_000));
        assert_eq!(config.compression.protect_first_n, Some(2));
        assert_eq!(config.compression.protect_last_n, Some(5));
        let defaults = ModelConfig::parse("model: m").unwrap();
        assert!(defaults.compression.enabled.is_none() && defaults.context_length.is_none());
    }

    #[test]
    fn parses_compaction_strategy_keys_tolerantly() {
        let config = ModelConfig::parse(
            "compression:\n  tail_mode: legacy\n  target_ratio: 0.3\n  min_tail_user_messages: 3\n  micro_compact: 'true'\n  micro_compact_every_n_turns: 5\n  micro_compact_defrag_threshold_tokens: 4000\n  codex_responses_native: on\n  codex_responses_compact_threshold: 180000\n  checkpoint_required: true\n  model_thresholds:\n    astra: 0.4\n    openai-codex:astra: 0.85\n    bad: nope\n",
        )
        .unwrap();
        assert_eq!(config.compression.tail_mode.as_deref(), Some("legacy"));
        assert_eq!(config.compression.target_ratio, Some(0.3));
        assert_eq!(config.compression.min_tail_user_messages, Some(3));
        assert_eq!(config.compression.micro_compact, Some(true));
        assert_eq!(config.compression.micro_compact_every_n_turns, Some(5));
        assert_eq!(
            config.compression.micro_compact_defrag_threshold_tokens,
            Some(4000)
        );
        assert_eq!(config.compression.codex_responses_native, Some(true));
        assert_eq!(
            config.compression.codex_responses_compact_threshold,
            Some(180_000)
        );
        assert_eq!(config.compression.checkpoint_required, Some(true));
        assert_eq!(
            config.compression.model_thresholds,
            vec![
                ("astra".to_owned(), 0.4),
                ("openai-codex:astra".to_owned(), 0.85)
            ]
        );
        let malformed = ModelConfig::parse(
            "compression: {tail_mode: 3, target_ratio: .nan, micro_compact: 'off', codex_responses_native: 'false'}",
        )
        .unwrap();
        assert_eq!(malformed.compression.tail_mode, None);
        assert_eq!(malformed.compression.target_ratio, None);
        assert_eq!(malformed.compression.micro_compact, Some(false));
        assert_eq!(malformed.compression.codex_responses_native, Some(false));
    }

    #[test]
    fn parses_hygiene_and_context_timeouts_tolerantly() {
        let config = ModelConfig::parse(
            "compression:\n  hygiene_hard_message_limit: '120'\n  hygiene_timeout_seconds: '12.5'\n  hygiene_total_ceiling_seconds: 90\n  hygiene_failure_cooldown_seconds: 0\n  hygiene_max_turn_hold_seconds: 4\n  context_timeout_seconds: 0\n  context_total_ceiling_seconds: 240\n",
        )
        .unwrap();
        assert_eq!(config.compression.hygiene_hard_message_limit, Some(120));
        assert_eq!(config.compression.hygiene_timeout_seconds, Some(12.5));
        assert_eq!(config.compression.hygiene_total_ceiling_seconds, Some(90.0));
        assert_eq!(
            config.compression.hygiene_failure_cooldown_seconds,
            Some(0.0)
        );
        assert_eq!(config.compression.hygiene_max_turn_hold_seconds, Some(4.0));
        assert_eq!(config.compression.context_timeout_seconds, Some(0.0));
        assert_eq!(
            config.compression.context_total_ceiling_seconds,
            Some(240.0)
        );
        let malformed = ModelConfig::parse(
            "compression: {hygiene_hard_message_limit: 0, hygiene_timeout_seconds: -1, hygiene_total_ceiling_seconds: nope, hygiene_failure_cooldown_seconds: -3, hygiene_max_turn_hold_seconds: .nan, context_timeout_seconds: inf, context_total_ceiling_seconds: -2}",
        )
        .unwrap();
        assert_eq!(malformed.compression.hygiene_hard_message_limit, None);
        assert_eq!(malformed.compression.hygiene_timeout_seconds, None);
        assert_eq!(malformed.compression.hygiene_total_ceiling_seconds, None);
        assert_eq!(malformed.compression.hygiene_failure_cooldown_seconds, None);
        assert_eq!(malformed.compression.hygiene_max_turn_hold_seconds, None);
        assert_eq!(malformed.compression.context_timeout_seconds, None);
        assert_eq!(malformed.compression.context_total_ceiling_seconds, None);
    }

    #[test]
    fn parses_empty_response_guard_with_upstream_tolerance() {
        assert_eq!(
            ModelConfig::parse("model: m").unwrap().empty_response_guard,
            EmptyResponseGuardConfig::default()
        );
        let disabled = ModelConfig::parse(
            "agent: {empty_response_guard: {enabled: 'false', cost_threshold_usd: '1.50'}}",
        )
        .unwrap()
        .empty_response_guard;
        assert!(!disabled.enabled);
        assert_eq!(disabled.cost_threshold_usd, 1.5);
        let malformed = ModelConfig::parse(
            "agent: {empty_response_guard: {enabled: maybe, cost_threshold_usd: -1}}",
        )
        .unwrap()
        .empty_response_guard;
        assert!(malformed.enabled);
        assert_eq!(malformed.cost_threshold_usd, 0.25);
    }

    #[test]
    fn reads_the_summary_model_from_the_main_route_only() {
        let parse = |yaml: &str| ModelConfig::parse(yaml).unwrap().compression.summary_model;
        assert_eq!(
            parse("auxiliary: {compression: {provider: auto, model: cheap}}"),
            Some("cheap".to_owned())
        );
        assert_eq!(
            parse("compression: {enabled: true}\nauxiliary: {compression: {model: ' cheap '}}"),
            Some("cheap".to_owned())
        );
        assert_eq!(parse("auxiliary: {compression: {model: ''}}"), None);
        assert_eq!(
            parse("auxiliary: {compression: {provider: openrouter, model: cheap}}"),
            None
        );
        assert_eq!(
            parse("auxiliary: {compression: {base_url: 'http://x', model: cheap}}"),
            None
        );
        assert_eq!(parse("model: m"), None);
    }

    #[test]
    fn reads_the_auxiliary_compression_route() {
        let parse = |yaml: &str| ModelConfig::parse(yaml).unwrap().compression.auxiliary;
        assert_eq!(parse("auxiliary: {compression: {model: cheap}}"), None);
        assert_eq!(parse("auxiliary: {compression: {provider: auto}}"), None);
        let route = parse(
            "auxiliary:\n  compression:\n    provider: OpenRouter\n    model: cheap\n    base_url: ' http://x/v1 '\n    key_env: K\n    api_mode: responses\n",
        )
        .unwrap();
        assert_eq!(route.provider.as_deref(), Some("openrouter"));
        assert_eq!(route.model.as_deref(), Some("cheap"));
        assert_eq!(route.base_url.as_deref(), Some("http://x/v1"));
        assert_eq!(route.key_env.as_deref(), Some("K"));
        assert_eq!(route.api_mode.as_deref(), Some("responses"));
        assert_eq!(
            parse("auxiliary: {compression: {api_key: sk}}")
                .unwrap()
                .api_key
                .as_deref(),
            Some("sk")
        );
    }

    #[test]
    fn parses_reasoning_effort_like_pinned_python() {
        use super::ReasoningConfig::{Disabled, Effort};
        let parse = |yaml: &str| ModelConfig::parse(yaml).unwrap().reasoning;
        assert_eq!(
            parse("agent: {reasoning_effort: HIGH}"),
            Some(Effort("high".into()))
        );
        assert_eq!(parse("agent: {reasoning_effort: none}"), Some(Disabled));
        assert_eq!(parse("agent: {reasoning_effort: false}"), Some(Disabled));
        assert_eq!(parse("agent: {reasoning_effort: off}"), Some(Disabled));
        assert_eq!(parse("agent: {reasoning_effort: disabled}"), Some(Disabled));
        assert_eq!(parse("agent: {reasoning_effort: true}"), None);
        assert_eq!(parse("agent: {reasoning_effort: hgih}"), None);
        assert_eq!(parse("agent: {reasoning_effort: ''}"), None);
        assert_eq!(parse("agent: {reasoning_effort: null}"), None);
        assert_eq!(parse("reasoning_effort: high"), None);
        assert_eq!(
            parse("agent: {reasoning_effort: {enabled: true, effort: Fast}}"),
            Some(Effort("Fast".into()))
        );
        assert_eq!(
            parse("agent: {reasoning_effort: {enabled: false, effort: high}}"),
            Some(Disabled)
        );
        assert_eq!(parse("agent: {reasoning_effort: {enabled: true}}"), None);
    }

    #[test]
    fn resolves_profile_model_reasoning_overrides_with_python_precedence() {
        use super::ReasoningConfig::{Disabled, Effort};
        let config = ModelConfig::parse(
            "agent:\n  reasoning_effort: medium\n  reasoning_overrides:\n    openai/gpt-5.6-sol: high\n    gpt-5.6-sol: low\n",
        )
        .unwrap();
        assert_eq!(
            config.reasoning_for_model("openai/gpt-5.6-sol"),
            Some(Effort("high".into()))
        );
        assert_eq!(
            config.reasoning_for_model("gpt-5.6.sol"),
            Some(Effort("low".into()))
        );
        assert_eq!(
            config.reasoning_for_model("unknown"),
            Some(Effort("medium".into()))
        );

        let non_overlapping =
            ModelConfig::parse("agent:\n  reasoning_overrides:\n    model4.5-6: high\n").unwrap();
        assert_eq!(
            non_overlapping.reasoning_for_model("model4-5-6"),
            Some(Effort("high".into()))
        );

        let fallback = ModelConfig::parse(
            "agent:\n  reasoning_effort: medium\n  reasoning_overrides:\n    'local/qwen3.6:27b': high\n",
        )
        .unwrap();
        assert_eq!(
            fallback.reasoning_for_model("qwen3.6:27b"),
            Some(Effort("high".into()))
        );

        let disabled = ModelConfig::parse(
            "agent:\n  reasoning_effort: high\n  reasoning_overrides:\n    model-x: false\n",
        )
        .unwrap();
        assert_eq!(disabled.reasoning_for_model("model-x"), Some(Disabled));
    }

    #[test]
    fn invalid_model_override_falls_through_to_other_matches_and_global() {
        use super::ReasoningConfig::Effort;
        let config = ModelConfig::parse(
            "agent:\n  reasoning_effort: high\n  reasoning_overrides:\n    openrouter/provider/model-x: typo\n    model-x: low\n",
        )
        .unwrap();
        assert_eq!(
            config.reasoning_for_model("openrouter/provider/model-x"),
            Some(Effort("low".into()))
        );
        let config = ModelConfig::parse(
            "agent:\n  reasoning_effort: high\n  reasoning_overrides:\n    model-x: typo\n",
        )
        .unwrap();
        assert_eq!(
            config.reasoning_for_model("model-x"),
            Some(Effort("high".into()))
        );
    }
}

#[cfg(test)]
mod header_tests {
    use super::{ModelConfig, parse_service_tier};

    #[test]
    fn parses_native_provider_settings_and_sections() {
        let config = ModelConfig::parse(
            "model:\n  provider: bedrock\n  region: eu-west-1\n  deployment: my-deploy\n  api_version: 2025-04-01-preview\n  auth_mode: Entra_ID\n  credentials: ~/.aws/credentials\n  profile: work\n  api_key: inline-key\n  key_env: MY_KEY_ENV\n  project_id: gcp-project\n  extra_headers:\n    X-Team: blue\nbedrock:\n  region: us-east-2\n  guardrail:\n    guardrail_identifier: guard-1\n    guardrail_version: '2'\n    stream_processing_mode: sync\n    trace: enabled\nvertex:\n  project_id: vertex-project\n  region: us-central1\n",
        )
        .unwrap();
        let native = &config.native;
        assert_eq!(native.region.as_deref(), Some("eu-west-1"));
        assert_eq!(native.deployment.as_deref(), Some("my-deploy"));
        assert_eq!(native.api_version.as_deref(), Some("2025-04-01-preview"));
        assert_eq!(native.auth_mode.as_deref(), Some("entra_id"));
        assert_eq!(native.credentials.as_deref(), Some("~/.aws/credentials"));
        assert_eq!(native.profile.as_deref(), Some("work"));
        assert_eq!(native.api_key.as_deref(), Some("inline-key"));
        assert_eq!(native.key_env.as_deref(), Some("MY_KEY_ENV"));
        assert_eq!(native.project_id.as_deref(), Some("gcp-project"));
        assert!(native.has_guardrail());
        assert_eq!(native.guardrail_identifier.as_deref(), Some("guard-1"));
        assert_eq!(native.guardrail_version.as_deref(), Some("2"));
        assert_eq!(
            native.guardrail_stream_processing_mode.as_deref(),
            Some("sync")
        );
        assert_eq!(native.guardrail_trace.as_deref(), Some("enabled"));
        assert_eq!(
            config.default_headers,
            [("X-Team".to_owned(), "blue".to_owned())]
        );

        let bedrock_only = ModelConfig::parse(
            "model: {provider: bedrock}\nbedrock:\n  region: eu-central-1\nvertex:\n  project_id: p\n  region: global\n",
        )
        .unwrap();
        assert_eq!(bedrock_only.native.region.as_deref(), Some("eu-central-1"));
        assert_eq!(bedrock_only.native.project_id.as_deref(), Some("p"));

        let vertex_only = ModelConfig::parse(
            "model: {provider: vertex}\nvertex:\n  project_id: p\n  region: global\n",
        )
        .unwrap();
        assert_eq!(vertex_only.native.region.as_deref(), Some("global"));
        assert_eq!(vertex_only.native.project_id.as_deref(), Some("p"));

        let azure = ModelConfig::parse(
            "model:\n  provider: azure-foundry\n  auth_mode: entra_id\n  entra:\n    scope: https://custom.example/.default\n",
        )
        .unwrap();
        assert_eq!(
            azure.native.entra_scope.as_deref(),
            Some("https://custom.example/.default")
        );
    }

    #[test]
    fn auxiliary_routes_parse_native_overrides_and_merge_over_main_config() {
        let config = ModelConfig::parse(
            "model:\n  provider: bedrock\n  region: us-east-1\n  profile: main\nbedrock:\n  region: eu-west-1\nauxiliary:\n  compression:\n    provider: bedrock\n    model: cheap\n    region: ap-southeast-2\n    profile: aux\n    credentials: /tmp/aux-creds\n    deployment: deploy\n    api_version: 2025-04-01-preview\n    auth_mode: Entra_ID\n    project_id: proj\n    entra:\n      scope: https://custom.example/.default\n",
        )
        .unwrap();
        let route = config.compression.auxiliary.as_ref().expect("route");
        let merged = route.merged_native(&config.native);
        assert_eq!(merged.region.as_deref(), Some("ap-southeast-2"));
        assert_eq!(merged.profile.as_deref(), Some("aux"));
        assert_eq!(merged.credentials.as_deref(), Some("/tmp/aux-creds"));
        assert_eq!(merged.deployment.as_deref(), Some("deploy"));
        assert_eq!(merged.api_version.as_deref(), Some("2025-04-01-preview"));
        assert_eq!(merged.auth_mode.as_deref(), Some("entra_id"));
        assert_eq!(merged.project_id.as_deref(), Some("proj"));
        assert_eq!(
            merged.entra_scope.as_deref(),
            Some("https://custom.example/.default")
        );
        let plain = ModelConfig::parse(
            "model: {provider: bedrock, region: us-east-1}\nauxiliary: {compression: {provider: bedrock, model: cheap}}\n",
        )
        .unwrap();
        let merged = plain
            .compression
            .auxiliary
            .as_ref()
            .unwrap()
            .merged_native(&plain.native);
        assert_eq!(merged.region.as_deref(), Some("us-east-1"));
    }

    #[test]
    fn parses_model_default_headers_with_extra_headers_alias_winning() {
        let config = ModelConfig::parse(
            "model:\n  default_headers:\n    X-Title: base\n    X-Team: blue\n    X-Count: 3\n    X-On: true\n  extra_headers:\n    X-Title: alias\n    X-Empty: null\n",
        )
        .unwrap();
        assert_eq!(
            config.default_headers,
            [
                ("X-Title".to_owned(), "alias".to_owned()),
                ("X-Team".to_owned(), "blue".to_owned()),
                ("X-Count".to_owned(), "3".to_owned()),
                ("X-On".to_owned(), "True".to_owned()),
            ]
        );
        assert!(
            ModelConfig::parse("model: {default: m}\n")
                .unwrap()
                .default_headers
                .is_empty()
        );
    }

    #[test]
    fn parses_agent_service_tier_canonical_words() {
        assert_eq!(
            ModelConfig::parse("agent: {service_tier: fast}")
                .unwrap()
                .service_tier
                .as_deref(),
            Some("priority")
        );
        assert_eq!(
            ModelConfig::parse("agent: {service_tier: UltraFast}")
                .unwrap()
                .service_tier
                .as_deref(),
            Some("ultrafast")
        );
        assert_eq!(
            ModelConfig::parse("agent: {service_tier: auto}")
                .unwrap()
                .service_tier
                .as_deref(),
            Some("auto")
        );
        assert_eq!(
            ModelConfig::parse("agent: {service_tier: cold}")
                .unwrap()
                .service_tier
                .as_deref(),
            Some("cold")
        );
        for raw in ["normal", "off", "standard", "bogus", ""] {
            assert_eq!(parse_service_tier(raw), None, "{raw}");
            assert_eq!(
                ModelConfig::parse(&format!("agent: {{service_tier: '{raw}'}}"))
                    .unwrap()
                    .service_tier,
                None
            );
        }
    }
}
