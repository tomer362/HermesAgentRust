//! Dashboard model catalog, metadata, credential-pool/quota/usage summaries and model
//! assignment routes (`hermes_cli/web_routers/models.py` + `hermes_cli/inventory.py` +
//! `hermes_cli/web_server_config.py`).
//!
//! Bounded port:
//! * `GET /api/model/info` — offline context/capability resolution (models.dev disk cache,
//!   builtin metadata, `model_overrides`, context-length tables);
//! * `GET /api/model/options` / `/api/providers` / `/api/models` — provider rows enriched with
//!   models.dev metadata/pricing/capabilities, credential-pool summaries/limits, cached usage
//!   windows and aliases;
//! * `GET /api/model/recommended-default`;
//! * `GET /api/model/auxiliary`, `POST /api/model/set` (main + auxiliary scopes);
//! * `GET/PUT /api/model/moa` (normalized presets, reject-don't-repair validation).
//!
//! All writes go through the comment-preserving config editor under the shared profile write
//! lock; literal API keys are rejected and never persisted.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use hermes_config::auxiliary_task::{
    DASHBOARD_AUX_TASK_SLOTS, PluginAuxiliaryTask, auxiliary_task_config, is_dashboard_aux_task,
};
use hermes_config::document;
use hermes_config::moa::{normalize_moa_config, validate_moa_payload};
use hermes_config::model::ModelConfig;
use hermes_config::profile_config::read_config;
use hermes_providers::capabilities::EFFORT_LADDER;
use hermes_providers::pool::{Pool, Strategy};
use hermes_providers::{
    catalog, catalog_manifest, catalog_metadata, context_lengths, live_catalog, live_pricing,
    model_normalize, model_picker_usage, models_dev, pricing, usage_windows,
};
use hermes_tools::plugins::PluginHost;
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{json_error, query_bool, query_value, scope, state_write_lock, write_profile_config};

const MAX_MODEL_ASSIGNMENT_BODY_BYTES: usize = 64 * 1024;
const MAX_MOA_BODY_BYTES: usize = 256 * 1024;
const MAX_MODEL_NAME_CHARS: usize = 256;
const MAX_PROVIDER_CHARS: usize = 128;
const MAX_BASE_URL_CHARS: usize = 2048;

fn now_epoch() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

fn resolve_model_root(
    state: &GatewayState,
    query: &HashMap<String, String>,
) -> Result<PathBuf, Response> {
    scope::resolve_query(state, query, true).map(|scoped| scoped.root)
}

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

/// `(model, provider, base_url, config_context_length)` from a merged/raw config.
pub(super) fn model_fields(config: &Value) -> (String, String, String, u64) {
    let Some(model) = config.get("model") else {
        return (String::new(), String::new(), String::new(), 0);
    };
    match model {
        Value::String(name) => (name.clone(), String::new(), String::new(), 0),
        Value::Object(object) => {
            let name = object
                .get("default")
                .or_else(|| object.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let provider = object
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let base_url = object
                .get("base_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let context_length = object
                .get("context_length")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (name, provider, base_url, context_length)
        }
        _ => (String::new(), String::new(), String::new(), 0),
    }
}

fn merged_config_for(root: &Path) -> Value {
    let raw = read_config(root).unwrap_or_default();
    document::merged_config_for_profile(root, &raw).unwrap_or_else(|_| json!({}))
}

fn registry_for(root: &Path, config: &Value, now: f64, refresh: bool) -> Value {
    if refresh {
        models_dev::load_models_dev_from_config(root, config, now, true)
    } else {
        models_dev::load_models_dev_from_config_swr_default(root, config, false)
    }
}

fn auto_context_length(
    registry: &Value,
    config: &Value,
    model: &str,
    provider: &str,
    base_url: &str,
) -> u64 {
    if model.trim().is_empty() {
        return 0;
    }
    if let Some(context) = models_dev::lookup_context(registry, provider, model, Some(config)) {
        return context;
    }
    context_lengths::get_model_context_length(model, provider, base_url, None)
}

/// `GET /api/model/info` (public dashboard path, matching upstream).
pub(super) async fn model_info(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let root = match resolve_model_root(&state, &query) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let root = root.as_path();
    let raw = read_config(root).unwrap_or_default();
    let config = document::merged_config_for_profile(root, &raw).unwrap_or_else(|_| json!({}));
    let (model, provider, base_url, config_context_length) = model_fields(&config);
    if model.is_empty() {
        return Json(json!({
            "model": "",
            "provider": provider,
            "auto_context_length": 0,
            "config_context_length": 0,
            "effective_context_length": 0,
            "capabilities": {},
        }))
        .into_response();
    }
    let now = now_epoch();
    let registry = registry_for(root, &config, now, false);
    let auto_context_length = auto_context_length(&registry, &config, &model, &provider, &base_url);
    let effective_context_length = if config_context_length > 0 {
        config_context_length
    } else {
        auto_context_length
    };
    let capabilities =
        models_dev::get_model_capabilities(&registry, &provider, &model, Some(&config))
            .map_or_else(
                || json!({}),
                |caps| {
                    json!({
                        "supports_tools": caps.supports_tools,
                        "supports_vision": caps.supports_vision,
                        "supports_reasoning": caps.supports_reasoning,
                        "context_window": caps.context_window,
                        "max_output_tokens": caps.max_output_tokens,
                        "model_family": caps.model_family,
                    })
                },
            );
    Json(json!({
        "model": model,
        "provider": provider,
        "auto_context_length": auto_context_length,
        "config_context_length": config_context_length,
        "effective_context_length": effective_context_length,
        "capabilities": capabilities,
    }))
    .into_response()
}

fn credential_present(name: &str) -> bool {
    hermes_config::credentials::get(name)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

fn provider_has_pool(root: &Path, provider: &str) -> bool {
    Pool::load(root, provider, Strategy::for_profile(root, provider))
        .ok()
        .is_some_and(|pool| !pool.is_empty())
}

fn provider_has_oauth_credential(root: &Path, provider: &str) -> bool {
    hermes_providers::oauth::stored_credential(root, provider)
        .is_some_and(|credential| !credential.runtime_key().trim().is_empty())
}

fn custom_provider_aliases(name: &str, slug: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in [name, slug] {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        let dashed = lower.replace(' ', "-");
        for value in [lower, dashed.clone()] {
            if !out.contains(&value) {
                out.push(value.clone());
            }
            if !value.starts_with("custom:") {
                let prefixed = format!("custom:{value}");
                if !out.contains(&prefixed) {
                    out.push(prefixed);
                }
            }
        }
    }
    out.sort();
    out
}

#[allow(clippy::too_many_arguments)]
fn row_metadata_fields(
    row: &mut Map<String, Value>,
    root: &Path,
    registry: &Value,
    config: &Value,
    usage_cache: &usage_windows::UsageCache,
    provider: &str,
    pool_provider: &str,
    models: &[String],
    now: f64,
    live_pricing_rows: Option<&std::collections::BTreeMap<String, pricing::PricingEntry>>,
) -> Option<Value> {
    row.insert(
        "models_dev_id".to_owned(),
        Value::String(
            models_dev::provider_models_dev_id(provider, Some(config)).unwrap_or_default(),
        ),
    );
    if let Some(metadata) =
        catalog_metadata::provider_metadata_json(registry, provider, Some(config))
    {
        row.insert("provider_metadata".to_owned(), metadata);
    }
    let capabilities = catalog_metadata::capabilities_map(registry, provider, models, Some(config));
    if capabilities.as_object().is_some_and(|map| !map.is_empty()) {
        row.insert("capabilities".to_owned(), capabilities);
    }
    let metadata = catalog_metadata::model_metadata_map(registry, provider, models, Some(config));
    if metadata.as_object().is_some_and(|map| !map.is_empty()) {
        row.insert("model_metadata".to_owned(), metadata);
    }
    let pricing = catalog_metadata::pricing_map_with_live(
        registry,
        provider,
        models,
        Some(config),
        live_pricing_rows,
    );
    if pricing.as_object().is_some_and(|map| !map.is_empty()) {
        row.insert("pricing".to_owned(), pricing);
    }
    let mut raw_pricing = pricing::models_dev_pricing(registry, provider, Some(config));
    if let Some(live) = live_pricing_rows {
        for (model, entry) in live {
            raw_pricing.insert(model.clone(), entry.clone());
        }
    }
    let usage = catalog_metadata::usage_summary(root, pool_provider, usage_cache, now);
    let plan_chrome = if catalog::normalize_provider(provider) == "nous" {
        let snapshot_plan =
            model_picker_usage::nous_picker_usage(root, false, true, (now * 1000.0).round() as i64)
                .map(|usage| usage.to_payload());
        snapshot_plan
            .or_else(|| {
                usage
                    .as_ref()
                    .and_then(|usage| usage.get("plan_usage"))
                    .cloned()
            })
            .and_then(|plan_usage| {
                model_picker_usage::decorate_plan_usage(&plan_usage, models, &raw_pricing)
            })
    } else {
        None
    };
    if let Some(usage) = &usage {
        let mut usage = usage.clone();
        if let Some(chrome) = &plan_chrome
            && let Some(object) = usage.as_object_mut()
        {
            object.insert("plan_usage".to_owned(), chrome.plan_usage.clone());
        }
        row.insert("usage".to_owned(), usage);
    } else if let Some(chrome) = &plan_chrome {
        row.insert(
            "usage".to_owned(),
            json!({"provider": "nous", "plan_usage": chrome.plan_usage.clone()}),
        );
    }
    if let Some(chrome) = &plan_chrome {
        row.insert("plan_usage".to_owned(), chrome.plan_usage.clone());
        row.insert(
            "usage_free_models".to_owned(),
            json!(chrome.usage_free_models),
        );
        row.insert(
            "usage_multipliers".to_owned(),
            json!(chrome.usage_multipliers),
        );
        let basis = if !chrome.usage_multipliers.is_empty()
            && catalog::normalize_provider(provider) == "nous"
        {
            let (base_url, key) = live_provider_credentials(root, "nous");
            live_pricing::peek_provider_usage_basis_for_profile(root, "nous", &base_url, &key, now)
        } else {
            None
        };
        row.insert(
            "usage_basis".to_owned(),
            basis
                .as_ref()
                .map_or(Value::Null, |basis| Value::String(basis.model_id.clone())),
        );
        row.insert(
            "usage_basis_name".to_owned(),
            basis
                .as_ref()
                .map_or(Value::Null, |basis| Value::String(basis.name.clone())),
        );
    }
    let has_plan_usage = usage
        .as_ref()
        .is_some_and(|usage| usage.get("plan_usage").is_some());
    if let Some((summary, limit)) =
        catalog_metadata::pool_summary_and_limit(root, pool_provider, models, now)
    {
        row.insert("credential_pool".to_owned(), summary);
        if !has_plan_usage && let Some(limit) = limit {
            row.insert("limit".to_owned(), limit);
        }
    }
    None
}

/// `GET /api/model/options`: authenticated provider/model rows enriched with metadata.
pub(super) async fn model_options(State(state): State<GatewayState>, uri: Uri) -> Response {
    let query = uri.query();
    let include_unconfigured = query_bool(query, "include_unconfigured", false);
    let explicit_only = query_bool(query, "explicit_only", false);
    let refresh = query_bool(query, "refresh", false);
    let requested_profile = query_value(query, "profile");
    let scoped = match scope::resolve_requested(&state, requested_profile.as_deref(), true) {
        Ok(scoped) => scoped,
        Err(error) => return json_error(error.status(), error.detail()),
    };
    let root = scoped.root.as_path();
    let raw = read_config(root).unwrap_or_default();
    let config = document::merged_config_for_profile(root, &raw).unwrap_or_else(|_| json!({}));
    let now = now_epoch();
    let live = collect_live_pricing_for_dashboard(root, &config, now, refresh).await;
    let policy_allowed = state.dashboard.nous_policy_allowlist().allowed_ids(root);
    let payload = model_options_payload_full_with_live_and_policy(
        root,
        include_unconfigured,
        explicit_only,
        refresh,
        &live,
        policy_allowed.as_ref(),
    );
    if !refresh {
        if let Some(prewarmer) = state.dashboard.pricing_prewarmer() {
            let targets = live_pricing::prewarm_targets_for_profile(root);
            let profile_key = root.display().to_string();
            let _ = prewarmer.prewarm_async_for_profile(root, &profile_key, &targets, false);
        }
        if let Some(warmer) = state.dashboard.usage_warmer() {
            let mut providers: Vec<String> = payload["providers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| row["authenticated"].as_bool() == Some(true))
                .filter_map(|row| row["slug"].as_str())
                .filter(|slug| usage_windows::warm::has_account_usage(slug))
                .map(str::to_owned)
                .collect();
            let (pooled, requests) = usage_windows::warm::pooled_usage_requests(root);
            providers.extend(pooled);
            let mut seen = std::collections::BTreeSet::new();
            providers.retain(|provider| seen.insert(provider.clone()));
            let _ = warmer.refresh_providers_async(&providers);
            let _ = warmer.refresh_entries_async(&requests);
        }
    }
    Json(payload).into_response()
}

pub(super) fn model_options_payload(
    state: &GatewayState,
    include_unconfigured: bool,
    explicit_only: bool,
) -> Value {
    model_options_payload_full(state, include_unconfigured, explicit_only, false)
}

pub(super) fn model_options_payload_full(
    state: &GatewayState,
    include_unconfigured: bool,
    explicit_only: bool,
    refresh: bool,
) -> Value {
    model_options_payload_full_with_live(
        &state.profile_root,
        include_unconfigured,
        explicit_only,
        refresh,
        &std::collections::BTreeMap::new(),
    )
}

fn live_provider_credentials(root: &Path, provider: &str) -> (String, String) {
    let profile_env = hermes_config::credentials::ProfileEnv::load(root);
    let resolve = |name: &str| {
        profile_env
            .resolve(name, |variable| std::env::var(variable).ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let canonical = catalog::normalize_provider(provider);
    let data = hermes_providers::provider_data::provider_data(&canonical);
    let profile = hermes_providers::registry::profile(&canonical)
        .or_else(|| hermes_providers::registry::route_profile(&canonical));
    let mut base_url = data
        .map(|row| row.base_url.to_owned())
        .or_else(|| profile.map(|row| row.base_url.to_owned()))
        .unwrap_or_default();
    let base_override = match canonical.as_str() {
        "openrouter" => Some("OPENROUTER_BASE_URL"),
        "nous" => Some("NOUS_INFERENCE_BASE_URL"),
        "novita" => Some("NOVITA_BASE_URL"),
        "kilocode" => Some("KILOCODE_BASE_URL"),
        "deepinfra" => Some("DEEPINFRA_BASE_URL"),
        "ai-gateway" => Some("AI_GATEWAY_BASE_URL"),
        _ => None,
    };
    if let Some(url) = base_override.and_then(&resolve) {
        base_url = url.trim_end_matches('/').to_owned();
    }
    if base_url.is_empty()
        && let Some(profile) = profile
        && let Some(url) = profile
            .route_base_url_env
            .and_then(&resolve)
            .or_else(|| profile.aux_base_url_env.and_then(&resolve))
    {
        base_url = url.trim_end_matches('/').to_owned();
    }
    let mut key = String::new();
    if let Some(profile) = profile {
        key = resolve(profile.key_env).unwrap_or_default();
    }
    if key.is_empty()
        && let Some(data) = data
    {
        key = data
            .env_vars
            .iter()
            .filter(|name| {
                name.ends_with("_API_KEY") || name.ends_with("_KEY") || name.ends_with("_TOKEN")
            })
            .find_map(|name| resolve(name))
            .unwrap_or_default();
    }
    (base_url, key)
}

/// Live pricing rows for the dashboard: explicit `refresh` fetches network catalogs (loopback
/// fixtures included); the hot path only peeks the process cache and never dials.
pub(super) async fn collect_live_pricing_for_dashboard(
    root: &Path,
    config: &Value,
    now: f64,
    refresh: bool,
) -> std::collections::BTreeMap<String, std::collections::BTreeMap<String, pricing::PricingEntry>> {
    let _ = config;
    if refresh {
        live_pricing::clear_pricing_disk_mirror(root);
    }
    let mut out = std::collections::BTreeMap::new();
    for entry in catalog::canonical_providers() {
        if !live_pricing::supports_live_pricing(entry.slug) {
            continue;
        }
        let (base_url, key) = live_provider_credentials(root, entry.slug);
        if base_url.is_empty() {
            continue;
        }
        let loopback = base_url.contains("127.0.0.1") || base_url.contains("localhost");
        // Never dial unconfigured providers from a refresh; loopback fixtures opt in explicitly.
        if key.trim().is_empty() && !loopback {
            continue;
        }
        let rows = if refresh {
            live_pricing::provider_pricing_for_profile(root, entry.slug, &base_url, &key, true, now)
                .await
        } else {
            live_pricing::peek_provider_pricing_for_profile(root, entry.slug, &base_url, &key, now)
        };
        if !rows.is_empty() {
            out.insert(entry.slug.to_owned(), rows);
        }
    }
    out
}

pub(super) fn model_options_payload_full_with_live(
    root: &Path,
    include_unconfigured: bool,
    explicit_only: bool,
    refresh: bool,
    live_pricing_rows: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, pricing::PricingEntry>,
    >,
) -> Value {
    model_options_payload_full_with_live_and_policy(
        root,
        include_unconfigured,
        explicit_only,
        refresh,
        live_pricing_rows,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn model_options_payload_full_with_live_and_policy(
    root: &Path,
    include_unconfigured: bool,
    explicit_only: bool,
    refresh: bool,
    live_pricing_rows: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, pricing::PricingEntry>,
    >,
    nous_policy_allowed: Option<&std::collections::BTreeSet<String>>,
) -> Value {
    let profile_env = hermes_config::credentials::ProfileEnv::load(root);
    let credential_is_set = |name: &str| {
        profile_env
            .resolve(name, |variable| std::env::var(variable).ok())
            .is_some_and(|value| !value.trim().is_empty())
            || credential_present(name)
    };
    let raw = read_config(root).unwrap_or_default();
    let config = document::merged_config_for_profile(root, &raw).unwrap_or_else(|_| json!({}));
    let (current_model, current_provider, current_base_url, _) = model_fields(&config);
    let model_config = ModelConfig::parse_for_profile(root, &raw).unwrap_or_default();
    let now = now_epoch();
    let registry = registry_for(root, &config, now, refresh);
    if refresh {
        let _ = catalog_manifest::load_manifest_from_config(root, &config, now, true);
    } else {
        let _ = catalog_manifest::load_manifest_from_config_swr_default(root, &config, false);
    }
    let usage_cache = usage_windows::load_usage_cache(root);
    let mut rows: Vec<Value> = Vec::new();
    let effective_provider = if !current_provider.is_empty() {
        current_provider.clone()
    } else if !current_base_url.is_empty() {
        hermes_providers::registry::infer_provider_from_url(&current_base_url)
            .map(|profile| profile.name.to_owned())
            .unwrap_or_else(|| "custom".to_owned())
    } else {
        String::new()
    };
    let current_slug = catalog::normalize_provider(&effective_provider);
    for entry in catalog::canonical_providers() {
        let profile = hermes_providers::registry::profile(entry.slug);
        let mut env_vars: Vec<&str> = match profile {
            Some(profile) => {
                let mut vars = vec![profile.key_env];
                vars.extend(hermes_providers::registry::credential_envs(profile));
                vars
            }
            None => Vec::new(),
        };
        if let Some(data) = hermes_providers::provider_data::provider_data(entry.slug) {
            for name in data.env_vars {
                if !env_vars.contains(name) {
                    env_vars.push(name);
                }
            }
        }
        let authenticated = env_vars.iter().any(|name| credential_is_set(name))
            || profile
                .is_some_and(|profile| !hermes_providers::registry::requires_credential(profile))
            || provider_has_pool(root, entry.slug)
            || provider_has_oauth_credential(root, entry.slug);
        let is_current = !current_slug.is_empty() && current_slug == entry.slug;
        if explicit_only || (!include_unconfigured && !authenticated && !is_current) {
            continue;
        }
        let mut models: Vec<String> = catalog::static_catalog(entry.slug)
            .iter()
            .map(|model| (*model).to_owned())
            .collect();
        let mut model_descriptions = Map::new();
        if models.is_empty()
            && let Some(manifest_rows) =
                catalog_manifest::cached_provider_rows(root, entry.slug, now)
        {
            for (id, description) in &manifest_rows {
                if !description.is_empty() {
                    model_descriptions.insert(id.clone(), Value::String(description.clone()));
                }
            }
            models = manifest_rows.into_iter().map(|(id, _)| id).collect();
        }
        if models.is_empty() {
            models = models_dev::list_provider_models(&registry, entry.slug, Some(&config));
        } else {
            models =
                models_dev::merge_provider_catalog(&registry, entry.slug, &models, Some(&config));
        }
        if entry.slug == "nous"
            && let Some(allowed) = nous_policy_allowed
        {
            models = live_pricing::restrict_to_nous_policy(&models, Some(allowed), true);
            let kept: std::collections::BTreeSet<&str> =
                models.iter().map(String::as_str).collect();
            model_descriptions.retain(|id, _| kept.contains(id.as_str()));
        }
        let default_model = {
            let configured = catalog::default_model_for_provider(entry.slug);
            if configured.is_empty() {
                models.first().cloned().unwrap_or_default()
            } else if entry.slug == "nous"
                && nous_policy_allowed.is_some()
                && !models.iter().any(|model| model == &configured)
            {
                catalog::pick_silent_default_model(&models, entry.slug)
            } else {
                configured
            }
        };
        let mut row = Map::new();
        row.insert("slug".to_owned(), Value::String(entry.slug.to_owned()));
        row.insert("name".to_owned(), Value::String(entry.label.to_owned()));
        row.insert("label".to_owned(), Value::String(entry.label.to_owned()));
        row.insert(
            "description".to_owned(),
            Value::String(entry.description.to_owned()),
        );
        row.insert("provider".to_owned(), Value::String(entry.slug.to_owned()));
        row.insert("models".to_owned(), json!(models));
        row.insert("default_model".to_owned(), Value::String(default_model));
        row.insert("authenticated".to_owned(), Value::Bool(authenticated));
        row.insert("is_current".to_owned(), Value::Bool(is_current));
        row.insert("is_user_defined".to_owned(), Value::Bool(false));
        row.insert(
            "key_env".to_owned(),
            Value::String(env_vars.first().copied().unwrap_or("").to_owned()),
        );
        row.insert("env_vars".to_owned(), json!(env_vars));
        row.insert("source".to_owned(), Value::String("built-in".to_owned()));
        if !model_descriptions.is_empty() {
            row.insert(
                "model_descriptions".to_owned(),
                Value::Object(model_descriptions),
            );
        }
        row_metadata_fields(
            &mut row,
            root,
            &registry,
            &config,
            &usage_cache,
            entry.slug,
            entry.slug,
            &models,
            now,
            live_pricing_rows.get(entry.slug),
        );
        rows.push(Value::Object(row));
    }
    // Configured custom provider entries (`providers:` / `custom_providers:`).
    for entry in &model_config.custom_providers.entries {
        let inline_key = entry
            .api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty());
        let key_env = entry.key_env.as_deref().unwrap_or("");
        let pool_key = entry
            .provider_key
            .clone()
            .unwrap_or_else(|| hermes_providers::pool::custom_pool_key(&entry.name, None));
        let authenticated = inline_key
            || (!key_env.is_empty() && credential_is_set(key_env))
            || provider_has_pool(root, &pool_key);
        let is_current = current_provider.eq_ignore_ascii_case(&entry.name)
            || entry
                .provider_key
                .as_deref()
                .is_some_and(|key| current_provider.eq_ignore_ascii_case(key))
            || (!current_base_url.is_empty() && current_base_url == entry.base_url);
        if explicit_only || (!include_unconfigured && !authenticated && !is_current) {
            continue;
        }
        let slug = entry
            .provider_key
            .clone()
            .unwrap_or_else(|| entry.name.clone());
        let model = entry.model.clone().unwrap_or_default();
        let mut models = Vec::new();
        if !model.is_empty() {
            models.push(model.clone());
        }
        models.extend(entry.models.keys().cloned());
        let default_model = if model.is_empty() {
            models.first().cloned().unwrap_or_default()
        } else {
            model
        };
        let mut row = Map::new();
        row.insert("slug".to_owned(), Value::String(slug.clone()));
        row.insert("name".to_owned(), Value::String(entry.name.clone()));
        row.insert("label".to_owned(), Value::String(entry.name.clone()));
        row.insert(
            "description".to_owned(),
            Value::String(entry.base_url.clone()),
        );
        row.insert("provider".to_owned(), Value::String(slug.clone()));
        row.insert("models".to_owned(), json!(models));
        row.insert("default_model".to_owned(), Value::String(default_model));
        row.insert("authenticated".to_owned(), Value::Bool(authenticated));
        row.insert("is_current".to_owned(), Value::Bool(is_current));
        row.insert("is_user_defined".to_owned(), Value::Bool(true));
        row.insert("key_env".to_owned(), Value::String(key_env.to_owned()));
        row.insert(
            "env_vars".to_owned(),
            if key_env.is_empty() {
                json!([])
            } else {
                json!([key_env])
            },
        );
        row.insert("source".to_owned(), Value::String("config".to_owned()));
        row.insert("api_url".to_owned(), Value::String(entry.base_url.clone()));
        row.insert(
            "aliases".to_owned(),
            json!(custom_provider_aliases(&entry.name, &slug)),
        );
        row_metadata_fields(
            &mut row,
            root,
            &registry,
            &config,
            &usage_cache,
            &slug,
            &pool_key,
            &models,
            now,
            live_pricing_rows.get(&slug),
        );
        rows.push(Value::Object(row));
    }
    // Preserve the saved current route even when its credential is unset.
    if !current_model.is_empty()
        && !effective_provider.is_empty()
        && !rows.iter().any(|row| row["slug"] == effective_provider)
    {
        let models = vec![current_model.clone()];
        let mut row = Map::new();
        row.insert("slug".to_owned(), Value::String(effective_provider.clone()));
        row.insert(
            "name".to_owned(),
            Value::String(catalog::provider_label(&effective_provider)),
        );
        row.insert(
            "label".to_owned(),
            Value::String(catalog::provider_label(&effective_provider)),
        );
        row.insert("description".to_owned(), Value::String(String::new()));
        row.insert(
            "provider".to_owned(),
            Value::String(effective_provider.clone()),
        );
        row.insert("models".to_owned(), json!(models));
        row.insert(
            "default_model".to_owned(),
            Value::String(current_model.clone()),
        );
        row.insert("authenticated".to_owned(), Value::Bool(false));
        row.insert("is_current".to_owned(), Value::Bool(true));
        row.insert(
            "is_user_defined".to_owned(),
            Value::Bool(
                current_base_url.contains("127.0.0.1") || current_base_url.contains("localhost"),
            ),
        );
        row.insert("key_env".to_owned(), Value::String(String::new()));
        row.insert("env_vars".to_owned(), json!([]));
        row.insert(
            "source".to_owned(),
            Value::String("configured-current".to_owned()),
        );
        if !current_base_url.is_empty() {
            row.insert(
                "api_url".to_owned(),
                Value::String(current_base_url.clone()),
            );
        }
        row_metadata_fields(
            &mut row,
            root,
            &registry,
            &config,
            &usage_cache,
            &effective_provider,
            &effective_provider,
            &models,
            now,
            live_pricing_rows.get(&effective_provider),
        );
        rows.push(Value::Object(row));
    }
    json!({
        "providers": rows,
        "model": current_model,
        "provider": current_provider,
    })
}

/// `GET /api/model/recommended-default`.
pub(super) async fn recommended_default(State(state): State<GatewayState>, uri: Uri) -> Response {
    let provider = query_value(uri.query(), "provider")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let requested_profile = query_value(uri.query(), "profile");
    let scoped = match scope::resolve_requested(&state, requested_profile.as_deref(), true) {
        Ok(scoped) => scoped,
        Err(error) => return json_error(error.status(), error.detail()),
    };
    let root = scoped.root.as_path();
    let config = merged_config_for(root);
    let (current_model, current_provider, _, _) = model_fields(&config);
    let slug = if provider.is_empty() {
        catalog::normalize_provider(&current_provider)
    } else {
        catalog::normalize_provider(&provider)
    };
    let now = now_epoch();
    let registry = registry_for(root, &config, now, false);
    let mut models: Vec<String> = catalog::static_catalog(&slug)
        .iter()
        .map(|model| (*model).to_owned())
        .collect();
    if models.is_empty() {
        models = models_dev::list_provider_models(&registry, &slug, Some(&config));
    } else {
        models = models_dev::merge_provider_catalog(&registry, &slug, &models, Some(&config));
    }
    if slug == "nous"
        && let Some(allowed) = state.dashboard.nous_policy_allowlist().allowed_ids(root)
    {
        models = live_pricing::restrict_to_nous_policy(&models, Some(&allowed), true);
    }
    let model = if !models.is_empty() {
        catalog::pick_silent_default_model(&models, &slug)
    } else if slug == catalog::normalize_provider(&current_provider) {
        current_model
    } else {
        String::new()
    };
    Json(json!({
        "provider": slug,
        "model": model,
        "free_tier": null,
    }))
    .into_response()
}

/// Discover plugin-registered auxiliary tasks for the profile. Only the external worker
/// (`plugins.isolation: host` with enabled plugins) can execute Python registrations in this
/// port; discovery failure is fail-soft so built-in slots always keep working.
async fn discover_plugin_aux_tasks(root: &Path) -> Vec<PluginAuxiliaryTask> {
    let raw = read_config(root).unwrap_or_default();
    let config = document::merged_config_for_profile(root, &raw).unwrap_or_else(|_| json!({}));
    let host_mode = config
        .get("plugins")
        .and_then(|plugins| plugins.get("isolation"))
        .and_then(Value::as_str)
        .is_some_and(|mode| mode.trim().eq_ignore_ascii_case("host"));
    let enabled = config
        .get("plugins")
        .and_then(|plugins| plugins.get("enabled"))
        .and_then(Value::as_array)
        .is_some_and(|enabled| !enabled.is_empty());
    if !host_mode || !enabled {
        return Vec::new();
    }
    match PluginHost::load_profile(root).await {
        Ok(host) => {
            let tasks = host.auxiliary_task_registrations().await;
            host.shutdown().await;
            tasks
        }
        Err(_) => Vec::new(),
    }
}

fn auxiliary_slot_row(slot: &str, slot_cfg: Option<&Map<String, Value>>) -> Value {
    let provider = slot_cfg
        .and_then(|cfg| cfg.get("provider"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("auto");
    let model = slot_cfg
        .and_then(|cfg| cfg.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let base_url = slot_cfg
        .and_then(|cfg| cfg.get("base_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let reasoning_effort = slot_cfg
        .and_then(|cfg| cfg.get("reasoning_effort"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|effort| !effort.is_empty());
    json!({
        "task": slot,
        "provider": provider,
        "model": model,
        "base_url": base_url,
        "reasoning_effort": reasoning_effort,
        "local_endpoint": catalog_metadata::is_local_server(base_url, provider),
    })
}

/// `GET /api/model/auxiliary`.
pub(super) async fn get_auxiliary(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let root = match resolve_model_root(&state, &query) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let root = root.as_path();
    let config = merged_config_for(root);
    let aux = config
        .get("auxiliary")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let plugin_tasks = discover_plugin_aux_tasks(root).await;
    let registered: std::collections::BTreeMap<String, PluginAuxiliaryTask> = plugin_tasks
        .iter()
        .map(|task| (task.key.clone(), task.clone()))
        .collect();
    let mut tasks = Vec::new();
    for slot in DASHBOARD_AUX_TASK_SLOTS {
        tasks.push(auxiliary_slot_row(
            slot,
            aux.get(slot).and_then(Value::as_object),
        ));
    }
    for task in &plugin_tasks {
        let mut row = auxiliary_slot_row(&task.key, aux.get(&task.key).and_then(Value::as_object));
        if let Some(object) = row.as_object_mut() {
            object.insert(
                "label".to_owned(),
                Value::String(if task.display_name.is_empty() {
                    task.key.clone()
                } else {
                    task.display_name.clone()
                }),
            );
            object.insert("hint".to_owned(), Value::String(task.description.clone()));
            object.insert(
                "plugin".to_owned(),
                Value::String(if task.plugin_key.is_empty() {
                    task.plugin.clone()
                } else {
                    task.plugin_key.clone()
                }),
            );
            object.insert(
                "inherit_from".to_owned(),
                task.inherit_from.clone().map_or(Value::Null, Value::String),
            );
            if task
                .inherit_from
                .as_deref()
                .is_some_and(|base| !base.is_empty())
            {
                let effective = auxiliary_task_config(&task.key, &config, &registered);
                let field = |name: &str| {
                    effective
                        .get(name)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned()
                };
                object.insert(
                    "effective".to_owned(),
                    json!({
                        "provider": field("provider"),
                        "model": field("model"),
                        "base_url": field("base_url"),
                    }),
                );
            }
        }
        tasks.push(row);
    }
    let (model, provider, _, _) = model_fields(&config);
    Json(json!({
        "tasks": tasks,
        "main": {"provider": provider, "model": model},
    }))
    .into_response()
}

/// `GET /api/model/moa`.
pub(super) async fn get_moa(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let root = match resolve_model_root(&state, &query) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let raw = read_config(&root).unwrap_or_default();
    let config = document::merged_config_for_profile(&root, &raw).unwrap_or_else(|_| json!({}));
    let moa = config.get("moa").cloned().unwrap_or(Value::Null);
    Json(normalize_moa_config(&moa)).into_response()
}

fn validate_base_url(url: &str) -> Result<(), String> {
    if url.is_empty() {
        return Ok(());
    }
    if url.chars().count() > MAX_BASE_URL_CHARS || has_control(url) {
        return Err("base_url is invalid or too long".to_owned());
    }
    let parsed =
        reqwest::Url::parse(url).map_err(|_| "base_url must be an http(s) URL".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("base_url must be an http(s) URL".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("base_url must not embed credentials".to_owned());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("base_url must not carry a query or fragment".to_owned());
    }
    Ok(())
}

fn reasoning_effort_value(body: &Map<String, Value>) -> Result<Option<Option<String>>, String> {
    let Some(value) = body.get("reasoning_effort") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(Some(None));
    }
    let Some(text) = value.as_str() else {
        return Err(
            "reasoning_effort must be one of: none, minimal, low, medium, high, xhigh, max, ultra"
                .to_owned(),
        );
    };
    let normalized = text.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Ok(Some(None));
    }
    if EFFORT_LADDER.contains(&normalized.as_str()) {
        Ok(Some(Some(normalized)))
    } else {
        Err(
            "reasoning_effort must be one of: none, minimal, low, medium, high, xhigh, max, ultra"
                .to_owned(),
        )
    }
}

fn set_leaf(updated: &mut String, key: &str, value: &Value) -> Result<(), String> {
    *updated = document::set_text(updated, key, value, false)
        .map_err(|error| format!("Failed to update {key}: {error:#}"))?;
    Ok(())
}

fn unset_leaf(updated: &mut String, key: &str) -> Result<(), String> {
    if let Some(next) = document::unset_text(updated, key)
        .map_err(|error| format!("Failed to update {key}: {error:#}"))?
    {
        *updated = next;
    }
    Ok(())
}

fn set_slot_field(
    updated: &mut String,
    slot: &str,
    field: &str,
    value: &str,
) -> Result<(), String> {
    set_leaf(
        updated,
        &format!("auxiliary.{slot}.{field}"),
        &Value::String(value.to_owned()),
    )
}

fn unset_slot_fields(updated: &mut String, slot: &str, fields: &[&str]) -> Result<(), String> {
    for field in fields {
        unset_leaf(updated, &format!("auxiliary.{slot}.{field}"))?;
    }
    Ok(())
}

fn apply_auxiliary_assignment(
    root: &Path,
    body: &Map<String, Value>,
    plugin_tasks: &[PluginAuxiliaryTask],
) -> Result<Value, (StatusCode, String)> {
    let mut all_slots: Vec<String> = DASHBOARD_AUX_TASK_SLOTS
        .iter()
        .map(|slot| (*slot).to_owned())
        .collect();
    for task in plugin_tasks {
        if !all_slots.contains(&task.key) {
            all_slots.push(task.key.clone());
        }
    }
    let task = body
        .get("task")
        .and_then(Value::as_str)
        .map(|task| task.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if task == "__reset__" {
        let raw = read_config(root)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        let mut updated = raw;
        for slot in &all_slots {
            set_slot_field(&mut updated, slot, "provider", "auto")
                .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
            set_slot_field(&mut updated, slot, "model", "")
                .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
            unset_slot_fields(
                &mut updated,
                slot,
                &[
                    "reasoning_effort",
                    "base_url",
                    "api_key",
                    "api",
                    "key_env",
                    "api_key_env",
                    "api_mode",
                ],
            )
            .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
        }
        write_profile_config(root, &updated)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
        return Ok(json!({"ok": true, "scope": "auxiliary", "reset": true}));
    }
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if provider.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "provider required for auxiliary".to_owned(),
        ));
    }
    if provider.chars().count() > MAX_PROVIDER_CHARS || has_control(&provider) {
        return Err((
            StatusCode::BAD_REQUEST,
            "provider is invalid or too long".to_owned(),
        ));
    }
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if model.chars().count() > MAX_MODEL_NAME_CHARS || has_control(&model) {
        return Err((
            StatusCode::BAD_REQUEST,
            "model is invalid or too long".to_owned(),
        ));
    }
    let base_url = body
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    validate_base_url(&base_url).map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let effort =
        reasoning_effort_value(body).map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let targets: Vec<String> = if task.is_empty() {
        all_slots.clone()
    } else if is_dashboard_aux_task(&task) {
        vec![task]
    } else if let Some(plugin_task) = plugin_tasks
        .iter()
        .find(|entry| entry.key.eq_ignore_ascii_case(&task))
    {
        vec![plugin_task.key.clone()]
    } else {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("unknown auxiliary task: {task}"),
        ));
    };
    let raw = read_config(root)
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
    let parsed = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
    let mut updated = raw;
    let new_provider_lower = provider.to_ascii_lowercase();
    for slot in &targets {
        let prev = parsed
            .get("auxiliary")
            .and_then(|aux| aux.get(slot))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let prev_provider = prev
            .get("provider")
            .and_then(Value::as_str)
            .map(|value| value.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let prev_base_url = prev
            .get("base_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let keeps_old_url = base_url.is_empty()
            && (new_provider_lower == prev_provider
                || new_provider_lower == "custom"
                || prev_base_url.is_empty());
        let route_changed = new_provider_lower != prev_provider
            || (!base_url.is_empty() && base_url != prev_base_url);
        if route_changed {
            unset_slot_fields(
                &mut updated,
                slot,
                &["api_key", "api", "key_env", "api_key_env", "api_mode"],
            )
            .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
        }
        set_slot_field(&mut updated, slot, "provider", &provider)
            .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
        set_slot_field(&mut updated, slot, "model", &model)
            .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
        if !base_url.is_empty() {
            set_slot_field(&mut updated, slot, "base_url", &base_url)
                .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
        } else if !keeps_old_url {
            unset_slot_fields(&mut updated, slot, &["base_url"])
                .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
        }
        match &effort {
            None => {}
            Some(None) => {
                let has_default_effort = document::defaults()
                    .get("auxiliary")
                    .and_then(|aux| aux.get(slot.as_str()))
                    .and_then(|slot_cfg| slot_cfg.get("reasoning_effort"))
                    .and_then(Value::as_str)
                    .is_some_and(|effort| !effort.trim().is_empty());
                if has_default_effort {
                    set_slot_field(&mut updated, slot, "reasoning_effort", "")
                        .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
                } else {
                    unset_slot_fields(&mut updated, slot, &["reasoning_effort"])
                        .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
                }
            }
            Some(Some(level)) => {
                set_slot_field(&mut updated, slot, "reasoning_effort", level)
                    .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
            }
        }
    }
    write_profile_config(root, &updated)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
    let mut result = Map::new();
    result.insert("ok".to_owned(), Value::Bool(true));
    result.insert("scope".to_owned(), Value::String("auxiliary".to_owned()));
    result.insert("tasks".to_owned(), json!(targets));
    result.insert("provider".to_owned(), Value::String(provider));
    result.insert("model".to_owned(), Value::String(model));
    if let Some(Some(level)) = effort {
        result.insert("reasoning_effort".to_owned(), Value::String(level));
    }
    Ok(Value::Object(result))
}

fn stale_aux_pins(
    config: &Value,
    new_provider: &str,
    plugin_tasks: &[PluginAuxiliaryTask],
) -> Vec<Value> {
    let mut slots: Vec<String> = DASHBOARD_AUX_TASK_SLOTS
        .iter()
        .map(|slot| (*slot).to_owned())
        .collect();
    for task in plugin_tasks {
        if !slots.contains(&task.key) {
            slots.push(task.key.clone());
        }
    }
    let aux = config
        .get("auxiliary")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let new_provider = new_provider.trim().to_ascii_lowercase();
    let mut stale = Vec::new();
    for slot in &slots {
        let Some(slot_cfg) = aux.get(slot.as_str()).and_then(Value::as_object) else {
            continue;
        };
        let provider = slot_cfg
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if provider.is_empty()
            || matches!(provider.to_ascii_lowercase().as_str(), "auto" | "main")
            || provider.to_ascii_lowercase() == new_provider
        {
            continue;
        }
        let base_url = slot_cfg
            .get("base_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if catalog_metadata::is_local_server(base_url, provider) {
            continue;
        }
        stale.push(json!({
            "task": slot,
            "provider": provider,
            "model": slot_cfg
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or(""),
        }));
    }
    stale
}

#[derive(Clone, Debug, Default)]
struct MainAssignment {
    provider: String,
    model: String,
    base_url: String,
    explicit_custom: bool,
    declared_custom: bool,
}

fn known_provider_name(canonical: &str) -> bool {
    catalog::canonical_provider(canonical).is_some()
        || hermes_providers::provider_data::provider_data(canonical).is_some()
        || hermes_providers::registry::route_profile(canonical).is_some()
        || hermes_providers::registry::profile(canonical).is_some()
}

fn openrouter_credentials_present(root: &Path) -> bool {
    let profile_env = hermes_config::credentials::ProfileEnv::load(root);
    profile_env
        .resolve("OPENROUTER_API_KEY", |variable| {
            std::env::var(variable).ok()
        })
        .is_some_and(|value| !value.trim().is_empty())
        || credential_present("OPENROUTER_API_KEY")
        || provider_has_pool(root, "openrouter")
        || provider_has_oauth_credential(root, "openrouter")
}

/// Normalize a main-slot (`provider`, `model`) pick before validation/persistence
/// (`model_assignment.normalize_main_model_assignment`): declared custom providers resolve first
/// and keep their model verbatim; a bare explicit `custom`/`local` endpoint keeps its submitted
/// URL; a vendor-prefixed slug on an unknown provider keeps the current aggregator or resolves to
/// OpenRouter only when its credential exists; known providers get model-format normalization.
fn normalize_main_assignment(
    root: &Path,
    config: &Value,
    model_config: &ModelConfig,
    provider: &str,
    model: &str,
    base_url: &str,
) -> MainAssignment {
    let provider_in = provider.trim().to_owned();
    let model_in = model.trim().to_owned();
    let base_url_in = base_url.trim().trim_end_matches('/').to_owned();
    let lower = provider_in.to_ascii_lowercase();
    if matches!(lower.as_str(), "custom" | "local") && !base_url_in.is_empty() {
        return MainAssignment {
            provider: provider_in,
            model: model_in,
            base_url: base_url_in,
            explicit_custom: true,
            declared_custom: false,
        };
    }
    let builtin = hermes_providers::registry::is_builtin_name(
        &hermes_config::providers::normalize_name(&provider_in),
    );
    let declared = hermes_providers::custom::find(&model_config.custom_providers, &provider_in)
        .or_else(|| {
            (lower == "custom" && base_url_in.is_empty())
                .then(|| model_config.custom_providers.entries.first())
                .flatten()
        });
    let _ = builtin;
    if let Some(entry) = declared {
        let provider_out = entry.provider_key.clone().unwrap_or_else(|| {
            format!(
                "custom:{}",
                hermes_config::providers::normalize_name(&entry.name)
            )
        });
        let base_url_out = if base_url_in.is_empty() {
            entry.base_url.trim().trim_end_matches('/').to_owned()
        } else {
            base_url_in
        };
        return MainAssignment {
            provider: provider_out,
            model: model_in,
            base_url: base_url_out,
            explicit_custom: false,
            declared_custom: true,
        };
    }
    let mut provider_out = provider_in.clone();
    let mut model_out = model_in.clone();
    let mut canonical = catalog::normalize_provider(&provider_out);
    let is_custom_slug = canonical == "custom" || canonical.starts_with("custom:");
    if !known_provider_name(&canonical) && !is_custom_slug && model_out.contains('/') {
        let current_provider = config
            .get("model")
            .and_then(|model| model.get("provider"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let current_canonical = catalog::normalize_provider(&current_provider);
        if !current_provider.is_empty()
            && catalog::AGGREGATOR_PROVIDERS.contains(&current_canonical.as_str())
        {
            provider_out = current_provider;
            canonical = current_canonical;
        } else if openrouter_credentials_present(root) {
            provider_out = "openrouter".to_owned();
            canonical = "openrouter".to_owned();
        }
    }
    if !canonical.starts_with("custom") && known_provider_name(&canonical) && !is_custom_slug {
        let normalized = model_normalize::normalize_model_for_provider(&model_out, &canonical);
        if !normalized.trim().is_empty() {
            model_out = normalized;
        }
    }
    MainAssignment {
        provider: provider_out,
        model: model_out,
        base_url: base_url_in,
        explicit_custom: false,
        declared_custom: false,
    }
}

fn catalog_probe_base_loopback(base_url: &str) -> bool {
    let lower = base_url.to_ascii_lowercase();
    lower.contains("127.0.0.1") || lower.contains("localhost") || lower.contains("[::1]")
}

async fn validate_main_catalog(
    state: &GatewayState,
    root: &Path,
    provider: &str,
    model: &str,
    assignment: &MainAssignment,
) -> Result<(), String> {
    if assignment.explicit_custom || assignment.declared_custom {
        return Ok(());
    }
    let canonical = catalog::normalize_provider(provider);
    if matches!(
        canonical.as_str(),
        "openai-codex" | "moa" | "custom" | "local" | "ollama" | "lmstudio"
    ) || canonical.starts_with("custom:")
        || !hermes_providers::provider_data::supports_model_listing(&canonical)
    {
        return Ok(());
    }
    let (resolved_base, _key, _) = live_catalog::catalog_credentials(root, &canonical);
    let base = if !assignment.base_url.is_empty() {
        assignment.base_url.as_str()
    } else {
        resolved_base.as_str()
    };
    if !catalog_probe_base_loopback(base) && !state.dashboard.model_listing_probe_injected() {
        return Ok(());
    }
    let probe = state.dashboard.model_listing_probe();
    let result =
        live_catalog::provider_model_ids_with_probe(root, &canonical, false, probe.as_ref()).await;
    let live_backed = result.source == live_catalog::CatalogSource::Live
        || (result.source == live_catalog::CatalogSource::Cache && !result.fallback);
    if live_backed && !result.models.is_empty() {
        let variant_base = if canonical == "openrouter" {
            model.split(':').next().unwrap_or(model)
        } else {
            model
        };
        let found = result.models.iter().any(|candidate| {
            candidate.eq_ignore_ascii_case(model) || candidate.eq_ignore_ascii_case(variant_base)
        });
        if !found {
            return Err(format!(
                "Model `{model}` was not found in this provider's model listing."
            ));
        }
    }
    Ok(())
}

/// `POST /api/model/set` (main + auxiliary scopes).
pub(super) async fn model_set(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if body.len() > MAX_MODEL_ASSIGNMENT_BODY_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Model assignment body is too large",
        );
    }
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let requested_profile = body
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            query
                .get("profile")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        });
    let scoped = match scope::resolve_requested(&state, requested_profile.as_deref(), true) {
        Ok(scoped) => scoped,
        Err(error) => return json_error(error.status(), error.detail()),
    };
    let root = scoped.root;
    let scope = body
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("main")
        .trim()
        .to_ascii_lowercase();
    if !matches!(scope.as_str(), "main" | "auxiliary") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "scope must be 'main' or 'auxiliary'",
        );
    }
    if body
        .get("api_key")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "api_key updates are not supported; set credentials in the profile .env",
        );
    }
    let plugin_tasks = discover_plugin_aux_tasks(&root).await;
    if scope == "auxiliary" {
        let plugin_tasks_for_write = plugin_tasks.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _guard = state_write_lock();
            apply_auxiliary_assignment(&root, &body, &plugin_tasks_for_write)
        })
        .await;
        return match result {
            Ok(Ok(value)) => Json(value).into_response(),
            Ok(Err((status, message))) => json_error(status, message),
            Err(_) => json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to save model assignment",
            ),
        };
    }
    let raw_model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if raw_model.is_empty()
        || raw_model.chars().count() > MAX_MODEL_NAME_CHARS
        || has_control(&raw_model)
    {
        return json_error(StatusCode::BAD_REQUEST, "model is required");
    }
    let raw_provider = body
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if raw_provider.chars().count() > MAX_PROVIDER_CHARS || has_control(&raw_provider) {
        return json_error(StatusCode::BAD_REQUEST, "provider is invalid or too long");
    }
    let raw_base_url = body
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if let Err(message) = validate_base_url(&raw_base_url) {
        return json_error(StatusCode::BAD_REQUEST, message);
    }
    let merged = merged_config_for(&root);
    let model_config = read_config(&root)
        .ok()
        .map(|raw| ModelConfig::parse_for_profile(&root, &raw).unwrap_or_default())
        .unwrap_or_default();
    let assignment = normalize_main_assignment(
        &root,
        &merged,
        &model_config,
        &raw_provider,
        &raw_model,
        &raw_base_url,
    );
    let model = assignment.model.clone();
    let provider = assignment.provider.clone();
    let base_url = assignment.base_url.clone();
    if model.is_empty() || model.chars().count() > MAX_MODEL_NAME_CHARS || has_control(&model) {
        return json_error(StatusCode::BAD_REQUEST, "model is required");
    }
    if provider.chars().count() > MAX_PROVIDER_CHARS || has_control(&provider) {
        return json_error(StatusCode::BAD_REQUEST, "provider is invalid or too long");
    }
    let self_hosted = assignment.explicit_custom
        || assignment.declared_custom
        || matches!(
            provider.to_ascii_lowercase().as_str(),
            "custom" | "local" | "ollama" | "lmstudio" | "llamacpp"
        )
        || provider.to_ascii_lowercase().starts_with("custom:")
        || !base_url.is_empty();
    if model.chars().any(char::is_whitespace) && !self_hosted {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Model names cannot contain spaces.",
        );
    }
    if catalog::is_known_non_chat_model(&model) && !self_hosted {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "`{model}` is a generation model and cannot be used for chat. Pick a chat model, or use image generation for image models."
            ),
        );
    }
    if let Err(message) = validate_main_catalog(&state, &root, &provider, &model, &assignment).await
    {
        return json_error(StatusCode::BAD_REQUEST, message);
    }
    let confirm_expensive = body
        .get("confirm_expensive_model")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !confirm_expensive {
        let root_for_warning = root.clone();
        let model_for_warning = model.clone();
        let provider_for_warning = provider.clone();
        let warning = tokio::task::spawn_blocking(move || {
            let config = merged_config_for(&root_for_warning);
            let now = now_epoch();
            let registry = registry_for(&root_for_warning, &config, now, false);
            let info = models_dev::get_model_info(
                &registry,
                &provider_for_warning,
                &model_for_warning,
                Some(&config),
            );
            pricing::combined_selection_warning(
                &model_for_warning,
                &provider_for_warning,
                info.as_ref(),
            )
        })
        .await
        .ok()
        .flatten();
        if let Some(warning) = warning {
            return Json(json!({
                "ok": false,
                "scope": "main",
                "provider": provider,
                "model": model,
                "confirm_required": true,
                "confirm_message": warning.message,
                "warning": warning.to_json(),
            }))
            .into_response();
        }
    }
    let response_root = root.clone();
    let model_for_write = model.clone();
    let provider_for_write = provider.clone();
    let base_url_for_write = base_url.clone();
    let result = tokio::task::spawn_blocking(
        move || -> Result<Result<(), (StatusCode, String)>, String> {
            let _guard = state_write_lock();
            let raw = read_config(&root).map_err(|error| format!("{error:#}"))?;
            let parsed = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
            let mut updated = if parsed.get("model").is_some_and(Value::is_string) {
                let existing = parsed
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let value = json!({"default": existing});
                document::set_text(&raw, "model", &value, true)
                    .map_err(|error| format!("{error:#}"))?
            } else {
                raw.clone()
            };
            updated = document::set_text(
                &updated,
                "model.default",
                &Value::String(model_for_write),
                false,
            )
            .map_err(|error| format!("{error:#}"))?;
            if provider_for_write.is_empty() {
                if let Some(next) = document::unset_text(&updated, "model.provider")
                    .map_err(|error| format!("{error:#}"))?
                {
                    updated = next;
                }
            } else {
                updated = document::set_text(
                    &updated,
                    "model.provider",
                    &Value::String(provider_for_write),
                    false,
                )
                .map_err(|error| format!("{error:#}"))?;
            }
            if base_url_for_write.is_empty() {
                if let Some(next) = document::unset_text(&updated, "model.base_url")
                    .map_err(|error| format!("{error:#}"))?
                {
                    updated = next;
                }
            } else {
                updated = document::set_text(
                    &updated,
                    "model.base_url",
                    &Value::String(base_url_for_write),
                    false,
                )
                .map_err(|error| format!("{error:#}"))?;
            }
            if let Err(message) = write_profile_config(&root, &updated) {
                return Ok(Err((StatusCode::INTERNAL_SERVER_ERROR, message)));
            }
            Ok(Ok(()))
        },
    )
    .await;
    match result {
        Ok(Ok(Ok(()))) => {
            let config = merged_config_for(&response_root);
            let new_provider = if provider.is_empty() {
                let (_, configured_provider, base_url, _) = model_fields(&config);
                if !configured_provider.is_empty() {
                    configured_provider
                } else if !base_url.is_empty() {
                    hermes_providers::registry::infer_provider_from_url(&base_url)
                        .map(|profile| profile.name.to_owned())
                        .unwrap_or_default()
                } else {
                    String::new()
                }
            } else {
                provider.clone()
            };
            let stale_aux = stale_aux_pins(&config, &new_provider, &plugin_tasks);
            Json(json!({
                "ok": true,
                "scope": "main",
                "provider": provider,
                "model": model,
                "base_url": base_url,
                "gateway_tools": [],
                "stale_aux": stale_aux,
            }))
            .into_response()
        }
        Ok(Ok(Err((status, message)))) => json_error(
            status,
            format!("Failed to save model assignment: {message}"),
        ),
        Ok(Err(message)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to save model assignment: {message}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save model assignment",
        ),
    }
}

fn moa_flat_preset(payload: &Map<String, Value>) -> Map<String, Value> {
    const FLAT_KEYS: [&str; 10] = [
        "reference_models",
        "aggregator",
        "reference_temperature",
        "aggregator_temperature",
        "reference_timeout",
        "degraded_reference_policy",
        "fanout",
        "enabled",
        "privacy_filter",
        "default_preset",
    ];
    let _ = FLAT_KEYS;
    let mut preset = Map::new();
    for key in [
        "reference_models",
        "aggregator",
        "reference_temperature",
        "aggregator_temperature",
        "reference_timeout",
        "degraded_reference_policy",
        "fanout",
        "enabled",
    ] {
        if let Some(value) = payload.get(key) {
            preset.insert(key.to_owned(), value.clone());
        }
    }
    preset
}

/// `PUT /api/model/moa`.
pub(super) async fn put_moa(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if body.len() > MAX_MOA_BODY_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "MoA config body is too large",
        );
    }
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    if payload
        .get("api_key")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "api_key updates are not supported; set credentials in the profile .env",
        );
    }
    let requested_profile = payload
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            query
                .get("profile")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        });
    let scoped = match scope::resolve_requested(&state, requested_profile.as_deref(), true) {
        Ok(scoped) => scoped,
        Err(error) => return json_error(error.status(), error.detail()),
    };
    let root = scoped.root;
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let _guard = state_write_lock();
        let raw = read_config(&root)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        let parsed = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
        let existing_moa = parsed
            .get("moa")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let named_presets = payload
            .get("presets")
            .and_then(Value::as_object)
            .filter(|presets| !presets.is_empty())
            .cloned();
        let legacy_flat_update = named_presets.is_none();
        let mut raw_payload = Map::new();
        if let Some(presets) = named_presets {
            raw_payload.insert("presets".to_owned(), Value::Object(presets));
            if let Some(value) = payload.get("default_preset") {
                raw_payload.insert("default_preset".to_owned(), value.clone());
            }
            if let Some(value) = payload.get("active_preset") {
                raw_payload.insert("active_preset".to_owned(), value.clone());
            }
        } else {
            raw_payload = moa_flat_preset(&payload);
        }
        if let Some(privacy) = existing_moa.get("privacy_filter") {
            raw_payload.insert("privacy_filter".to_owned(), privacy.clone());
        } else if let Some(privacy) = payload.get("privacy_filter") {
            raw_payload.insert("privacy_filter".to_owned(), privacy.clone());
        }
        let problems = validate_moa_payload(&Value::Object(raw_payload.clone()));
        if !problems.is_empty() {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Invalid MoA config: {}", problems.join("; ")),
            ));
        }
        let mut normalized = normalize_moa_config(&Value::Object(raw_payload));
        let Some(normalized_object) = normalized.as_object_mut() else {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to normalize MoA config".to_owned(),
            ));
        };
        // Preserve existing top-level MoA settings not owned by the normalizer.
        for (key, value) in &existing_moa {
            if !normalized_object.contains_key(key) {
                normalized_object.insert(key.clone(), value.clone());
            }
        }
        // Preserve unknown metadata on surviving presets while keeping names authoritative.
        let existing_presets = existing_moa
            .get("presets")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut new_presets = normalized_object
            .get("presets")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if legacy_flat_update && !existing_presets.is_empty() {
            let synthesized_default = normalized_object
                .get("default_preset")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_owned();
            let existing_default = existing_moa
                .get("default_preset")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| existing_presets.contains_key(*name))
                .map(str::to_owned)
                .or_else(|| existing_presets.keys().next().cloned())
                .unwrap_or_else(|| synthesized_default.clone());
            let updated_preset = new_presets
                .remove(&synthesized_default)
                .or_else(|| new_presets.values().next().cloned())
                .unwrap_or_else(|| json!({}));
            let mut merged_presets = existing_presets.clone();
            let mut merged_preset = merged_presets
                .get(&existing_default)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(updated) = updated_preset.as_object() {
                for (key, value) in updated {
                    merged_preset.insert(key.clone(), value.clone());
                }
            }
            merged_presets.insert(existing_default.clone(), Value::Object(merged_preset));
            new_presets = merged_presets;
            normalized_object.insert(
                "default_preset".to_owned(),
                Value::String(existing_default.clone()),
            );
            let existing_active = existing_moa
                .get("active_preset")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| new_presets.contains_key(*name))
                .map(str::to_owned)
                .unwrap_or_default();
            normalized_object.insert("active_preset".to_owned(), Value::String(existing_active));
        } else {
            for (name, preset) in new_presets.iter_mut() {
                let Some(existing_preset) = existing_presets.get(name).and_then(Value::as_object)
                else {
                    continue;
                };
                let Some(preset_object) = preset.as_object_mut() else {
                    continue;
                };
                for (key, value) in existing_preset {
                    if !preset_object.contains_key(key) {
                        preset_object.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        normalized_object.insert("presets".to_owned(), Value::Object(new_presets));
        // Flat compatibility fields mirror the (possibly renamed) default preset.
        let default_name = normalized_object
            .get("default_preset")
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_owned();
        if let Some(default_preset) = normalized_object
            .get("presets")
            .and_then(|presets| presets.get(&default_name))
            .and_then(Value::as_object)
            .cloned()
        {
            for key in [
                "reference_models",
                "aggregator",
                "reference_temperature",
                "aggregator_temperature",
                "reference_timeout",
                "degraded_reference_policy",
                "fanout",
                "enabled",
            ] {
                if let Some(value) = default_preset.get(key) {
                    normalized_object.insert(key.to_owned(), value.clone());
                }
            }
        }
        let updated =
            document::set_text(&raw, "moa", &Value::Object(normalized_object.clone()), true)
                .map_err(|error| {
                    (
                        StatusCode::BAD_REQUEST,
                        format!("Failed to update moa: {error:#}"),
                    )
                })?;
        write_profile_config(&root, &updated)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
        let mut result = normalized_object.clone();
        result.insert("ok".to_owned(), Value::Bool(true));
        Ok(Value::Object(result))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, message))) => json_error(status, message),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save MoA config",
        ),
    }
}
