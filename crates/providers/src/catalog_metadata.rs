//! Model-picker metadata composition (`hermes_cli/inventory.py` decorators).
//!
//! Joins the models.dev registry, pricing conversion, credential-pool limit state and cached
//! account-usage windows into the JSON shapes `/api/model/options` and `hermes model --json`
//! expose per provider row. All functions are read-only: no pool mutation, no network and no
//! credential material in any returned value.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::catalog;
use crate::models_dev::{self, ModelInfo};
use crate::pool::{self, Pool, PoolLimitState, STATUS_DEAD, STATUS_EXHAUSTED, Strategy};
use crate::pricing;
use crate::usage_windows::{self, UsageCache};

/// Provider row capability map `{model: {fast, reasoning, ultra_fast?, ...}}` matching
/// `inventory._apply_capabilities` (reasoning defaults true when the catalog is silent).
pub fn capabilities_map(
    registry: &Value,
    provider: &str,
    models: &[String],
    config: Option<&Value>,
) -> Value {
    let mut out = Map::new();
    for model in models {
        let reasoning = models_dev::get_model_capabilities(registry, provider, model, config)
            .and_then(|capabilities| capabilities.supports_reasoning)
            .unwrap_or(true);
        let fast = catalog::is_openai_fast_model(model);
        let mut entry = Map::new();
        entry.insert("fast".to_owned(), Value::Bool(fast));
        entry.insert("reasoning".to_owned(), Value::Bool(reasoning));
        if fast && catalog::model_supports_ultrafast(model) {
            entry.insert("ultrafast".to_owned(), Value::Bool(true));
        }
        out.insert(model.clone(), Value::Object(entry));
    }
    Value::Object(out)
}

/// Richer per-model metadata map (`model_metadata`) for rows.
pub fn model_metadata_map(
    registry: &Value,
    provider: &str,
    models: &[String],
    config: Option<&Value>,
) -> Value {
    let mut out = Map::new();
    for model in models {
        let Some(info) = models_dev::get_model_info(registry, provider, model, config) else {
            continue;
        };
        out.insert(model.clone(), model_info_json(&info));
    }
    Value::Object(out)
}

/// Serialize one [`ModelInfo`] into the capability/metadata JSON shape.
pub fn model_info_json(info: &ModelInfo) -> Value {
    json!({
        "id": info.id,
        "name": info.name,
        "provider_id": info.provider_id,
        "family": info.family,
        "context_window": info.context_window,
        "max_output_tokens": if info.max_output > 0 { Some(info.max_output) } else { None },
        "max_input_tokens": info.max_input,
        "supports_tools": info.tool_call,
        "supports_vision": info.supports_vision(),
        "supports_pdf": info.supports_pdf(),
        "supports_audio_input": info.supports_audio_input(),
        "supports_reasoning": info.reasoning,
        "supports_structured_output": info.structured_output,
        "supports_temperature": info.temperature,
        "open_weights": info.open_weights,
        "attachment": info.attachment,
        "input_modalities": info.input_modalities,
        "output_modalities": info.output_modalities,
        "release_date": info.release_date,
        "knowledge_cutoff": info.knowledge_cutoff,
        "status": info.status,
        "interleaved": info.interleaved,
        "cost": {
            "input": info.cost_input,
            "output": info.cost_output,
            "cache_read": info.cost_cache_read,
            "cache_write": info.cost_cache_write,
        },
        "capabilities_summary": info.format_capabilities(),
        "capabilities": {
            "supports_tools": info.tool_call,
            "supports_vision": info.supports_vision(),
            "supports_reasoning": info.reasoning,
            "context_window": info.context_window,
            "max_output_tokens": if info.max_output > 0 { Some(info.max_output) } else { None },
            "model_family": info.family,
        },
    })
}

/// Non-secret credential-pool summary plus the upstream `limit` chip object.
pub fn pool_summary_and_limit(
    root: &Path,
    provider: &str,
    models: &[String],
    now: f64,
) -> Option<(Value, Option<Value>)> {
    let strategy = Strategy::for_profile(root, provider);
    let pool = Pool::load(root, provider, strategy).ok()?;
    if pool.is_empty() {
        return None;
    }
    let sole = pool
        .entries()
        .iter()
        .filter(|entry| entry.last_status.as_deref() != Some(STATUS_DEAD))
        .count()
        <= 1;
    let mut entries = Vec::new();
    let mut available = 0usize;
    let mut exhausted = 0usize;
    let mut dead = 0usize;
    for credential in pool.entries() {
        let state = match credential.last_status.as_deref() {
            Some(STATUS_DEAD) => {
                dead += 1;
                "dead"
            }
            Some(STATUS_EXHAUSTED)
                if credential
                    .exhausted_until(sole)
                    .is_some_and(|until| now < until) =>
            {
                exhausted += 1;
                "exhausted"
            }
            Some(STATUS_EXHAUSTED) => {
                if !credential.runtime_key().trim().is_empty() {
                    available += 1;
                }
                "ok"
            }
            _ => {
                if !credential.runtime_key().trim().is_empty() {
                    available += 1;
                }
                "ok"
            }
        };
        let mut row = Map::new();
        row.insert("id".to_owned(), Value::String(credential.id.clone()));
        row.insert("label".to_owned(), Value::String(credential.label.clone()));
        row.insert("state".to_owned(), Value::String(state.to_owned()));
        row.insert(
            "auth_type".to_owned(),
            Value::String(credential.auth_type.clone()),
        );
        row.insert(
            "source".to_owned(),
            Value::String(credential.source.clone()),
        );
        row.insert("priority".to_owned(), json!(credential.priority));
        row.insert("request_count".to_owned(), json!(credential.request_count));
        row.insert(
            "last_error_code".to_owned(),
            credential
                .last_error_code
                .map_or(Value::Null, |code| json!(code)),
        );
        let cooldown = if state == "exhausted" {
            credential
                .exhausted_until(sole)
                .map(usage_windows::epoch_to_iso)
        } else {
            None
        };
        row.insert(
            "exhausted_until".to_owned(),
            cooldown.map_or(Value::Null, Value::String),
        );
        if let Some(cooldowns) = credential
            .extra
            .get("model_cooldowns")
            .and_then(Value::as_object)
        {
            let mut active = Map::new();
            for (model, until) in cooldowns {
                if let Some(until) = until.as_f64().filter(|until| *until > now) {
                    active.insert(
                        model.clone(),
                        Value::String(usage_windows::epoch_to_iso(until)),
                    );
                }
            }
            if !active.is_empty() {
                row.insert("model_cooldowns".to_owned(), Value::Object(active));
            }
        }
        entries.push(Value::Object(row));
    }
    let summary = json!({
        "provider": provider,
        "strategy": strategy.name(),
        "count": pool.entries().len(),
        "available": available,
        "exhausted": exhausted,
        "dead": dead,
        "entries": entries,
    });
    let limit = pool.limit_state(models, now).map(|state| match state {
        PoolLimitState::Account { resets_at } => json!({
            "scope": "account",
            "resets_at": usage_windows::epoch_to_iso(resets_at),
        }),
        PoolLimitState::Models { models } => json!({
            "scope": "models",
            "models": models
                .into_iter()
                .map(|(model, until)| (model, Value::String(usage_windows::epoch_to_iso(until))))
                .collect::<Map<String, Value>>(),
        }),
    });
    Some((summary, limit))
}

fn snapshot_plan_usage(snapshot: Option<&usage_windows::UsageSnapshot>) -> Option<Value> {
    snapshot.and_then(|snapshot| snapshot.plan_usage.clone())
}

/// Attach the `usage` summary (single-account `windows` gauge, or per-account `accounts` when
/// the provider has a multi-entry credential pool) from the profile cache.
pub fn usage_summary(root: &Path, provider: &str, cache: &UsageCache, now: f64) -> Option<Value> {
    let strategy = Strategy::for_profile(root, provider);
    let pool = Pool::load(root, provider, strategy).ok();
    let pool_entries = pool
        .as_ref()
        .map(|pool| pool.entries().to_vec())
        .unwrap_or_default();
    let pooled_size = pool_entries.len();
    let stale_snapshot = cache.provider(provider);
    if pooled_size < 2 {
        let snapshot = stale_snapshot;
        let windows = usage_windows::wire_windows(snapshot, now);
        let plan_usage = snapshot_plan_usage(snapshot);
        if windows.is_empty() && plan_usage.is_none() {
            return None;
        }
        let mut usage = Map::new();
        if !windows.is_empty() {
            usage.insert("windows".to_owned(), Value::Array(windows));
        }
        if let Some(plan_usage) = plan_usage {
            usage.insert("plan_usage".to_owned(), plan_usage);
        }
        return Some(Value::Object(usage));
    }

    let sole = pool_entries
        .iter()
        .filter(|entry| entry.last_status.as_deref() != Some(STATUS_DEAD))
        .count()
        <= 1;
    let mut accounts: Vec<Value> = Vec::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for entry in &pool_entries {
        let identity =
            usage_windows::account_identity(provider, entry.runtime_key(), entry.id.as_str());
        let is_dead = entry.last_status.as_deref() == Some(STATUS_DEAD);
        let snapshot = if is_dead {
            None
        } else {
            cache.account(provider, &identity)
        };
        let stale = usage_windows::snapshot_is_stale(snapshot, now);
        let windows = if stale {
            Vec::new()
        } else {
            usage_windows::wire_windows(snapshot, now)
        };
        let live_cooldown = if is_dead {
            None
        } else {
            entry
                .exhausted_until(sole)
                .filter(|until| *until > now && *until < 1.0e12)
        };
        let quota_exhausted = usage_windows::account_window_exhausted(snapshot, now);
        let state = if is_dead {
            "unavailable"
        } else if live_cooldown.is_some() || quota_exhausted {
            "limited"
        } else if stale || windows.is_empty() {
            "unknown"
        } else {
            "ready"
        };
        let mut resets: Vec<(f64, String)> = Vec::new();
        if let Some(until) = live_cooldown {
            resets.push((until, usage_windows::epoch_to_iso(until)));
        }
        if let Some(reset) = usage_windows::exhausted_account_reset(snapshot, now) {
            let epoch =
                usage_windows::parse_timestamp(&Value::String(reset.clone())).unwrap_or(0.0);
            resets.push((epoch, reset));
        }
        resets.sort_by(|a, b| a.0.total_cmp(&b.0));
        let resets_at = resets.pop().map(|(_, text)| text);
        let row = json!({
            "id": identity,
            "label": entry.label,
            "windows": windows,
            "state": state,
            "resets_at": resets_at,
        });
        let rank = match state {
            "limited" => 3,
            "ready" => 2,
            "unknown" => 1,
            _ => 0,
        };
        if let Some(&index) = seen.get(&identity) {
            let existing_rank = accounts
                .get(index)
                .and_then(|existing| existing.get("state"))
                .and_then(Value::as_str)
                .map_or(0, |state| match state {
                    "limited" => 3,
                    "ready" => 2,
                    "unknown" => 1,
                    _ => 0,
                });
            if rank > existing_rank {
                accounts[index] = row;
            }
        } else {
            seen.insert(identity, accounts.len());
            accounts.push(row);
        }
    }
    if accounts.is_empty() {
        return None;
    }
    let mut usage = Map::new();
    usage.insert("accounts".to_owned(), Value::Array(accounts));
    if let Some(plan_usage) = snapshot_plan_usage(stale_snapshot) {
        usage.insert("plan_usage".to_owned(), plan_usage);
    }
    Some(Value::Object(usage))
}

/// Provider metadata block for `/api/model/options` rows (`provider_metadata`).
pub fn provider_metadata_json(
    registry: &Value,
    provider: &str,
    config: Option<&Value>,
) -> Option<Value> {
    let info = models_dev::get_provider_info(registry, provider, config)?;
    Some(json!({
        "id": info.id,
        "name": info.name,
        "env": info.env,
        "api": info.api,
        "doc": info.doc,
        "model_count": info.model_count,
    }))
}

/// Pricing map for a row: live catalog rows when supplied, else models.dev costs, else empty.
pub fn pricing_map(
    registry: &Value,
    provider: &str,
    models: &[String],
    config: Option<&Value>,
) -> Value {
    pricing::formatted_pricing_map(registry, provider, models, config)
}

/// [`pricing_map`] with live pricing rows layered over models.dev.
pub fn pricing_map_with_live(
    registry: &Value,
    provider: &str,
    models: &[String],
    config: Option<&Value>,
    live: Option<&BTreeMap<String, crate::pricing::PricingEntry>>,
) -> Value {
    pricing::formatted_pricing_map_with_live(registry, provider, models, config, live)
}

/// Shared `model_overrides` + models.dev capability lookup for `/api/model/info`.
pub fn model_info_for(
    registry: &Value,
    provider: &str,
    model: &str,
    config: Option<&Value>,
) -> Option<(ModelInfo, models_dev::ModelCapabilitiesInfo)> {
    let info = models_dev::get_model_info(registry, provider, model, config)?;
    let capabilities = models_dev::get_model_capabilities(registry, provider, model, config);
    capabilities.map(|capabilities| (info, capabilities))
}

/// `models_dev` cache variant used by read surfaces (never network I/O).
pub fn cached_registry(root: &Path, _config: &Value, now: f64) -> Value {
    models_dev::load_models_dev(root, None, now, false)
}

/// `is_local_server`: a local/LAN HTTP server, excluding external-process providers
/// (`agent.process_transport.is_local_server`).
pub fn is_local_server(base_url: &str, provider: &str) -> bool {
    let base_url = base_url.trim();
    if base_url.is_empty() {
        return false;
    }
    let provider = provider.trim().to_ascii_lowercase();
    if !provider.is_empty()
        && crate::provider_data::resolve_provider_data(&provider)
            .is_some_and(|data| data.auth_type == "external_process")
    {
        return false;
    }
    let normalized = if base_url.contains("://") {
        base_url.to_owned()
    } else {
        format!("http://{base_url}")
    };
    let Ok(url) = reqwest::Url::parse(&normalized) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "0.0.0.0")
        || host.ends_with(".docker.internal")
        || host.ends_with(".containers.internal")
        || host.ends_with(".lima.internal")
        || host.ends_with(".local")
        || (!host.is_empty() && !host.contains('.') && !host.contains(':'))
    {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(addr)) => {
            let [a, b, ..] = addr.octets();
            addr.is_private()
                || addr.is_loopback()
                || addr.is_link_local()
                || (a == 100 && (64..=127).contains(&b))
        }
        Ok(std::net::IpAddr::V6(addr)) => {
            addr.is_loopback() || (addr.segments()[0] & 0xffc0) == 0xfe80
        }
        Err(_) => false,
    }
}

/// Pool keys stored in `auth.json` without loading/mutating any pool.
pub fn stored_pool_providers(root: &Path) -> Vec<String> {
    pool::Pool::stored_keys(root).unwrap_or_default()
}
