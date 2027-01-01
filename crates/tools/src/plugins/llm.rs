//! Host-owned plugin LLM facade (`ctx.llm`).
//!
//! Mirrors upstream `agent/plugin_llm.py`: per-plugin trust flags under
//! `plugins.entries.<id>.llm` gate every provider/model/agent-id/profile override and auxiliary
//! task route (fail closed when unset or malformed). The host owns routing/auth via an injected
//! [`PluginLlmBackend`]; plugins only receive the result text, attribution, token usage and audit
//! metadata, never credentials. Structured-output parsing and schema validation happen in the
//! worker (`worker_entry.py`) after the trust gate passes here.

use std::collections::BTreeSet;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::worker::WorkerError;

const BUILTIN_AUX_TASK_KEYS: [&str; 14] = hermes_config::auxiliary_task::BUILTIN_AUX_TASK_KEYS;
const DEFAULT_LLM_TIMEOUT_SECONDS: f64 = 120.0;
const MAX_LLM_TIMEOUT_SECONDS: f64 = 600.0;
const MAX_LLM_MESSAGES: usize = 512;

/// Token + cost usage reported by a backend (every field optional).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginLlmUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cost_usd: Option<f64>,
}

/// Result returned by an injected host LLM backend.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginLlmResponse {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub usage: PluginLlmUsage,
}

/// One trust-gated LLM call handed to the host backend.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginLlmCall {
    pub plugin_key: String,
    pub method: String,
    pub messages: Vec<Value>,
    pub provider_override: Option<String>,
    pub model_override: Option<String>,
    pub agent_id: Option<String>,
    pub profile_override: Option<String>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub timeout: Option<f64>,
    pub extra_body: Option<Value>,
    pub task: Option<String>,
    pub purpose: Option<String>,
}

/// Injectable host-side LLM caller (tests use a deterministic fake; production can wire the
/// native auxiliary client). Failures are bounded strings and must never contain credentials.
#[async_trait]
pub trait PluginLlmBackend: Send + Sync {
    async fn complete(&self, call: PluginLlmCall) -> Result<PluginLlmResponse, String>;
}

type EffectiveOverrides = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TrustPolicy {
    pub plugin_id: String,
    pub allow_provider_override: bool,
    pub allowed_providers: Option<BTreeSet<String>>,
    pub allow_any_provider: bool,
    pub allow_model_override: bool,
    pub allowed_models: Option<BTreeSet<String>>,
    pub allow_any_model: bool,
    pub allow_agent_id_override: bool,
    pub allow_profile_override: bool,
    pub allow_task_override: bool,
}

fn coerce_allowlist(raw: Option<&Value>) -> (Option<BTreeSet<String>>, bool) {
    let Some(Value::Array(items)) = raw else {
        return (None, false);
    };
    let mut allowed = BTreeSet::new();
    let mut any = false;
    for item in items {
        let Some(text) = item.as_str() else {
            continue;
        };
        let clean = text.trim().to_ascii_lowercase();
        if clean == "*" {
            any = true;
        } else if !clean.is_empty() {
            allowed.insert(clean);
        }
    }
    (Some(allowed), any)
}

fn flag(block: &Map<String, Value>, key: &str) -> bool {
    block.get(key).and_then(Value::as_bool).unwrap_or(false)
}

impl TrustPolicy {
    /// Resolve `plugins.entries.<plugin_id>.llm` from a parsed config mapping. A missing or
    /// malformed block is fully restrictive (every override denied).
    pub fn from_config(config: &Value, plugin_id: &str, manifest_name: Option<&str>) -> Self {
        let entry = config
            .get("plugins")
            .and_then(|plugins| plugins.get("entries"))
            .and_then(Value::as_object)
            .and_then(|entries| {
                entries
                    .get(plugin_id)
                    .or_else(|| manifest_name.and_then(|name| entries.get(name)))
            });
        let Some(block) = entry
            .and_then(|entry| entry.get("llm"))
            .and_then(Value::as_object)
        else {
            return Self {
                plugin_id: plugin_id.to_owned(),
                ..Self::default()
            };
        };
        let (allowed_providers, allow_any_provider) =
            coerce_allowlist(block.get("allowed_providers"));
        let (allowed_models, allow_any_model) = coerce_allowlist(block.get("allowed_models"));
        Self {
            plugin_id: plugin_id.to_owned(),
            allow_provider_override: flag(block, "allow_provider_override"),
            allowed_providers,
            allow_any_provider,
            allow_model_override: flag(block, "allow_model_override"),
            allowed_models,
            allow_any_model,
            allow_agent_id_override: flag(block, "allow_agent_id_override"),
            allow_profile_override: flag(block, "allow_profile_override"),
            allow_task_override: flag(block, "allow_task_override"),
        }
    }

    fn denied(plugin_id: &str, what: &str, flag_name: &str) -> WorkerError {
        WorkerError::Remote {
            type_name: "PluginLlmTrustError".to_owned(),
            message: format!(
                "Plugin {plugin_id:?} cannot {what} (set plugins.entries.{plugin_id}.llm.{flag_name} to true to allow)."
            ),
        }
    }

    fn gate_ref(&self, kind: &str, requested: Option<&str>) -> Result<Option<String>, WorkerError> {
        let Some(raw) = requested.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        let allow_flag = format!("allow_{kind}_override");
        if !match kind {
            "provider" => self.allow_provider_override,
            "model" => self.allow_model_override,
            _ => false,
        } {
            return Err(Self::denied(
                &self.plugin_id,
                &format!("override the {kind}"),
                &allow_flag,
            ));
        }
        let allowed = match kind {
            "provider" => &self.allowed_providers,
            _ => &self.allowed_models,
        };
        let allow_any = match kind {
            "provider" => self.allow_any_provider,
            _ => self.allow_any_model,
        };
        if !allow_any
            && allowed
                .as_ref()
                .is_some_and(|allowed| !allowed.contains(&raw.to_ascii_lowercase()))
        {
            let plural = if kind == "provider" {
                "providers"
            } else {
                "models"
            };
            return Err(WorkerError::Remote {
                type_name: "PluginLlmTrustError".to_owned(),
                message: format!(
                    "Plugin {:?} {kind} override {raw:?} is not in plugins.entries.{}.llm.allowed_{plural}.",
                    self.plugin_id, self.plugin_id
                ),
            });
        }
        Ok(Some(raw.to_owned()))
    }

    /// Gate provider/model/agent_id/profile overrides independently, in upstream order.
    pub(crate) fn check_overrides(
        &self,
        provider: Option<&str>,
        model: Option<&str>,
        agent_id: Option<&str>,
        profile: Option<&str>,
    ) -> Result<EffectiveOverrides, WorkerError> {
        let provider = self.gate_ref("provider", provider)?;
        let model = self.gate_ref("model", model)?;
        let agent_id = agent_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if agent_id.is_some() && !self.allow_agent_id_override {
            return Err(Self::denied(
                &self.plugin_id,
                "run completions against a non-default agent id",
                "allow_agent_id_override",
            ));
        }
        let profile = profile
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if profile.is_some() && !self.allow_profile_override {
            return Err(Self::denied(
                &self.plugin_id,
                "override the auth profile",
                "allow_profile_override",
            ));
        }
        Ok((provider, model, agent_id, profile))
    }

    /// Gate an auxiliary task slot: blank/`auto` stays on the main path, a task this plugin
    /// registered is always allowed, a built-in key needs `allow_task_override`, anything else
    /// fails closed rather than silently downgrading.
    pub(crate) fn check_task(
        &self,
        requested_task: Option<&str>,
        owned_tasks: &BTreeSet<String>,
    ) -> Result<Option<String>, WorkerError> {
        let Some(task) = requested_task
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        if task.eq_ignore_ascii_case("auto") {
            return Ok(None);
        }
        if owned_tasks.contains(task) {
            return Ok(Some(task.to_owned()));
        }
        if BUILTIN_AUX_TASK_KEYS.contains(&task) {
            if self.allow_task_override {
                return Ok(Some(task.to_owned()));
            }
            return Err(Self::denied(
                &self.plugin_id,
                &format!("route through the built-in auxiliary task {task:?}"),
                "allow_task_override",
            ));
        }
        Err(WorkerError::Remote {
            type_name: "PluginLlmTrustError".to_owned(),
            message: format!(
                "Plugin {:?} cannot route through auxiliary task {task:?} — a plugin may only pass a task key it registered itself via ctx.register_auxiliary_task() (or a built-in key when plugins.entries.{}.llm.allow_task_override is true).",
                self.plugin_id, self.plugin_id
            ),
        })
    }
}

fn remote(type_name: &str, message: impl Into<String>) -> WorkerError {
    WorkerError::Remote {
        type_name: type_name.to_owned(),
        message: message.into(),
    }
}

fn optional_string(params: &Value, key: &str) -> Result<Option<String>, WorkerError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(remote(
            "ValueError",
            format!("plugin LLM parameter {key:?} must be a string or null"),
        )),
    }
}

fn optional_f64(params: &Value, key: &str) -> Result<Option<f64>, WorkerError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number.as_f64().map(Some).ok_or_else(|| {
            remote(
                "ValueError",
                format!("plugin LLM parameter {key:?} must be a finite number"),
            )
        }),
        Some(_) => Err(remote(
            "ValueError",
            format!("plugin LLM parameter {key:?} must be a number or null"),
        )),
    }
}

fn optional_u64(params: &Value, key: &str) -> Result<Option<u64>, WorkerError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number.as_u64().map(Some).ok_or_else(|| {
            remote(
                "ValueError",
                format!("plugin LLM parameter {key:?} must be a non-negative integer"),
            )
        }),
        Some(_) => Err(remote(
            "ValueError",
            format!("plugin LLM parameter {key:?} must be an integer or null"),
        )),
    }
}

/// Parse and trust-gate one host `llm_complete` request into a backend call.
pub(crate) fn build_llm_call(
    params: &Value,
    plugin_key: &str,
    manifest_name: Option<&str>,
    config: &Value,
    owned_tasks: &BTreeSet<String>,
) -> Result<PluginLlmCall, WorkerError> {
    let Some(object) = params.as_object() else {
        return Err(remote("ValueError", "plugin LLM request must be an object"));
    };
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("complete");
    if !matches!(method, "complete" | "complete_structured") {
        return Err(remote(
            "ValueError",
            format!("unknown plugin LLM method {method:?}"),
        ));
    }
    let Some(Value::Array(messages)) = object.get("messages") else {
        return Err(remote(
            "ValueError",
            "plugin LLM call requires a messages list",
        ));
    };
    if messages.len() > MAX_LLM_MESSAGES {
        return Err(remote(
            "ValueError",
            format!("plugin LLM call exceeds {MAX_LLM_MESSAGES} messages"),
        ));
    }
    if messages.iter().any(|message| !message.is_object()) {
        return Err(remote("ValueError", "plugin LLM messages must be objects"));
    }
    let extra_body = match object.get("extra_body") {
        None | Some(Value::Null) => None,
        Some(value) if value.is_object() => Some(value.clone()),
        Some(_) => {
            return Err(remote(
                "ValueError",
                "plugin LLM extra_body must be an object or null",
            ));
        }
    };
    let policy = TrustPolicy::from_config(config, plugin_key, manifest_name);
    let task = policy.check_task(optional_string(params, "task")?.as_deref(), owned_tasks)?;
    let (provider_override, model_override, agent_id, profile_override) = policy.check_overrides(
        optional_string(params, "provider")?.as_deref(),
        optional_string(params, "model")?.as_deref(),
        optional_string(params, "agent_id")?.as_deref(),
        optional_string(params, "profile")?.as_deref(),
    )?;
    let temperature = optional_f64(params, "temperature")?;
    if temperature.is_some_and(|value| !value.is_finite()) {
        return Err(remote(
            "ValueError",
            "plugin LLM temperature must be finite",
        ));
    }
    let max_tokens = optional_u64(params, "max_tokens")?;
    let timeout = optional_f64(params, "timeout")?;
    if timeout.is_some_and(|value| !value.is_finite() || value <= 0.0) {
        return Err(remote(
            "ValueError",
            "plugin LLM timeout must be a positive number",
        ));
    }
    let purpose = optional_string(params, "purpose")?;
    Ok(PluginLlmCall {
        plugin_key: plugin_key.to_owned(),
        method: method.to_owned(),
        messages: messages.clone(),
        provider_override,
        model_override,
        agent_id,
        profile_override,
        temperature,
        max_tokens,
        timeout,
        extra_body,
        task,
        purpose,
    })
}

fn normalize_usage(mut usage: PluginLlmUsage) -> PluginLlmUsage {
    if usage.total_tokens == 0 {
        usage.total_tokens = usage.input_tokens.saturating_add(usage.output_tokens);
    }
    usage
}

/// Execute one trust-gated plugin LLM call against an injected backend and build the wire result.
pub(crate) async fn execute_llm_call(
    call: PluginLlmCall,
    backend: Option<&std::sync::Arc<dyn PluginLlmBackend>>,
    schema_name: Option<&str>,
) -> Result<Value, WorkerError> {
    let Some(backend) = backend else {
        return Err(WorkerError::Config(
            "plugin LLM backend is not configured; ctx.llm is unavailable in this host".to_owned(),
        ));
    };
    let timeout_seconds = call
        .timeout
        .unwrap_or(DEFAULT_LLM_TIMEOUT_SECONDS)
        .clamp(1.0, MAX_LLM_TIMEOUT_SECONDS);
    let plugin_id = call.plugin_key.clone();
    let effective_profile = call.profile_override.clone();
    let effective_task = call.task.clone();
    let effective_agent = call.agent_id.clone();
    let provider_override = call.provider_override.clone();
    let model_override = call.model_override.clone();
    let purpose = call.purpose.clone();
    let structured = call.method == "complete_structured";
    let response = match tokio::time::timeout(
        Duration::from_secs_f64(timeout_seconds),
        backend.complete(call),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            let bounded: String = error.chars().take(512).collect();
            return Err(remote(
                "RuntimeError",
                format!("plugin LLM backend failed: {bounded}"),
            ));
        }
        Err(_) => {
            return Err(remote(
                "TimeoutError",
                format!("plugin LLM request timed out after {timeout_seconds:.1}s"),
            ));
        }
    };
    let provider = response
        .provider
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or(provider_override)
        .unwrap_or_else(|| "auto".to_owned());
    let model = response
        .model
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or(model_override)
        .unwrap_or_else(|| "default".to_owned());
    let usage = normalize_usage(response.usage);
    let mut audit = Map::new();
    audit.insert("plugin_id".to_owned(), json!(plugin_id));
    audit.insert("purpose".to_owned(), json!(purpose.unwrap_or_default()));
    audit.insert(
        "profile".to_owned(),
        json!(effective_profile.unwrap_or_default()),
    );
    audit.insert("task".to_owned(), json!(effective_task.unwrap_or_default()));
    if structured {
        audit.insert(
            "schema_name".to_owned(),
            json!(schema_name.unwrap_or_default()),
        );
    }
    Ok(json!({
        "text": response.text,
        "provider": provider,
        "model": model,
        "agent_id": effective_agent.unwrap_or_else(|| "default".to_owned()),
        "usage": usage,
        "audit": Value::Object(audit),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trust_policy_defaults_fail_closed_and_gates_independently() {
        let policy = TrustPolicy::from_config(&json!({}), "p", None);
        assert_eq!(
            policy.check_overrides(None, None, None, None).unwrap(),
            (None, None, None, None)
        );
        let error = policy
            .check_overrides(Some("anthropic"), None, None, None)
            .unwrap_err();
        assert!(
            error.to_string().contains("cannot override the provider"),
            "{error}"
        );
        assert!(policy.check_overrides(None, Some("m"), None, None).is_err());
        assert!(
            policy
                .check_overrides(None, None, Some("ada"), None)
                .is_err()
        );
        assert!(
            policy
                .check_overrides(None, None, None, Some("work"))
                .is_err()
        );

        let config = json!({
            "plugins": {"entries": {"p": {"llm": {
                "allow_model_override": true,
                "allowed_models": ["GPT-4o"],
            }}}}
        });
        let policy = TrustPolicy::from_config(&config, "p", None);
        assert_eq!(
            policy
                .check_overrides(None, Some("gpt-4o"), None, None)
                .unwrap()
                .1,
            Some("gpt-4o".to_owned())
        );
        assert!(policy.check_overrides(Some("x"), None, None, None).is_err());
        assert!(
            policy
                .check_overrides(None, Some("other"), None, None)
                .is_err()
        );
    }

    #[test]
    fn allowlist_star_accepts_any_and_task_ownership_is_enforced() {
        let config = json!({
            "plugins": {"entries": {"p": {"llm": {
                "allow_provider_override": true,
                "allowed_providers": ["*"],
                "allow_task_override": true,
            }}}}
        });
        let policy = TrustPolicy::from_config(&config, "p", None);
        assert_eq!(
            policy
                .check_overrides(Some("OpenRouter"), None, None, None)
                .unwrap()
                .0,
            Some("OpenRouter".to_owned())
        );
        let mut owned = BTreeSet::new();
        owned.insert("mine".to_owned());
        assert_eq!(
            policy.check_task(Some("mine"), &owned).unwrap(),
            Some("mine".to_owned())
        );
        assert_eq!(policy.check_task(Some("auto"), &owned).unwrap(), None);
        assert_eq!(
            policy.check_task(Some("vision"), &owned).unwrap(),
            Some("vision".to_owned())
        );
        assert!(policy.check_task(Some("foreign"), &owned).is_err());

        let strict = TrustPolicy::from_config(&json!({}), "p", None);
        assert!(strict.check_task(Some("vision"), &owned).is_err());
        assert_eq!(
            strict.check_task(Some("mine"), &owned).unwrap(),
            Some("mine".to_owned())
        );
    }

    #[test]
    fn build_call_validates_shapes_and_returns_effective_overrides() {
        let config = json!({
            "plugins": {"entries": {"p": {"llm": {
                "allow_provider_override": true,
                "allowed_providers": ["openrouter"],
                "allow_model_override": true,
                "allow_agent_id_override": true,
                "allow_profile_override": true,
                "allow_task_override": true,
            }}}}
        });
        let params = json!({
            "method": "complete",
            "messages": [{"role": "user", "content": "hi"}],
            "provider": "openrouter",
            "model": "m",
            "agent_id": "ada",
            "profile": "work",
            "task": "vision",
            "temperature": 0.2,
            "max_tokens": 64,
            "purpose": "test",
        });
        let call = build_llm_call(&params, "p", None, &config, &BTreeSet::new()).unwrap();
        assert_eq!(call.provider_override.as_deref(), Some("openrouter"));
        assert_eq!(call.model_override.as_deref(), Some("m"));
        assert_eq!(call.agent_id.as_deref(), Some("ada"));
        assert_eq!(call.profile_override.as_deref(), Some("work"));
        assert_eq!(call.task.as_deref(), Some("vision"));
        assert!(
            build_llm_call(
                &json!({"messages": "nope"}),
                "p",
                None,
                &config,
                &BTreeSet::new()
            )
            .is_err()
        );
        assert!(
            build_llm_call(
                &json!({"method": "other", "messages": []}),
                "p",
                None,
                &config,
                &BTreeSet::new()
            )
            .is_err()
        );
    }
}
