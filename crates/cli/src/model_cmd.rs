//! `hermes model` — provider/model picker, live catalog refresh and JSON option rows.
//!
//! Ports the bounded `hermes model` surface: the current `model.default`/`model.provider` summary,
//! the numbered provider -> model picker (`auth_model_picker.py`, `model_setup_flows.py`), live
//! `/v1/models` discovery with the provider-models disk cache (`live_catalog.rs`), `--refresh`
//! cache busting, the interactive auth/custom-endpoint/reasoning flows (`model_setup.rs`) and a
//! machine-readable `--json` payload for dashboards/tests. Interactive behavior and gaps are
//! recorded in `docs/parity/INTERACTIVE_PICKERS_PARITY.md`.

use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::document as doc;
use hermes_config::model::ModelConfig;
use hermes_providers::live_catalog;
use hermes_providers::picker::{self, ProviderOptionRow};
use hermes_providers::{catalog_manifest, catalog_metadata, models_dev, usage_windows};
use hermes_tools::profile_config::read_config;
use serde_json::Value;

use crate::model_setup::FlowSettings;
use crate::prompt::Console;

pub use crate::model_setup::Selection;

#[derive(Clone, Debug, Default)]
pub struct ModelOptions {
    pub refresh: bool,
    pub json: bool,
    pub portal_url: Option<String>,
    pub inference_url: Option<String>,
    pub client_id: Option<String>,
    pub scope: Option<String>,
    pub no_browser: bool,
    pub timeout: Option<f64>,
    pub ca_bundle: Option<String>,
    pub insecure: bool,
}

impl ModelOptions {
    /// The interactive flow settings derived from the CLI flags. `fallback add` reuses the picker
    /// with `ask_reasoning = false` so it never mutates the primary model's effort setting.
    pub fn flow_settings(&self, ask_reasoning: bool) -> FlowSettings {
        FlowSettings {
            refresh: self.refresh,
            ask_reasoning,
            nous: crate::model_setup::NousLoginOptions {
                portal_url: self.portal_url.clone(),
                inference_url: self.inference_url.clone(),
                client_id: self.client_id.clone(),
                scope: self.scope.clone(),
                no_browser: self.no_browser,
                timeout: self.timeout,
                ca_bundle: self.ca_bundle.clone(),
                insecure: self.insecure,
            },
        }
    }
}

fn provider_state_has_token(root: &Path, provider: &str) -> bool {
    let Some(state) = hermes_providers::oauth::store::load_provider_state(root, provider) else {
        return false;
    };
    let text = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
    };
    text(&state["tokens"], "access_token")
        || text(&state, "access_token")
        || text(&state, "agent_key")
}

pub(crate) fn provider_authenticated(root: &Path, slug: &str) -> bool {
    if slug == "moa" || slug == "custom" {
        return true;
    }
    let profile = hermes_providers::registry::profile(slug);
    if profile.is_some_and(|profile| !hermes_providers::registry::requires_credential(profile)) {
        return true;
    }
    let mut variables: Vec<&str> = Vec::new();
    if let Some(profile) = profile {
        variables.push(profile.key_env);
        variables.extend(hermes_providers::registry::credential_envs(profile));
    }
    if let Some(data) = hermes_providers::provider_data::provider_data(
        &hermes_providers::catalog::normalize_provider(slug),
    ) {
        for name in data.env_vars {
            if !variables.contains(name) {
                variables.push(name);
            }
        }
    }
    if variables.iter().any(|name| {
        hermes_config::credentials::secret(name).is_some_and(|value| !value.trim().is_empty())
    }) {
        return true;
    }
    let pooled = hermes_providers::pool::Pool::load(
        root,
        slug,
        hermes_providers::pool::Strategy::for_profile(root, slug),
    )
    .is_ok_and(|pool| !pool.is_empty());
    if pooled || provider_state_has_token(root, slug) {
        return true;
    }
    if slug == "qwen-oauth" {
        let path = hermes_providers::oauth::qwen::auth_path();
        if let Ok(tokens) = hermes_providers::oauth::qwen::read_tokens(&path) {
            return tokens
                .get("access_token")
                .and_then(Value::as_str)
                .is_some_and(|token| !token.trim().is_empty());
        }
    }
    slug == "anthropic"
        && hermes_providers::oauth::anthropic::read_claude_code_credentials()
            .is_some_and(|credentials| credentials.is_valid())
}

pub(crate) fn default_base_url(root: &Path, slug: &str, config: &ModelConfig) -> Option<String> {
    if let Some(entry) = hermes_providers::custom::find(&config.custom_providers, slug) {
        return Some(entry.base_url.trim_end_matches('/').to_owned());
    }
    if let Some(canonical) = hermes_providers::custom::oauth_provider_id(slug) {
        let env = match canonical {
            "nous" => hermes_config::credentials::secret("NOUS_INFERENCE_BASE_URL"),
            "openai-codex" => hermes_config::credentials::secret("HERMES_CODEX_BASE_URL"),
            "xai-oauth" => hermes_config::credentials::secret("HERMES_XAI_BASE_URL")
                .or_else(|| hermes_config::credentials::secret("XAI_BASE_URL")),
            "minimax-oauth" => hermes_config::credentials::secret("HERMES_MINIMAX_BASE_URL"),
            "qwen-oauth" => hermes_config::credentials::secret("HERMES_QWEN_BASE_URL"),
            _ => None,
        };
        if let Some(url) = env.filter(|url| !url.trim().is_empty()) {
            let url = url.trim().trim_end_matches('/').to_owned();
            return Some(if canonical == "xai-oauth" {
                hermes_providers::oauth::xai::validate_inference_base_url(
                    &url,
                    hermes_providers::oauth::xai::DEFAULT_BASE_URL,
                )
            } else {
                url
            });
        }
        if let Some(url) = hermes_providers::oauth::stored_base_url(root, canonical) {
            return Some(if canonical == "xai-oauth" {
                hermes_providers::oauth::xai::validate_inference_base_url(
                    &url,
                    hermes_providers::oauth::xai::DEFAULT_BASE_URL,
                )
            } else {
                url
            });
        }
    }
    if let Some(profile) = hermes_providers::registry::route_profile(slug) {
        let candidate = profile
            .route_base_url_env
            .and_then(hermes_config::credentials::secret)
            .or_else(|| {
                profile
                    .aux_base_url_env
                    .and_then(hermes_config::credentials::secret)
            })
            .map(|url| url.trim_end_matches('/').to_owned())
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| profile.base_url.to_owned());
        return Some(if profile.name == "lmstudio" {
            hermes_providers::registry::normalize_lmstudio_base_url(&candidate)
        } else {
            candidate
        });
    }
    let normalized = hermes_providers::catalog::normalize_provider(slug);
    let value = match normalized.as_str() {
        "openai-codex" => hermes_config::credentials::secret("HERMES_CODEX_BASE_URL")
            .unwrap_or_else(|| "https://chatgpt.com/backend-api/codex".to_owned()),
        "xai-oauth" => {
            let candidate = hermes_config::credentials::secret("HERMES_XAI_BASE_URL")
                .or_else(|| hermes_config::credentials::secret("XAI_BASE_URL"))
                .unwrap_or_else(|| hermes_providers::oauth::xai::DEFAULT_BASE_URL.to_owned());
            hermes_providers::oauth::xai::validate_inference_base_url(
                &candidate,
                hermes_providers::oauth::xai::DEFAULT_BASE_URL,
            )
        }
        "minimax-oauth" => hermes_config::credentials::secret("HERMES_MINIMAX_BASE_URL")
            .unwrap_or_else(|| hermes_providers::oauth::minimax::GLOBAL_INFERENCE.to_owned()),
        "qwen-oauth" => hermes_providers::oauth::qwen::base_url(),
        _ => return None,
    };
    Some(value.trim_end_matches('/').to_owned())
}

pub(crate) fn default_api_mode(slug: &str) -> Option<String> {
    let normalized = hermes_providers::catalog::normalize_provider(slug);
    let mode = match normalized.as_str() {
        "openai-codex" | "xai-oauth" => Some("codex_responses"),
        "minimax-oauth" => Some("anthropic_messages"),
        _ => hermes_providers::registry::profile(&normalized)
            .and_then(hermes_providers::registry::declared_api_mode)
            .map(|mode| mode.wire_name()),
    };
    mode.map(str::to_owned)
}

pub(crate) async fn collect_rows(
    root: &Path,
    config: &ModelConfig,
    merged: &Value,
    current_provider: &str,
    current_model: &str,
    refresh: bool,
) -> Result<Vec<ProviderOptionRow>> {
    let excluded = crate::model_setup::excluded_providers(merged);
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in hermes_providers::catalog::canonical_providers() {
        let slug = entry.slug.to_owned();
        if crate::model_setup::provider_excluded(&slug, &excluded) {
            continue;
        }
        if hermes_providers::provider_data::provider_data(&slug).is_some_and(|data| data.hidden) {
            continue;
        }
        if !seen.insert(slug.clone()) {
            continue;
        }
        let authenticated = provider_authenticated(root, &slug);
        let is_current = current_provider.eq_ignore_ascii_case(&slug)
            || hermes_providers::catalog::normalize_provider(current_provider) == slug;
        let (base_url, _key, _) = live_catalog::catalog_credentials(root, &slug);
        let loopback = base_url.contains("127.0.0.1") || base_url.contains("localhost");
        let (mut models, source) = if (authenticated && (refresh || loopback)) || is_current {
            let result = live_catalog::provider_model_ids(root, &slug, refresh).await;
            (result.models, result.source.as_str().to_owned())
        } else {
            (
                live_catalog::static_fallback_models(&slug),
                "static".to_owned(),
            )
        };
        if models.is_empty() {
            let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
            if let Some(rows) = catalog_manifest::cached_provider_rows(root, &slug, now) {
                models = rows.into_iter().map(|(id, _)| id).collect();
            }
        }
        if slug == "nous"
            && let Some(allowed) =
                hermes_providers::live_pricing::nous_policy_allowed_ids(root).await
        {
            models = hermes_providers::live_pricing::restrict_to_nous_policy(
                &models,
                Some(&allowed),
                true,
            );
        }
        let default_model = catalog_default(&slug, &models);
        rows.push(ProviderOptionRow {
            slug,
            label: entry.label.to_owned(),
            description: entry.description.to_owned(),
            models,
            default_model,
            authenticated,
            is_current,
            is_user_defined: false,
            key_env: Vec::new(),
            source,
        });
    }
    for entry in &config.custom_providers.entries {
        let slug = entry
            .provider_key
            .clone()
            .unwrap_or_else(|| entry.name.clone());
        if !seen.insert(slug.to_lowercase()) {
            continue;
        }
        let inline = entry
            .api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty());
        let env_set = entry.key_env.as_deref().is_some_and(|name| {
            hermes_config::credentials::secret(name).is_some_and(|value| !value.trim().is_empty())
        });
        let pooled = hermes_providers::pool::Pool::load(
            root,
            &hermes_providers::pool::custom_pool_key(&entry.name, entry.provider_key.as_deref()),
            hermes_providers::pool::Strategy::for_profile(root, &entry.name),
        )
        .is_ok_and(|pool| !pool.is_empty());
        let authenticated = inline || env_set || pooled;
        let is_current = current_provider.eq_ignore_ascii_case(&entry.name)
            || current_provider.eq_ignore_ascii_case(&slug)
            || entry
                .provider_key
                .as_deref()
                .is_some_and(|key| current_provider.eq_ignore_ascii_case(key));
        let mut models = Vec::new();
        if let Some(model) = entry.model.clone().filter(|model| !model.trim().is_empty()) {
            models.push(model);
        }
        for model in entry.models.keys() {
            if !models.iter().any(|existing| existing == model) {
                models.push(model.clone());
            }
        }
        if is_current && !current_model.is_empty() && !models.iter().any(|m| m == current_model) {
            models.insert(0, current_model.to_owned());
        }
        let default_model = catalog_default(&slug, &models);
        rows.push(ProviderOptionRow {
            slug,
            label: entry.name.clone(),
            description: entry.base_url.clone(),
            models,
            default_model,
            authenticated,
            is_current,
            is_user_defined: true,
            key_env: entry.key_env.iter().cloned().collect(),
            source: "config".to_owned(),
        });
    }
    // Preserve a saved current provider even when it is not a canonical/custom row.
    if !current_model.is_empty()
        && !current_provider.is_empty()
        && !current_provider.eq_ignore_ascii_case("auto")
        && !rows
            .iter()
            .any(|row| row.slug.eq_ignore_ascii_case(current_provider))
    {
        rows.push(ProviderOptionRow {
            slug: current_provider.to_owned(),
            label: hermes_providers::catalog::provider_label(current_provider),
            description: String::new(),
            models: vec![current_model.to_owned()],
            default_model: current_model.to_owned(),
            authenticated: provider_authenticated(root, current_provider),
            is_current: true,
            is_user_defined: false,
            key_env: Vec::new(),
            source: "static".to_owned(),
        });
    }
    Ok(rows)
}

fn catalog_default(slug: &str, models: &[String]) -> String {
    let configured = hermes_providers::catalog::default_model_for_provider(slug);
    if !configured.is_empty() {
        return configured;
    }
    models.first().cloned().unwrap_or_default()
}

fn decorate_options_payload(
    root: &Path,
    payload: &mut Value,
    registry: &Value,
    config: &Value,
    now: f64,
    live_pricing: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, hermes_providers::pricing::PricingEntry>,
    >,
) {
    let usage_cache = usage_windows::load_usage_cache(root);
    let Some(providers) = payload.get_mut("providers").and_then(Value::as_array_mut) else {
        return;
    };
    for row in providers {
        let Some(object) = row.as_object_mut() else {
            continue;
        };
        let slug = object
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if slug.is_empty() {
            continue;
        }
        let models: Vec<String> = object
            .get("models")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let pool_provider = if object
            .get("is_user_defined")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            object
                .get("api_url")
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty())
                .map_or_else(
                    || hermes_providers::pool::custom_pool_key(&slug, None),
                    |_| slug.clone(),
                )
        } else {
            slug.clone()
        };
        object.insert(
            "models_dev_id".to_owned(),
            Value::String(
                models_dev::provider_models_dev_id(&slug, Some(config)).unwrap_or_default(),
            ),
        );
        if let Some(metadata) =
            catalog_metadata::provider_metadata_json(registry, &slug, Some(config))
        {
            object.insert("provider_metadata".to_owned(), metadata);
        }
        let capabilities =
            catalog_metadata::capabilities_map(registry, &slug, &models, Some(config));
        if capabilities.as_object().is_some_and(|map| !map.is_empty()) {
            object.insert("capabilities".to_owned(), capabilities);
        }
        let metadata = catalog_metadata::model_metadata_map(registry, &slug, &models, Some(config));
        if metadata.as_object().is_some_and(|map| !map.is_empty()) {
            object.insert("model_metadata".to_owned(), metadata);
        }
        let pricing = catalog_metadata::pricing_map_with_live(
            registry,
            &slug,
            &models,
            Some(config),
            live_pricing.get(&slug),
        );
        if pricing.as_object().is_some_and(|map| !map.is_empty()) {
            object.insert("pricing".to_owned(), pricing);
        }
        if let Some(usage) =
            catalog_metadata::usage_summary(root, &pool_provider, &usage_cache, now)
        {
            object.insert("usage".to_owned(), usage);
        }
        if let Some((summary, limit)) =
            catalog_metadata::pool_summary_and_limit(root, &pool_provider, &models, now)
        {
            object.insert("credential_pool".to_owned(), summary);
            if let Some(limit) = limit {
                object.insert("limit".to_owned(), limit);
            }
        }
    }
}

/// Live pricing rows for providers that have a pricing fetcher and a configured credential
/// (or a loopback endpoint used by tests); explicit `--refresh` forces a re-fetch.
pub(crate) async fn collect_live_pricing(
    root: &Path,
    config: &Value,
    refresh: bool,
) -> std::collections::BTreeMap<
    String,
    std::collections::BTreeMap<String, hermes_providers::pricing::PricingEntry>,
> {
    let _ = config;
    let mut out = std::collections::BTreeMap::new();
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    for entry in hermes_providers::catalog::canonical_providers() {
        let slug = entry.slug;
        if !hermes_providers::live_pricing::supports_live_pricing(slug) {
            continue;
        }
        let (base_url, key, canonical) = live_catalog::catalog_credentials(root, slug);
        let loopback = base_url.contains("127.0.0.1") || base_url.contains("localhost");
        let authenticated = provider_authenticated(root, slug);
        if !authenticated && !loopback {
            continue;
        }
        let rows = if refresh || loopback {
            // Explicit refresh (or a loopback fixture) fetches and mirrors successful rows.
            hermes_providers::live_pricing::provider_pricing_for_profile(
                root, &canonical, &base_url, &key, refresh, now,
            )
            .await
        } else {
            // Normal opens read the process cache, then the cross-process disk mirror, with no
            // network I/O.
            hermes_providers::live_pricing::peek_provider_pricing_for_profile(
                root, &canonical, &base_url, &key, now,
            )
        };
        if !rows.is_empty() {
            out.insert(slug.to_owned(), rows);
        }
    }
    out
}

/// Prompt for a provider and model without persisting the primary `model:` section. Credentials
/// and saved custom endpoints are written as part of their provider flows.
#[allow(clippy::too_many_arguments)]
pub async fn select_interactive(
    root: &Path,
    source: &str,
    merged: &Value,
    config: &ModelConfig,
    current_model: &str,
    current_provider: &str,
    settings: &FlowSettings,
    console: &mut Console<'_>,
) -> Result<Option<Selection>> {
    crate::model_setup::select(
        root,
        source,
        merged,
        config,
        current_model,
        current_provider,
        settings,
        console,
    )
    .await
}

pub(crate) fn save_model_selection(root: &Path, selection: &Selection) -> Result<()> {
    let source = read_config(root)?;
    let mut updated = source.clone();
    if selection.model.is_empty() {
        if let Some(effort) = &selection.reasoning_effort {
            updated = doc::set_text(
                &updated,
                "agent.reasoning_effort",
                &Value::String(effort.clone()),
                false,
            )
            .context("write agent.reasoning_effort")?;
        }
        crate::config_cmd::write_config(root, &updated).context("write reasoning effort")?;
        return Ok(());
    }
    // A legacy scalar `model: old-model` is promoted to a mapping before adding sub-keys.
    let parsed = doc::parse_document(&updated).unwrap_or_else(|_| serde_json::json!({}));
    if let Some(model_value) = parsed.get("model")
        && !model_value.is_object()
        && !model_value.is_null()
    {
        let old = model_value.as_str().map(str::trim).unwrap_or("").to_owned();
        let replacement = if old.is_empty() {
            serde_json::json!({})
        } else {
            serde_json::json!({"default": old})
        };
        updated = doc::set_text(&updated, "model", &replacement, false)
            .context("promote model section")?;
    }
    updated = doc::set_text(
        &updated,
        "model.default",
        &Value::String(selection.model.clone()),
        false,
    )?;
    if !selection.provider.trim().is_empty() {
        updated = doc::set_text(
            &updated,
            "model.provider",
            &Value::String(selection.provider.clone()),
            false,
        )?;
    }
    match &selection.base_url {
        Some(base_url) => {
            updated = doc::set_text(
                &updated,
                "model.base_url",
                &Value::String(base_url.clone()),
                false,
            )?;
        }
        None => {
            if let Some(next) = doc::unset_text(&updated, "model.base_url")? {
                updated = next;
            }
        }
    }
    match &selection.api_mode {
        Some(mode) => {
            updated = doc::set_text(
                &updated,
                "model.api_mode",
                &Value::String(mode.clone()),
                false,
            )?;
        }
        None => {
            if let Some(next) = doc::unset_text(&updated, "model.api_mode")? {
                updated = next;
            }
        }
    }
    match &selection.api_key {
        Some(api_key) => {
            updated = doc::set_text(
                &updated,
                "model.api_key",
                &Value::String(api_key.clone()),
                false,
            )?;
        }
        None => {
            for key in [
                "model.api_key",
                "model.api",
                "model.key_env",
                "model.api_key_env",
            ] {
                if let Some(next) = doc::unset_text(&updated, key)? {
                    updated = next;
                }
            }
        }
    }
    if let Some(effort) = &selection.reasoning_effort {
        updated = doc::set_text(
            &updated,
            "agent.reasoning_effort",
            &Value::String(effort.clone()),
            false,
        )
        .context("write agent.reasoning_effort")?;
    }
    crate::config_cmd::write_config(root, &updated).context("write model selection")?;
    Ok(())
}

pub async fn run(root: &Path, options: ModelOptions) -> Result<()> {
    let mut console = Console::stdio();
    run_with_console(root, options, &mut console).await
}

pub async fn run_with_console(
    root: &Path,
    options: ModelOptions,
    console: &mut Console<'_>,
) -> Result<()> {
    let source = read_config(root)?;
    let config_value =
        doc::merged_config_for_profile(root, &source).context("parse profile config")?;
    let model = doc::get_path(&config_value, "model.default")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .or_else(|| {
            doc::get_path(&config_value, "model")
                .ok()
                .flatten()
                .and_then(Value::as_str)
        })
        .filter(|model| !model.trim().is_empty())
        .unwrap_or("(not set)")
        .to_owned();
    let provider = doc::get_path(&config_value, "model.provider")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .filter(|provider| !provider.trim().is_empty())
        .unwrap_or("(auto)")
        .to_owned();
    let parsed = ModelConfig::parse_for_profile(root, &source).unwrap_or_default();
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    if options.refresh {
        live_catalog::clear_provider_models_cache(root, None);
        let _ = std::fs::remove_file(live_catalog::manifest_cache_path(root));
        let _ = models_dev::load_models_dev_from_config(root, &config_value, now, true);
        let _ = catalog_manifest::load_manifest_from_config(root, &config_value, now, true);
        hermes_providers::live_pricing::clear_pricing_disk_mirror(root);
        if !options.json {
            console.line("  Cleared model picker cache.");
            console.line("Live model-catalog refresh: fetching provider catalogs.");
        }
    }
    let registry = if options.refresh {
        models_dev::load_models_dev_from_config(root, &config_value, now, false)
    } else {
        models_dev::load_models_dev_from_config_swr_default(root, &config_value, false)
    };
    if !options.refresh {
        let _ = catalog_manifest::load_manifest_from_config_swr_default(root, &config_value, false);
    }
    if options.json {
        let refresh = options.refresh;
        let rows = collect_rows(
            root,
            &parsed,
            &config_value,
            if provider == "(auto)" { "" } else { &provider },
            if model == "(not set)" { "" } else { &model },
            refresh,
        )
        .await?;
        let mut payload = picker::options_payload(rows, &model, &provider);
        let live_pricing = collect_live_pricing(root, &config_value, refresh).await;
        decorate_options_payload(
            root,
            &mut payload,
            &registry,
            &config_value,
            now,
            &live_pricing,
        );
        console.line(serde_json::to_string_pretty(&payload).context("serialize model options")?);
        return Ok(());
    }
    console.line(format!("Current model:    {model}"));
    console.line(format!("Current provider: {provider}"));
    let current_model_name = if model == "(not set)" { "" } else { &model };
    let current_provider_name = if provider == "(auto)" { "" } else { &provider };
    if !current_model_name.is_empty()
        && let Some(info) = models_dev::get_model_info(
            &registry,
            current_provider_name,
            current_model_name,
            Some(&config_value),
        )
    {
        console.line(format!("Context window:   {} tokens", info.context_window));
        console.line(format!("Capabilities:     {}", info.format_capabilities()));
        if info.has_cost_data() {
            console.line(format!(
                "Pricing:          {} input / {} output per Mtok",
                hermes_providers::pricing::format_price_per_mtok(
                    &hermes_providers::pricing::per_token(info.cost_input)
                ),
                hermes_providers::pricing::format_price_per_mtok(
                    &hermes_providers::pricing::per_token(info.cost_output)
                ),
            ));
        }
    }
    console.blank();
    console.line("Registered providers:");
    for profile in hermes_providers::profiles::ALL {
        let aliases = if profile.aliases.is_empty() {
            String::new()
        } else {
            format!("  aliases: {}", profile.aliases.join(", "))
        };
        console.line(format!(
            "  {}{aliases}  [{}]",
            profile.name, profile.base_url
        ));
    }
    let current_model = if model == "(not set)" { "" } else { &model };
    let current_provider = if provider == "(auto)" { "" } else { &provider };
    let selection = select_interactive(
        root,
        &source,
        &config_value,
        &parsed,
        current_model,
        current_provider,
        &options.flow_settings(true),
        console,
    )
    .await?;
    match selection {
        Some(selection) => {
            save_model_selection(root, &selection)?;
            if let Some(effort) = &selection.reasoning_effort {
                if effort == "none" {
                    console.line("Reasoning disabled for this model.");
                } else {
                    console.line(format!("Reasoning effort set to: {effort}"));
                }
            }
            if selection.model.is_empty() {
                // The reasoning-only action changed no model.
            } else {
                console.line(format!(
                    "\n  \u{2713} Saved default model: {} ({})",
                    selection.model, selection.provider
                ));
            }
        }
        None => console.line("No change."),
    }
    Ok(())
}
