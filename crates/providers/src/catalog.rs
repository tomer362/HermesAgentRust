//! Provider catalog and model-picker tables (`hermes_cli/models_catalog_static.py`,
//! `hermes_cli/models.py`, `hermes_cli/chat_catalog.py`, `hermes_cli/model_search.py`).
//!
//! These are the offline, deterministic tables the upstream picker, `/model` alias resolution and
//! default-model selection read: canonical provider rows, display groups, aliases, curated model
//! catalogs, fallback lists, picker merge rules and chat-model filtering. Live catalog fetches and
//! disk caches remain outside this crate; [`merge_profile_catalog`] is the pure merge seam a live
//! result plugs into.

use std::sync::OnceLock;

use regex::Regex;

use crate::provider_data::{provider_data, supports_model_listing};

pub use crate::catalog_data::{
    CANONICAL_PROVIDERS, OPENROUTER_MODELS, PROVIDER_ALIASES, PROVIDER_GROUPS, PROVIDER_MODELS,
    VERCEL_AI_GATEWAY_MODELS,
};

/// One canonical provider row shown by `hermes model` / `/model`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProviderEntry {
    pub slug: &'static str,
    pub label: &'static str,
    pub description: &'static str,
}

/// Display-only provider grouping for interactive pickers (`PROVIDER_GROUPS`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProviderGroup {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub members: &'static [&'static str],
}

/// A folded picker row (`group_providers`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PickerRow<'a> {
    Single {
        slug: &'a str,
    },
    Group {
        group_id: &'static str,
        label: &'static str,
        description: &'static str,
        members: Vec<&'static str>,
    },
}

/// Selected provider ids whose silent default comes from the cost-safe catalog label.
pub const SILENT_DEFAULT_PROVIDERS: &[&str] = &["nous", "openrouter"];
pub const PREFERRED_SILENT_DEFAULT_MODEL: &str = "z-ai/glm-5.3";

/// Catalog re-exposes many vendors' models.
pub const AGGREGATOR_PROVIDERS: &[&str] = &["nous", "openrouter", "ai-gateway", "kilocode"];

/// Providers whose live `/v1/models` lead in the picker (live entries first, curated appended).
pub const LIVE_FIRST_PICKER_PROVIDERS: &[&str] = &["opencode-zen", "opencode-go", "meta-ai"];

/// Providers where models.dev is authoritative for the picker list.
pub const MODELS_DEV_PREFERRED: &[&str] = &[
    "opencode-go",
    "opencode-zen",
    "kilocode",
    "fireworks",
    "mistral",
    "togetherai",
    "cohere",
    "perplexity",
    "groq",
    "nvidia",
    "huggingface",
    "zai",
    "gemini",
    "google",
    "xai",
    "xai-oauth",
];

/// Retired model ids still recognized for `/model` auto-detect (never shown in pickers).
pub const PROVIDER_RETIRED_ALIASES: &[(&str, &[&str])] =
    &[("deepseek", &["deepseek-chat", "deepseek-reasoner"])];

/// OpenCode relay slugs a live listing may still advertise after retirement.
pub const OPENCODE_FREE_EXCLUDED_MODELS: &[&str] = &[
    "ox-alpha-free",
    "deepseek-v4-flash-free",
    "x-preview-f-free",
];

/// OpenAI Priority Processing eligible prefixes (`service_tier="priority"`).
pub const OPENAI_FAST_MODE_PREFIXES: &[&str] = &["gpt-", "o1", "o3", "o4"];
/// Exact OpenAI Ultrafast model slugs (after vendor prefix / `-900k` stripping).
pub const OPENAI_ULTRAFAST_MODELS: &[&str] =
    &["gpt-6-astra", "gpt-6.1-sol", "gpt-6.2-astra", "gpt-6.2-sol"];
/// Azure Foundry model families that require the Responses API.
pub const AZURE_FOUNDRY_RESPONSES_PREFIXES: &[&str] = &["codex", "gpt-5", "o1", "o3", "o4"];

/// `_MODEL_SEARCH_ALIASES`: picker search text only; never changes the wire id.
pub const MODEL_SEARCH_ALIASES: &[(&str, &[&str])] = &[
    ("k3", &["kimi-k3", "kimi"]),
    ("x-preview-f-free", &["ox-alpha", "ox"]),
];

/// `normalize_provider`: lowercase + alias normalization to the canonical picker id.
pub fn normalize_provider(name: &str) -> String {
    let key = name.trim().to_ascii_lowercase();
    PROVIDER_ALIASES
        .iter()
        .find(|(alias, _)| *alias == key)
        .map_or(key, |(_, canonical)| (*canonical).to_owned())
}

/// Canonical provider rows in picker order.
pub fn canonical_providers() -> &'static [ProviderEntry] {
    CANONICAL_PROVIDERS
}

/// Canonical provider row by canonical slug (aliases are not resolved here, matching upstream).
pub fn canonical_provider(slug: &str) -> Option<&'static ProviderEntry> {
    let wanted = slug.trim().to_ascii_lowercase();
    CANONICAL_PROVIDERS
        .iter()
        .find(|entry| entry.slug == wanted)
}

/// Display label for a provider id or alias (`provider_label`).
pub fn provider_label(provider: &str) -> String {
    let original = provider.trim();
    let normalized = original.to_ascii_lowercase();
    if normalized == "auto" {
        return "Auto".to_owned();
    }
    let canonical = normalize_provider(&normalized);
    if canonical == "custom" {
        return "Custom endpoint".to_owned();
    }
    if let Some(entry) = canonical_provider(&canonical) {
        return entry.label.to_owned();
    }
    if let Some(row) = provider_data(&canonical)
        && let Some(display) = row.display_name
    {
        return display.to_owned();
    }
    if original.is_empty() {
        "OpenRouter".to_owned()
    } else {
        original.to_owned()
    }
}

/// Display group id for a provider slug (`provider_group_for_slug`).
pub fn provider_group_for_slug(slug: &str) -> &'static str {
    let wanted = slug.trim().to_ascii_lowercase();
    PROVIDER_GROUPS
        .iter()
        .find(|group| group.members.contains(&wanted.as_str()))
        .map_or("", |group| group.id)
}

/// Fold a flat ordered slug list into picker rows (`group_providers`).
pub fn group_providers<'a>(slugs: &[&'a str]) -> Vec<PickerRow<'a>> {
    let present: Vec<String> = slugs
        .iter()
        .map(|slug| slug.trim().to_ascii_lowercase())
        .collect();
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut emitted_groups = std::collections::HashSet::new();
    for (index, raw) in slugs.iter().enumerate() {
        let slug = present[index].as_str();
        if slug.is_empty() || !seen.insert(slug.to_owned()) {
            continue;
        }
        let Some(group) = PROVIDER_GROUPS
            .iter()
            .find(|group| group.id == provider_group_for_slug(slug))
        else {
            rows.push(PickerRow::Single { slug: raw.trim() });
            continue;
        };
        if !emitted_groups.insert(group.id) {
            continue;
        }
        let members: Vec<&'static str> = group
            .members
            .iter()
            .copied()
            .filter(|member| present.iter().any(|slug| slug == member))
            .collect();
        if members.len() <= 1 {
            let member = members.first().copied().unwrap_or(group.members[0]);
            rows.push(PickerRow::Single { slug: member });
        } else {
            rows.push(PickerRow::Group {
                group_id: group.id,
                label: group.label,
                description: group.description,
                members,
            });
        }
    }
    rows
}

fn catalog_row(provider: &str) -> Option<&'static [&'static str]> {
    PROVIDER_MODELS
        .iter()
        .find(|(name, _)| *name == provider)
        .map(|(_, models)| *models)
}

/// Curated ids for `provider`: its built-in row, else the profile's `static_models`
/// (`static_catalog`). Aliases resolve to the canonical provider.
pub fn static_catalog(provider: &str) -> &'static [&'static str] {
    let canonical = normalize_provider(provider);
    if let Some(row) = catalog_row(&canonical) {
        return row;
    }
    provider_data(&canonical).map_or(&[], |data| data.static_models)
}

/// Providers with a static catalog row: built-ins in table order, then profile `static_models`.
pub fn static_catalog_providers() -> Vec<&'static str> {
    let mut rows: Vec<&'static str> = PROVIDER_MODELS.iter().map(|(name, _)| *name).collect();
    for data in crate::provider_data::PROVIDER_DATA {
        if !data.static_models.is_empty() && !rows.contains(&data.name) {
            rows.push(data.name);
        }
    }
    rows
}

/// Profile `fallback_models`: the picker safety net when live fetching fails.
pub fn fallback_models(provider: &str) -> &'static [&'static str] {
    let canonical = normalize_provider(provider);
    provider_data(&canonical).map_or(&[], |data| data.fallback_models)
}

/// Cost-safe default model for a provider (`get_default_model_for_provider`), or `""`.
pub fn default_model_for_provider(provider: &str) -> String {
    let canonical = normalize_provider(provider);
    let models = static_catalog(&canonical);
    if SILENT_DEFAULT_PROVIDERS.contains(&canonical.as_str()) {
        let preferred = PREFERRED_SILENT_DEFAULT_MODEL;
        if !preferred.is_empty() && (models.contains(&preferred) || models.is_empty()) {
            return preferred.to_owned();
        }
    }
    if let Some(first) = models.first() {
        return (*first).to_owned();
    }
    provider_data(&canonical).map_or_else(String::new, |data| {
        if data.auth_type == "oauth_external" && !supports_model_listing(&canonical) {
            data.fallback_models
                .first()
                .copied()
                .unwrap_or("")
                .to_owned()
        } else {
            String::new()
        }
    })
}

fn strip_vendor_prefix(model_id: &str) -> &str {
    let trimmed = model_id.trim();
    trimmed.split_once('/').map_or(trimmed, |(_, rest)| rest)
}

/// Anthropic frontier tiers (Opus / Fable) are never chosen as a silent default.
pub fn is_anthropic_frontier_tier(model_id: &str) -> bool {
    let raw = strip_vendor_prefix(model_id);
    let base = raw.split(':').next().unwrap_or("").to_lowercase();
    base.starts_with("claude-") && (base.contains("opus-") || base.contains("fable-"))
}

/// Pick a cost-safe silent default from an available-models list (`pick_silent_default_model`).
pub fn pick_silent_default_model<S: AsRef<str>>(model_ids: &[S], provider: &str) -> String {
    if model_ids.is_empty() {
        return String::new();
    }
    let preferred = PREFERRED_SILENT_DEFAULT_MODEL;
    if model_ids.iter().any(|id| id.as_ref() == preferred) {
        return preferred.to_owned();
    }
    let _ = provider;
    if let Some(non_frontier) = model_ids
        .iter()
        .find(|id| !is_anthropic_frontier_tier(id.as_ref()))
    {
        return non_frontier.as_ref().to_owned();
    }
    model_ids[0].as_ref().to_owned()
}

/// `model_alias_canonical`: fold a bare wire alias onto its canonical public slug for dedup.
pub fn model_alias_canonical(model: &str) -> String {
    let key = model.trim().to_ascii_lowercase();
    MODEL_SEARCH_ALIASES
        .iter()
        .find(|(wire, aliases)| *wire == key && !aliases.is_empty())
        .map_or(key, |(_, aliases)| aliases[0].to_lowercase())
}

/// `model_search_text`: search haystack only; never changes the wire id.
pub fn model_search_text(model: &str) -> String {
    let mid = model.trim();
    if mid.is_empty() {
        return model.to_owned();
    }
    let key = mid.to_ascii_lowercase();
    MODEL_SEARCH_ALIASES
        .iter()
        .find(|(wire, _)| *wire == key)
        .map_or_else(
            || mid.to_owned(),
            |(_, aliases)| format!("{mid} {}", aliases.join(" ")),
        )
}

/// `_merge_unique`: primary verbatim, then secondary entries whose lowercase key is new.
fn merge_unique(primary: Vec<String>, secondary: &[String]) -> Vec<String> {
    let mut merged = primary;
    let mut seen: std::collections::HashSet<String> =
        merged.iter().map(|m| model_alias_canonical(m)).collect();
    for model in secondary {
        let key = model_alias_canonical(model);
        if seen.insert(key) {
            merged.push(model.clone());
        }
    }
    merged
}

/// `merge_profile_catalog`: combine a profile's live catalog with curated ids.
pub fn merge_profile_catalog(
    provider: &str,
    fallback: &[&str],
    live: Option<&[String]>,
) -> Option<Vec<String>> {
    let canonical = normalize_provider(provider);
    let rows = match live {
        None => {
            if fallback.is_empty() {
                return None;
            }
            Some(fallback.iter().map(|m| (*m).to_owned()).collect())
        }
        Some([]) => {
            if fallback.is_empty() {
                return None;
            }
            Some(fallback.iter().map(|m| (*m).to_owned()).collect())
        }
        Some(live) => {
            let static_ids = static_catalog(&canonical);
            let curated: Vec<String> = if !static_ids.is_empty() {
                static_ids.iter().map(|m| (*m).to_owned()).collect()
            } else {
                fallback.iter().map(|m| (*m).to_owned()).collect()
            };
            if curated.is_empty() {
                Some(live.to_vec())
            } else if LIVE_FIRST_PICKER_PROVIDERS.contains(&canonical.as_str()) {
                Some(merge_unique(live.to_vec(), &curated))
            } else {
                Some(merge_unique(curated, live))
            }
        }
    };
    rows.map(|rows| {
        if LIVE_FIRST_PICKER_PROVIDERS.contains(&canonical.as_str()) {
            rows.into_iter()
                .filter(|m| {
                    !OPENCODE_FREE_EXCLUDED_MODELS.contains(&m.to_ascii_lowercase().as_str())
                })
                .collect()
        } else {
            rows
        }
    })
}

/// `_merge_with_models_dev`: models.dev entries first, then curated-only extras.
pub fn merge_with_models_dev(curated: &[String], models_dev: &[String]) -> Vec<String> {
    if models_dev.is_empty() {
        return curated.to_vec();
    }
    merge_unique(merge_unique(Vec::new(), models_dev), curated)
}

fn generation_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[/_.-])(?:image(?:[/_.-]gen(?:eration)?)?|video(?:[/_.-]gen(?:eration)?)?|text[/_.-]to[/_.-](?:image|video)|stable-diffusion|sdxl|flux)(?:$|[/_.-])",
        )
        .expect("valid generation regex")
    })
}

/// Whether *model_id* names an image/video generation surface (`model_id_is_generation`).
pub fn model_id_is_generation(model_id: &str) -> bool {
    generation_id_regex().is_match(model_id.trim())
}

/// `is_known_non_chat_model`: name shape says the id is not a chat model.
pub fn is_known_non_chat_model(model_id: &str) -> bool {
    model_id_is_generation(model_id)
}

const GENERATION_TYPES: &[&str] = &[
    "image",
    "image_generation",
    "image-generation",
    "image-gen",
    "video",
    "video_generation",
    "video-generation",
    "video-gen",
];
const GENERATION_OUTPUTS: &[&str] = &["image", "video"];
const CHAT_OUTPUTS: &[&str] = &["text", "chat"];

fn tag_list_is_generation(value: Option<&serde_json::Value>) -> bool {
    value
        .and_then(serde_json::Value::as_array)
        .is_some_and(|tags| {
            tags.iter().any(|tag| {
                tag.as_str().is_some_and(|tag| {
                    GENERATION_TYPES.contains(&tag.trim().to_lowercase().as_str())
                })
            })
        })
}

/// `catalog_item_is_generation`: fail open unless the row's type or name proves it is generation.
pub fn catalog_item_is_generation(item: &serde_json::Value) -> bool {
    let Some(object) = item.as_object() else {
        return false;
    };
    if object
        .get("id")
        .and_then(serde_json::Value::as_str)
        .is_some_and(model_id_is_generation)
    {
        return true;
    }
    if let Some(capabilities) = object
        .get("capabilities")
        .and_then(serde_json::Value::as_object)
    {
        if capabilities
            .get("type")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|kind| GENERATION_TYPES.contains(&kind.trim().to_lowercase().as_str()))
        {
            return true;
        }
        if tag_list_is_generation(capabilities.get("tags")) {
            return true;
        }
    }
    if object
        .get("type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|kind| GENERATION_TYPES.contains(&kind.trim().to_lowercase().as_str()))
    {
        return true;
    }
    if tag_list_is_generation(object.get("tags")) {
        return true;
    }
    if let Some(architecture) = object
        .get("architecture")
        .and_then(serde_json::Value::as_object)
        && let Some(outputs) = architecture
            .get("output_modalities")
            .and_then(serde_json::Value::as_array)
    {
        let kinds: Vec<String> = outputs
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(|item| item.trim().to_lowercase())
            .filter(|item| !item.is_empty())
            .collect();
        let has_generation = kinds
            .iter()
            .any(|kind| GENERATION_OUTPUTS.contains(&kind.as_str()));
        let has_chat = kinds
            .iter()
            .any(|kind| CHAT_OUTPUTS.contains(&kind.as_str()));
        if has_generation && !has_chat {
            return true;
        }
    }
    if let Some(metadata) = object
        .get("metadata")
        .and_then(serde_json::Value::as_object)
        && tag_list_is_generation(metadata.get("tags"))
    {
        return true;
    }
    false
}

/// `chat_catalog_ids`: ids from a `/models` payload, minus generation rows.
pub fn chat_catalog_ids(items: &[serde_json::Value]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(serde_json::Value::as_str)?;
            if catalog_item_is_generation(item) {
                None
            } else {
                Some(id.to_owned())
            }
        })
        .collect()
}

/// `without_generation_models`: drop generation ids from a curated id list.
pub fn without_generation_models(models: &[String]) -> Vec<String> {
    models
        .iter()
        .filter(|model| !is_known_non_chat_model(model))
        .cloned()
        .collect()
}

/// `_is_openai_fast_model`: priority-processing eligible OpenAI flagship (Codex excluded).
pub fn is_openai_fast_model(model_id: &str) -> bool {
    let trimmed = model_id.trim().to_lowercase();
    let base = strip_vendor_prefix(&trimmed);
    let base = base.split(':').next().unwrap_or("");
    !base.is_empty()
        && !base.contains("codex")
        && OPENAI_FAST_MODE_PREFIXES
            .iter()
            .any(|prefix| base.starts_with(prefix))
}

/// `model_supports_ultrafast`: exact slug check after vendor prefix and `-900k` stripping.
pub fn model_supports_ultrafast(model_id: &str) -> bool {
    let stripped = crate::context_lengths::strip_codex_context_variant_suffix(model_id);
    let trimmed = stripped.trim().to_lowercase();
    let base = strip_vendor_prefix(&trimmed)
        .split(':')
        .next()
        .unwrap_or("")
        .to_owned();
    OPENAI_ULTRAFAST_MODELS.contains(&base.as_str())
}
