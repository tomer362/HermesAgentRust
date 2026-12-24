//! `hermes model` — provider/model picker, live catalog refresh and JSON option rows.
//!
//! Ports the bounded `hermes model` surface: the current `model.default`/`model.provider` summary,
//! the numbered provider -> model picker (`auth_model_picker.py`), live `/v1/models` discovery
//! with the provider-models disk cache (`live_catalog.rs`), `--refresh` cache busting and a
//! machine-readable `--json` payload for dashboards/tests.

use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::document as doc;
use hermes_config::model::ModelConfig;
use hermes_providers::live_catalog;
use hermes_providers::picker::{self, PickerChoice, ProviderOptionRow};
use hermes_providers::{catalog_manifest, catalog_metadata, models_dev, usage_windows};
use hermes_tools::profile_config::read_config;
use serde_json::Value;

#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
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

/// One picked provider/model route before it is persisted.
#[derive(Clone, Debug, PartialEq)]
pub struct Selection {
    pub provider: String,
    pub model: String,
    pub base_url: Option<String>,
    pub api_mode: Option<String>,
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

fn provider_authenticated(root: &Path, slug: &str) -> bool {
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

fn default_base_url(root: &Path, slug: &str, config: &ModelConfig) -> Option<String> {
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

fn default_api_mode(slug: &str) -> Option<String> {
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

async fn collect_rows(
    root: &Path,
    config: &ModelConfig,
    current_provider: &str,
    current_model: &str,
    refresh: bool,
) -> Result<Vec<ProviderOptionRow>> {
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in hermes_providers::catalog::canonical_providers() {
        let slug = entry.slug.to_owned();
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
        let pricing = catalog_metadata::pricing_map(registry, &slug, &models, Some(config));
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

fn read_line() -> Option<String> {
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_owned()),
    }
}

/// Prompt for a provider and model, returning the selection without persisting anything.
pub async fn select_interactive(
    root: &Path,
    config_text: &str,
    config: &ModelConfig,
    current_model: &str,
    current_provider: &str,
    refresh: bool,
    out: &mut dyn Write,
) -> Result<Option<Selection>> {
    let rows = collect_rows(root, config, current_provider, current_model, refresh).await?;
    let rows = picker::finalize_rows(rows);
    if rows.iter().all(|row| row.models.is_empty()) {
        return Ok(None);
    }
    writeln!(out, "\nSelect a provider:")?;
    for (index, row) in rows.iter().enumerate() {
        let current = if row.is_current {
            "  \u{2190} current"
        } else {
            ""
        };
        let auth = if row.authenticated {
            ""
        } else {
            "  (not configured)"
        };
        writeln!(
            out,
            "  {}. {} ({}){auth}{current}",
            index + 1,
            row.label,
            row.slug
        )?;
    }
    write!(out, "Choice [1-{}] (default: skip): ", rows.len())?;
    out.flush()?;
    let Some(answer) = read_line() else {
        return Ok(None);
    };
    if answer.is_empty() {
        return Ok(None);
    }
    let Ok(number) = answer.parse::<usize>() else {
        return Ok(None);
    };
    if number == 0 || number > rows.len() {
        return Ok(None);
    }
    let row = &rows[number - 1];
    let result = live_catalog::provider_model_ids(root, &row.slug, refresh).await;
    let models = if result.models.is_empty() {
        row.models.clone()
    } else {
        result.models
    };
    let ordered = picker::picker_order(&models, current_model);
    write!(
        out,
        "{}",
        picker::render_numbered_menu(&ordered, current_model, "Select default model:")
    )?;
    write!(out, "Choice [1-{}] (default: skip): ", ordered.len() + 2)?;
    out.flush()?;
    let Some(answer) = read_line() else {
        return Ok(None);
    };
    let model = match picker::parse_choice(&answer, ordered.len()) {
        PickerChoice::Model(index) => ordered.get(index).cloned(),
        PickerChoice::Custom => {
            write!(out, "Enter model name: ")?;
            out.flush()?;
            read_line().filter(|name| !name.is_empty())
        }
        PickerChoice::Skip | PickerChoice::Invalid => None,
    };
    let Some(model) = model else {
        return Ok(None);
    };
    let _ = config_text;
    let base_url = default_base_url(root, &row.slug, config);
    let api_mode = default_api_mode(&row.slug);
    Ok(Some(Selection {
        provider: row.slug.clone(),
        model,
        base_url,
        api_mode,
    }))
}

fn save_selection(root: &Path, selection: &Selection) -> Result<()> {
    let source = read_config(root)?;
    let mut updated = doc::set_text(
        &source,
        "model.default",
        &Value::String(selection.model.clone()),
        false,
    )?;
    updated = doc::set_text(
        &updated,
        "model.provider",
        &Value::String(selection.provider.clone()),
        false,
    )?;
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
    crate::config_cmd::write_config(root, &updated).context("write model selection")?;
    Ok(())
}

pub async fn run(root: &Path, options: ModelOptions) -> Result<()> {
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
        if !options.json {
            println!("  Cleared model picker cache.");
            println!("Live model-catalog refresh: fetching provider catalogs.");
        }
    }
    let registry = models_dev::load_models_dev_from_config(root, &config_value, now, false);
    if options.json {
        let refresh = options.refresh;
        let rows = collect_rows(
            root,
            &parsed,
            if provider == "(auto)" { "" } else { &provider },
            if model == "(not set)" { "" } else { &model },
            refresh,
        )
        .await?;
        let mut payload = picker::options_payload(rows, &model, &provider);
        decorate_options_payload(root, &mut payload, &registry, &config_value, now);
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).context("serialize model options")?
        );
        return Ok(());
    }
    println!("Current model:    {model}");
    println!("Current provider: {provider}");
    let current_model_name = if model == "(not set)" { "" } else { &model };
    let current_provider_name = if provider == "(auto)" { "" } else { &provider };
    if !current_model_name.is_empty() {
        if let Some(info) = models_dev::get_model_info(
            &registry,
            current_provider_name,
            current_model_name,
            Some(&config_value),
        ) {
            println!("Context window:   {} tokens", info.context_window);
            println!("Capabilities:     {}", info.format_capabilities());
            if info.has_cost_data() {
                println!(
                    "Pricing:          {} input / {} output per Mtok",
                    hermes_providers::pricing::format_price_per_mtok(
                        &hermes_providers::pricing::per_token(info.cost_input)
                    ),
                    hermes_providers::pricing::format_price_per_mtok(
                        &hermes_providers::pricing::per_token(info.cost_output)
                    ),
                );
            }
        }
    }
    println!();
    println!("Registered providers:");
    for profile in hermes_providers::profiles::ALL {
        let aliases = if profile.aliases.is_empty() {
            String::new()
        } else {
            format!("  aliases: {}", profile.aliases.join(", "))
        };
        println!("  {}{aliases}  [{}]", profile.name, profile.base_url);
    }
    let mut out = io::stdout();
    let current_model = if model == "(not set)" { "" } else { &model };
    let current_provider = if provider == "(auto)" { "" } else { &provider };
    let selection = select_interactive(
        root,
        &source,
        &parsed,
        current_model,
        current_provider,
        options.refresh,
        &mut out,
    )
    .await?;
    match selection {
        Some(selection) => {
            save_selection(root, &selection)?;
            println!(
                "\n  \u{2713} Saved default model: {} ({})",
                selection.model, selection.provider
            );
        }
        None => println!("No change."),
    }
    Ok(())
}
