//! Live/cached ACP model catalog, provider validation and context-window resolution.
//!
//! Mirrors the bounded provider-facing half of upstream `acp_adapter/model_catalog.py`:
//! canonical provider catalogs (including cached live rows and an injectable live-catalog
//! seam), named `providers:` / `custom_providers:` entries with `custom:<slug>` choice ids,
//! semantic deduplication (`ollama` == `custom:ollama`), Codex account-discovery gating,
//! provider-validated `provider:model` switching and context-window lookup for `usage_update`.

use std::collections::HashSet;
use std::path::Path;

use hermes_config::model::ModelConfig;
use hermes_config::providers::CustomProvider;
use serde_json::{Value, json};

use crate::session_config::MAX_MODELS_PER_PROVIDER;

/// Extra (typically live `/models` discovery) model ids for one provider.
///
/// Production hosts can wire an HTTP probe/cache here; the default implementation only reads the
/// profile's on-disk provider-model cache (no network I/O), so tests and offline runs stay
/// deterministic. `provider` is either a canonical provider id or `custom:<slug>`.
pub trait ModelCatalogSource: Send + Sync {
    fn live_models(&self, profile_root: Option<&Path>, provider: &str) -> Vec<String>;
}

/// Default cached-only catalog source (no network I/O).
#[derive(Clone, Copy, Debug, Default)]
pub struct CachedModelCatalogSource;

impl ModelCatalogSource for CachedModelCatalogSource {
    fn live_models(&self, profile_root: Option<&Path>, provider: &str) -> Vec<String> {
        let Some(root) = profile_root else {
            return Vec::new();
        };
        let cache = hermes_providers::live_catalog::load_provider_cache(root);
        let raw = provider.trim();
        let lower = raw.to_ascii_lowercase();
        let mut candidates = vec![raw.to_owned(), lower.clone()];
        if let Some(stripped) = lower.strip_prefix("custom:")
            && !stripped.is_empty()
        {
            candidates.push(stripped.to_owned());
            candidates.push(format!("custom:{stripped}"));
        }
        if lower == "custom:ollama" || lower == "ollama" {
            candidates.push("ollama".to_owned());
            candidates.push("custom:ollama".to_owned());
        }
        for candidate in candidates {
            let Some(entry) = cache.get(&candidate) else {
                continue;
            };
            if !candidate.starts_with("custom:") {
                let fingerprint =
                    hermes_providers::live_catalog::credential_fingerprint(root, &candidate);
                if !entry.fp.is_empty() && !fingerprint.is_empty() && entry.fp != fingerprint {
                    continue;
                }
            }
            let models = filter_live_models(entry.models.clone());
            if !models.is_empty() {
                return models;
            }
        }
        Vec::new()
    }
}

pub fn load_profile_config(profile_root: Option<&Path>) -> ModelConfig {
    let Some(root) = profile_root else {
        return ModelConfig::default();
    };
    let raw = hermes_config::profile_config::read_config(root).unwrap_or_default();
    ModelConfig::parse_for_profile(root, &raw).unwrap_or_default()
}

fn filter_live_models(models: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    hermes_providers::catalog::without_generation_models(&models)
        .into_iter()
        .filter(|model| {
            let trimmed = model.trim();
            !trimmed.is_empty() && seen.insert(trimmed.to_owned())
        })
        .take(MAX_MODELS_PER_PROVIDER)
        .collect()
}

fn custom_slug(entry: &CustomProvider) -> String {
    let identity = entry
        .provider_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .unwrap_or_else(|| entry.name.trim());
    let normalized = identity.to_lowercase().replace(' ', "-");
    if normalized.starts_with("custom:") {
        normalized
    } else {
        format!("custom:{normalized}")
    }
}

fn custom_declared_models(entry: &CustomProvider) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |model: &str| {
        let model = model.trim();
        if !model.is_empty() && seen.insert(model.to_owned()) {
            out.push(model.to_owned());
        }
    };
    if let Some(model) = &entry.model {
        push(model);
    }
    for model in entry.models.keys() {
        push(model);
    }
    out
}

fn custom_credential(profile_root: Option<&Path>, entry: &CustomProvider) -> bool {
    if entry
        .api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty())
        || entry
            .key_cmd
            .as_deref()
            .is_some_and(|command| !command.trim().is_empty())
    {
        return true;
    }
    let Some(name) = entry
        .key_env
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return false;
    };
    let profile_value = profile_root
        .map(hermes_config::credentials::ProfileEnv::load)
        .and_then(|env| env.resolve(name, |variable| std::env::var(variable).ok()));
    profile_value
        .or_else(|| std::env::var(name).ok())
        .is_some_and(|value| !value.trim().is_empty())
}

fn looks_like_local_ollama(entry: &CustomProvider) -> bool {
    let identity = format!(
        "{} {}",
        entry.provider_key.as_deref().unwrap_or_default(),
        entry.name
    )
    .to_ascii_lowercase();
    identity.contains("ollama")
}

/// One custom-provider catalog row: `(slug, label, models)`.
pub fn named_custom_provider_catalogs(
    profile_root: Option<&Path>,
    config: &ModelConfig,
    source: Option<&dyn ModelCatalogSource>,
) -> Vec<(String, String, Vec<String>)> {
    let default_source = CachedModelCatalogSource;
    let source = source.unwrap_or(&default_source);
    let mut catalogs = Vec::new();
    for entry in &config.custom_providers.entries {
        let slug = custom_slug(entry);
        if entry.name.trim().is_empty() || entry.base_url.trim().is_empty() {
            continue;
        }
        let declared = custom_declared_models(entry);
        let live = source.live_models(profile_root, &slug);
        let addressable = !declared.is_empty()
            || custom_credential(profile_root, entry)
            || looks_like_local_ollama(entry)
            || !live.is_empty();
        if !addressable {
            continue;
        }
        let mut models = declared.clone();
        for model in live {
            if !models.iter().any(|existing| existing == &model) {
                models.push(model);
            }
        }
        models.truncate(MAX_MODELS_PER_PROVIDER);
        catalogs.push((slug, entry.name.trim().to_owned(), models));
    }
    catalogs
}

fn semantic_provider(provider: &str) -> String {
    let raw = provider.trim().to_ascii_lowercase();
    if raw == "ollama" || raw == "custom:ollama" {
        return "ollama".to_owned();
    }
    if raw.starts_with("custom:") {
        return raw;
    }
    hermes_providers::catalog::normalize_provider(&raw)
}

fn current_provider_identity(provider: &str, config: &ModelConfig) -> String {
    let raw = provider.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return String::new();
    }
    if raw == "ollama" {
        return "custom:ollama".to_owned();
    }
    if raw.starts_with("custom:") {
        return raw;
    }
    if let Some(entry) = config.custom_providers.entries.iter().find(|entry| {
        custom_slug(entry) == raw
            || entry.name.eq_ignore_ascii_case(&raw)
            || entry
                .provider_key
                .as_deref()
                .is_some_and(|key| key.eq_ignore_ascii_case(&raw))
    }) && !known_provider_name(&raw, config)
    {
        return custom_slug(entry);
    }
    let normalized = hermes_providers::catalog::normalize_provider(&raw);
    if normalized == "custom" {
        // `local`/`vllm` aliases map to bare custom; keep the configured provider identity.
        raw
    } else {
        normalized
    }
}

fn encode_model_choice(provider: &str, model: &str) -> String {
    let provider = provider.trim();
    let model = model.trim();
    if provider.is_empty() || provider == "fixture" {
        model.to_owned()
    } else {
        format!("{provider}:{model}")
    }
}

fn codex_requires_account_discovery(model: &str) -> bool {
    let normalized =
        hermes_providers::model_normalize::normalize_model_for_provider(model, "openai-codex");
    hermes_providers::capabilities::is_astra_model(model)
        || hermes_providers::capabilities::GPT62_MODEL_IDS.contains(&normalized.as_str())
}

fn catalog_for_provider(
    provider: &str,
    profile_root: Option<&Path>,
    source: &dyn ModelCatalogSource,
) -> Vec<String> {
    let raw = provider.trim().to_ascii_lowercase();
    if raw.is_empty() || raw == "fixture" || raw == "fake" || raw.starts_with("custom:") {
        return Vec::new();
    }
    if raw == "ollama" {
        let live = source.live_models(profile_root, "ollama");
        return filter_live_models(live);
    }
    let canonical = hermes_providers::catalog::normalize_provider(&raw);
    let curated = hermes_providers::catalog::static_catalog(&canonical)
        .iter()
        .map(|model| (*model).to_owned())
        .collect::<Vec<_>>();
    let live = filter_live_models(source.live_models(profile_root, &raw));
    let live_opt = (!live.is_empty()).then_some(live.as_slice());
    let fallback_refs: Vec<&str> = curated.iter().map(String::as_str).collect();
    let merged =
        hermes_providers::catalog::merge_profile_catalog(&canonical, &fallback_refs, live_opt)
            .unwrap_or_default();
    filter_live_models(merged)
}

/// Build the ACP `models` state using an injectable catalog source.
pub fn model_state_with_source(
    model: &str,
    provider: &str,
    profile_root: Option<&Path>,
    source: Option<&dyn ModelCatalogSource>,
) -> Option<Value> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    let config = load_profile_config(profile_root);
    let default_source = CachedModelCatalogSource;
    let source = source.unwrap_or(&default_source);
    let raw_provider = provider.trim();
    let provider_identity = current_provider_identity(raw_provider, &config);
    let provider_label = if raw_provider.is_empty() {
        "model".to_owned()
    } else if provider_identity.starts_with("custom:") || provider_identity == "custom" {
        config
            .custom_providers
            .entries
            .iter()
            .find(|entry| custom_slug(entry) == provider_identity)
            .map(|entry| entry.name.clone())
            .unwrap_or_else(|| "Custom endpoint".to_owned())
    } else {
        hermes_providers::catalog::provider_label(&provider_identity)
    };

    struct Row {
        provider: String,
        row: Value,
    }
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_semantic: HashSet<String> = HashSet::new();
    let mut rows: Vec<Row> = Vec::new();
    let mut empty_authoritative: HashSet<String> = HashSet::new();

    let mut add = |provider_id: &str, model_id: &str, name: String, description: String| {
        let model_id = model_id.trim();
        if model_id.is_empty() {
            return;
        }
        let choice_id = encode_model_choice(provider_id, model_id);
        if choice_id.is_empty() {
            return;
        }
        let semantic_id = format!("{}:{model_id}", semantic_provider(provider_id));
        if !seen_ids.insert(choice_id.clone()) || !seen_semantic.insert(semantic_id) {
            return;
        }
        rows.push(Row {
            provider: provider_id.to_owned(),
            row: json!({
                "modelId": choice_id,
                "name": name,
                "description": description,
            }),
        });
    };

    let canonical_codex = semantic_provider(&provider_identity) == "openai-codex";
    let current_requires_discovery = canonical_codex && codex_requires_account_discovery(model);
    let current_choice = encode_model_choice(&provider_identity, model);

    // Current row first (unless it is an account-gated Codex model or its provider catalog is
    // authoritative-empty, handled below).
    if !current_requires_discovery {
        add(
            &provider_identity,
            model,
            model.to_owned(),
            format!("Provider: {provider_label} • current"),
        );
    }

    // Canonical provider catalog (static merged with cached/injected live rows).
    if !provider_identity.is_empty() && !provider_identity.starts_with("custom:") {
        let canonical = if provider_identity == "custom" {
            String::new()
        } else {
            hermes_providers::catalog::normalize_provider(&provider_identity)
        };
        if !canonical.is_empty() && canonical != "custom" {
            let catalog = if canonical == "openai-codex" {
                let live = filter_live_models(source.live_models(profile_root, &provider_identity));
                if live.is_empty() {
                    catalog_for_provider(&provider_identity, profile_root, source)
                } else {
                    live
                }
            } else {
                catalog_for_provider(&provider_identity, profile_root, source)
            };
            let encoded_provider = if canonical == "ollama" {
                "custom:ollama".to_owned()
            } else {
                canonical.clone()
            };
            for catalog_model in catalog.into_iter().take(MAX_MODELS_PER_PROVIDER) {
                let is_current = catalog_model == model
                    && semantic_provider(&encoded_provider)
                        == semantic_provider(&provider_identity);
                let mut description = format!("Provider: {provider_label}");
                if is_current {
                    description.push_str(" • current");
                }
                add(
                    &encoded_provider,
                    &catalog_model,
                    catalog_model.clone(),
                    description,
                );
            }
        }
    }

    // Named custom provider catalogs are appended after the canonical provider rows.
    let named = named_custom_provider_catalogs(profile_root, &config, Some(source));
    for (slug, label, models) in &named {
        if models.is_empty() {
            empty_authoritative.insert(slug.clone());
            continue;
        }
        for catalog_model in models {
            let is_current = slug == &provider_identity && catalog_model == model;
            let mut description = format!("Provider: {label}");
            if is_current {
                description.push_str(" • current");
            }
            add(slug, catalog_model, catalog_model.clone(), description);
        }
    }

    // Bare/legacy provider custom identities that equal a named slug are included above; aliases
    // are not duplicated.
    let current_is_empty = !provider_identity.is_empty()
        && empty_authoritative.iter().any(|candidate| {
            candidate == &provider_identity
                || candidate == &raw_provider.to_ascii_lowercase()
                || (raw_provider.is_empty() && candidate.is_empty())
        });
    if current_is_empty {
        rows.retain(|row| {
            !empty_authoritative
                .iter()
                .any(|empty| semantic_provider(empty) == semantic_provider(&row.provider))
        });
    }
    if current_is_empty && rows.is_empty() {
        return Some(json!({
            "currentModelId": "",
            "availableModels": [],
        }));
    }
    let available: Vec<Value> = rows.into_iter().map(|row| row.row).collect();
    if available.is_empty() && !current_requires_discovery {
        return None;
    }
    let current_model_id = if current_is_empty {
        ""
    } else {
        current_choice.as_str()
    };
    Some(json!({
        "currentModelId": current_model_id,
        "availableModels": available,
    }))
}

/// Parse a model picker choice into `(provider, model, explicit_provider)`.
///
/// Colons delimit a provider only when the left side is a known provider/alias (or a configured /
/// plugin `custom:<slug>` identity with the longest prefix winning); vendor/model slugs such as
/// `anthropic/claude-example:beta` or `qwen3:14b` stay model names.
pub fn parse_model_input(
    raw: &str,
    current_provider: &str,
    config: &ModelConfig,
) -> (String, String, bool) {
    let stripped = raw.trim();
    if stripped.is_empty() {
        return (
            current_provider.trim().to_ascii_lowercase(),
            String::new(),
            false,
        );
    }
    let Some(colon) = stripped.find(':') else {
        return (
            current_provider.trim().to_ascii_lowercase(),
            stripped.to_owned(),
            false,
        );
    };
    if colon == 0 {
        return (
            current_provider.trim().to_ascii_lowercase(),
            stripped.to_owned(),
            false,
        );
    }
    let provider_part = stripped[..colon].trim().to_ascii_lowercase();
    let model_part = stripped[colon + 1..].trim();
    if provider_part.is_empty() || model_part.is_empty() {
        return (
            current_provider.trim().to_ascii_lowercase(),
            stripped.to_owned(),
            false,
        );
    }
    if provider_part == "custom" {
        let lowered = stripped.to_ascii_lowercase();
        let mut custom_ids: Vec<String> = config
            .custom_providers
            .entries
            .iter()
            .map(custom_slug)
            .collect();
        for profile in hermes_providers::registry::plugin_profiles() {
            custom_ids.push(profile.name.clone());
        }
        custom_ids.sort_by_key(|id| std::cmp::Reverse(id.len()));
        for custom_id in custom_ids {
            if lowered.starts_with(&format!("{custom_id}:")) {
                let model = stripped[custom_id.len() + 1..].trim().to_owned();
                return (custom_id, model, true);
            }
        }
        if let Some((name, actual)) = model_part.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let actual = actual.trim();
            if !name.is_empty() && !actual.is_empty() {
                let candidate = format!("custom:{name}");
                if config
                    .custom_providers
                    .entries
                    .iter()
                    .any(|entry| custom_slug(entry) == candidate)
                {
                    return (candidate, actual.to_owned(), true);
                }
            }
            return ("custom".to_owned(), model_part.to_owned(), true);
        }
        return ("custom".to_owned(), model_part.to_owned(), true);
    }
    if known_provider_name(&provider_part, config) {
        return (
            hermes_providers::catalog::normalize_provider(&provider_part),
            model_part.to_owned(),
            true,
        );
    }
    (
        current_provider.trim().to_ascii_lowercase(),
        stripped.to_owned(),
        false,
    )
}

fn known_provider_name(part: &str, config: &ModelConfig) -> bool {
    let raw = part.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return false;
    }
    if raw == "custom" || raw == "fixture" || raw == "fake" || raw == "moa" {
        return true;
    }
    if raw.starts_with("custom:") {
        return config
            .custom_providers
            .entries
            .iter()
            .any(|entry| custom_slug(entry) == raw)
            || hermes_providers::registry::plugin_profile(&raw).is_some();
    }
    if hermes_providers::registry::plugin_profile(&raw).is_some() {
        return true;
    }
    let normalized = hermes_providers::catalog::normalize_provider(&raw);
    hermes_providers::catalog::canonical_provider(&raw).is_some()
        || hermes_providers::catalog::canonical_provider(&normalized).is_some()
        || hermes_providers::provider_data::resolve_provider_data(&raw).is_some()
        || hermes_providers::registry::profile(&raw).is_some()
        || hermes_providers::registry::profile(&normalized).is_some()
}

fn validate_provider_exists(provider: &str, config: &ModelConfig) -> bool {
    let raw = provider.trim().to_ascii_lowercase();
    if raw.is_empty() || matches!(raw.as_str(), "fixture" | "fake" | "custom" | "moa") {
        return true;
    }
    if raw.starts_with("custom:") {
        return config
            .custom_providers
            .entries
            .iter()
            .any(|entry| custom_slug(entry) == raw)
            || hermes_providers::registry::plugin_profile(&raw).is_some();
    }
    known_provider_name(&raw, config)
}

/// Validate a `provider:model` / bare model choice against the profile's provider catalog.
///
/// Rejections carry upstream-compatible prose; ACP callers map them to `-32602` with
/// `data.details`. Configured custom endpoints are accepted as providers (unknown remote model
/// ids are soft-accepted like upstream's custom-endpoint validation), while unknown provider
/// prefixes, bare custom providers with unknown `custom:<slug>` names and generation-only models
/// fail closed.
pub fn validate_model_choice(
    raw: &str,
    current_provider: &str,
    profile_root: Option<&Path>,
) -> Result<(String, String), String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("model name must not be empty".to_owned());
    }
    let config = load_profile_config(profile_root);
    let current_identity = current_provider_identity(current_provider, &config);
    let (provider, model, explicit) = parse_model_input(raw, current_provider, &config);
    if explicit && !validate_provider_exists(&provider, &config) {
        return Err(format!(
            "Unknown provider '{provider}'. Check 'hermes model' for available providers."
        ));
    }
    if !explicit {
        // A provider-looking colon prefix that is not a known provider is still an unknown
        // provider rejection unless the current route is a custom/ollama endpoint where colon
        // tags are ordinary model ids (e.g. `qwen3:14b`).
        let current_is_custom = current_identity.starts_with("custom:")
            || matches!(current_identity.as_str(), "custom" | "ollama");
        if !current_is_custom
            && let Some((left, right)) = model.split_once(':')
            && !left.contains(['/', '.'])
            && !right.is_empty()
            && !left.trim().is_empty()
            && left
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
            && !known_provider_name(left, &config)
            && !raw.starts_with('/')
            && !raw.starts_with('.')
        {
            return Err(format!(
                "Unknown provider '{}'. Check 'hermes model' for available providers.",
                left.trim().to_ascii_lowercase()
            ));
        }
    }
    let model = if !explicit {
        // Static short aliases (`sonnet`, `gpt5`, ...) resolve against the current provider's
        // catalog first, then canonical providers.
        if let Some((alias_provider, alias_model)) =
            hermes_providers::catalog::resolve_static_model_alias(raw, &current_identity)
        {
            let alias_provider = if alias_provider == "ollama" {
                "custom:ollama".to_owned()
            } else {
                alias_provider
            };
            if validate_provider_exists(&alias_provider, &config) {
                if hermes_providers::catalog::is_known_non_chat_model(&alias_model) {
                    return Err(format!(
                        "`{alias_model}` is a generation model and cannot be used for chat. Pick a chat model, or use image generation for image models."
                    ));
                }
                return Ok((alias_provider, alias_model));
            }
        }
        model
    } else {
        model
    };
    if model.trim().is_empty() {
        return Err("model name must not be empty".to_owned());
    }
    if hermes_providers::catalog::is_known_non_chat_model(&model) {
        return Err(format!(
            "`{model}` is a generation model and cannot be used for chat. Pick a chat model, or use image generation for image models."
        ));
    }
    let provider = if provider.is_empty() {
        current_identity
    } else if provider.starts_with("custom:")
        || validate_provider_exists(&provider, &config) && known_provider_name(&provider, &config)
    {
        provider
    } else if let Some(entry) = config.custom_providers.entries.iter().find(|entry| {
        entry.name.eq_ignore_ascii_case(&provider)
            || entry
                .provider_key
                .as_deref()
                .is_some_and(|key| key.eq_ignore_ascii_case(&provider))
            || custom_slug(entry) == provider
    }) {
        custom_slug(entry)
    } else {
        provider
    };
    Ok((provider, model))
}

/// Resolve the context window (`usage_update.size`) for a session route.
///
/// Gated on an explicit profile root so scripted/no-profile hosts do not emit synthetic context
/// indicators. Resolution order: `model.context_length`, custom-provider per-model
/// `context_length`, then the offline provider/metadata lookup (with upstream's 256K fallback).
pub fn context_window(profile_root: Option<&Path>, model: &str, provider: &str) -> Option<u64> {
    let root = profile_root?;
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    let config = load_profile_config(Some(root));
    let provider_lower = provider.trim().to_ascii_lowercase();
    let mut base_url = config.base_url.clone().unwrap_or_default();
    let mut custom_context = None;
    if (provider_lower.starts_with("custom:")
        || provider_lower == "custom"
        || provider_lower == "ollama")
        && let Some(entry) = config.custom_providers.entries.iter().find(|entry| {
            custom_slug(entry) == provider_lower
                || entry.name.eq_ignore_ascii_case(&provider_lower)
                || (provider_lower == "ollama" && looks_like_local_ollama(entry))
        })
    {
        if !entry.base_url.trim().is_empty() {
            base_url = entry.base_url.trim().to_owned();
        }
        custom_context = entry
            .models
            .get(model)
            .and_then(|capabilities| capabilities.context_length);
    }
    if let Some(context) = config.context_length.filter(|value| *value > 0) {
        return Some(context);
    }
    if let Some(context) = custom_context.filter(|value| *value > 0) {
        return Some(context);
    }
    let provider_for_lookup = if provider_lower.starts_with("custom:") || provider_lower == "ollama"
    {
        "custom"
    } else {
        provider.trim()
    };
    Some(hermes_providers::context_lengths::get_model_context_length(
        model,
        provider_for_lookup,
        &base_url,
        None,
    ))
}

/// Estimate current context occupancy (`usage_update.used`) from the persisted/visible history.
pub fn estimate_context_tokens(history: &[hermes_contracts::Message]) -> u64 {
    let mut chars = 0usize;
    for message in history {
        match message {
            hermes_contracts::Message::User { content } => chars += content.len(),
            hermes_contracts::Message::Assistant { content, reasoning } => {
                chars += content.len();
                for item in reasoning {
                    let text = match item {
                        Value::String(text) => Some(text.as_str()),
                        Value::Object(object) => object
                            .get("text")
                            .or_else(|| object.get("thinking"))
                            .and_then(Value::as_str),
                        _ => None,
                    };
                    if let Some(text) = text {
                        chars += text.len();
                    }
                }
            }
            hermes_contracts::Message::AssistantToolCalls { content, calls, .. } => {
                chars += content.as_deref().unwrap_or("").len();
                for call in calls {
                    chars += call.name.len() + call.arguments.to_string().len();
                }
            }
            hermes_contracts::Message::Tool { content, .. } => chars += content.len(),
        }
    }
    let tokens = chars.div_ceil(4) as u64;
    // Small fixed per-message overhead keeps pressure estimates non-zero on tiny transcripts.
    tokens.saturating_add(history.len() as u64 * 4)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    struct StaticSource(Vec<(&'static str, Vec<&'static str>)>);

    impl ModelCatalogSource for StaticSource {
        fn live_models(&self, _root: Option<&Path>, provider: &str) -> Vec<String> {
            self.0
                .iter()
                .find(|(name, _)| *name == provider)
                .map(|(_, models)| models.iter().map(|model| (*model).to_owned()).collect())
                .unwrap_or_default()
        }
    }

    #[test]
    fn model_state_includes_named_custom_catalogs_and_roundtrips_choice_ids() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "providers:\n  relay:\n    name: Relay\n    base_url: https://relay.example/v1\n    key_env: RELAY_KEY\n    default_model: model-a\n    models:\n      model-b: {}\n  off:\n    name: Off\n    base_url: https://off.example/v1\n    enabled: false\n",
        )
        .unwrap();
        let state =
            model_state_with_source("model-a", "custom:relay", Some(dir.path()), None).unwrap();
        assert_eq!(state["currentModelId"], "custom:relay:model-a");
        let ids: Vec<&str> = state["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["modelId"].as_str())
            .collect();
        assert_eq!(ids[0], "custom:relay:model-a");
        assert!(ids.contains(&"custom:relay:model-b"));
        let config = load_profile_config(Some(dir.path()));
        assert_eq!(
            parse_model_input("custom:relay:model-b", "custom:relay", &config),
            ("custom:relay".to_owned(), "model-b".to_owned(), true)
        );
        assert_eq!(
            validate_model_choice("custom:relay:model-b", "custom:relay", Some(dir.path()))
                .unwrap(),
            ("custom:relay".to_owned(), "model-b".to_owned())
        );
        assert!(!state.to_string().contains("custom:off"));
    }

    #[test]
    fn live_catalog_source_extends_and_dedupes_semantic_ollama_rows() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "providers:\n  ollama:\n    name: Ollama\n    base_url: http://127.0.0.1:11434/v1\n",
        )
        .unwrap();
        let source = StaticSource(vec![
            ("openai", vec!["gpt-live"]),
            ("custom:ollama", vec!["qwen3:1.7b", "qwen3:1.7b"]),
        ]);
        let state =
            model_state_with_source("gpt-5.4", "openai", Some(dir.path()), Some(&source)).unwrap();
        let rows = state["availableModels"].as_array().unwrap();
        assert_eq!(rows[0]["modelId"], "openai:gpt-5.4");
        assert!(rows.iter().any(|row| row["modelId"] == "openai:gpt-live"));
        assert_eq!(
            rows.iter()
                .filter(|row| row["modelId"] == "openai:gpt-live")
                .count(),
            1
        );

        let ollama =
            model_state_with_source("qwen3:1.7b", "ollama", Some(dir.path()), Some(&source))
                .unwrap();
        assert_eq!(ollama["currentModelId"], "custom:ollama:qwen3:1.7b");
        let rows = ollama["availableModels"].as_array().unwrap();
        assert_eq!(
            rows.iter()
                .filter(|row| row["modelId"] == "custom:ollama:qwen3:1.7b")
                .count(),
            1
        );
    }

    #[test]
    fn provider_validation_rejects_unknown_and_generation_and_keeps_vendor_colon_models() {
        let dir = TempDir::new().unwrap();
        assert!(
            validate_model_choice("notaprovider:whatever", "anthropic", Some(dir.path())).is_err()
        );
        assert!(validate_model_choice("openai:gpt-image-1", "openai", Some(dir.path())).is_err());
        assert_eq!(
            validate_model_choice(
                "anthropic/claude-example:beta",
                "anthropic",
                Some(dir.path())
            )
            .unwrap(),
            (
                "anthropic".to_owned(),
                "anthropic/claude-example:beta".to_owned()
            )
        );
        assert_eq!(
            validate_model_choice("openai:gpt-5", "fake", None).unwrap(),
            ("openai".to_owned(), "gpt-5".to_owned())
        );
        assert_eq!(
            validate_model_choice("other-model", "fake", None).unwrap(),
            ("fake".to_owned(), "other-model".to_owned())
        );
    }

    #[test]
    fn context_window_prefers_config_and_custom_context_then_fallback() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "model:\n  context_length: 64000\nproviders:\n  relay:\n    name: Relay\n    base_url: https://relay.example/v1\n    api_key: test-key\n    models:\n      relay-model: {context_length: 123456}\n",
        )
        .unwrap();
        assert_eq!(
            context_window(Some(dir.path()), "relay-model", "custom:relay"),
            Some(64000)
        );
        std::fs::write(
            dir.path().join("config.yaml"),
            "providers:\n  relay:\n    name: Relay\n    base_url: https://relay.example/v1\n    api_key: test-key\n    models:\n      relay-model: {context_length: 123456}\n",
        )
        .unwrap();
        assert_eq!(
            context_window(Some(dir.path()), "relay-model", "custom:relay"),
            Some(123456)
        );
        assert_eq!(
            context_window(Some(dir.path()), "unknown-model", "openai"),
            Some(256000)
        );
        assert_eq!(
            context_window(Some(dir.path()), "gpt-5.4", "openai"),
            Some(1_050_000)
        );
        assert_eq!(context_window(None, "gpt-5.4", "openai"), None);
    }
}
