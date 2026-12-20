//! Per-provider model-name normalization tables (`hermes_cli/model_normalize.py`).

use crate::catalog::{normalize_provider, static_catalog};

/// First hyphen-delimited token of a bare model name → vendor slug used by aggregators.
pub const VENDOR_PREFIXES: &[(&str, &str)] = &[
    ("claude", "anthropic"),
    ("gpt", "openai"),
    ("o1", "openai"),
    ("o3", "openai"),
    ("o4", "openai"),
    ("gemini", "google"),
    ("gemma", "google"),
    ("deepseek", "deepseek"),
    ("glm", "z-ai"),
    ("kimi", "moonshotai"),
    ("minimax", "minimax"),
    ("grok", "x-ai"),
    ("qwen", "qwen"),
    ("mimo", "xiaomi"),
    ("trinity", "arcee-ai"),
    ("nemotron", "nvidia"),
    ("llama", "meta-llama"),
    ("step", "stepfun"),
];

pub const AGGREGATOR_PROVIDERS: &[&str] = &["openrouter", "nous", "ai-gateway", "kilocode"];
pub const DOT_TO_HYPHEN_PROVIDERS: &[&str] = &["anthropic"];
pub const STRIP_VENDOR_ONLY_PROVIDERS: &[&str] = &["openai-codex"];
pub const AUTHORITATIVE_NATIVE_PROVIDERS: &[&str] = &["huggingface"];
pub const MATCHING_PREFIX_STRIP_PROVIDERS: &[&str] = &[
    "zai",
    "kimi-coding",
    "kimi-coding-cn",
    "minimax",
    "minimax-oauth",
    "minimax-cn",
    "alibaba",
    "qwen-oauth",
    "xiaomi",
    "arcee",
    "ollama-cloud",
    "nebius-token-factory",
    "custom",
    "gemini",
    "xai",
];
pub const CATALOGUE_PREFIX_REPAIR_PROVIDERS: &[&str] = &["nvidia"];
pub const LOWERCASE_MODEL_PROVIDERS: &[&str] = &["xiaomi"];
pub const DEEPSEEK_RETIRED_ALIASES: &[(&str, &str)] = &[
    ("deepseek-chat", "deepseek-flash"),
    ("deepseek-reasoner", "deepseek-flash"),
];

fn strip_vendor_prefix(model_name: &str) -> &str {
    model_name
        .split_once('/')
        .map_or(model_name, |(_, rest)| rest)
}

fn dots_to_hyphens(model_name: &str) -> String {
    model_name.replace('.', "-")
}

/// `detect_vendor`: vendor slug from a bare model name (existing prefix, first token, or start).
pub fn detect_vendor(model_name: &str) -> Option<String> {
    let name = model_name.trim();
    if name.is_empty() {
        return None;
    }
    if let Some((vendor, _)) = name.split_once('/') {
        let vendor = vendor.trim().to_ascii_lowercase();
        return (!vendor.is_empty()).then_some(vendor);
    }
    let name_lower = name.to_ascii_lowercase();
    let first_token = name_lower.split('-').next().unwrap_or("");
    if let Some((_, vendor)) = VENDOR_PREFIXES
        .iter()
        .find(|(prefix, _)| *prefix == first_token)
    {
        return Some((*vendor).to_owned());
    }
    VENDOR_PREFIXES
        .iter()
        .find(|(prefix, _)| name_lower.starts_with(prefix))
        .map(|(_, vendor)| (*vendor).to_owned())
}

fn strip_matching_provider_prefix(model_name: &str, target_provider: &str) -> String {
    let slash = model_name.find('/');
    let colon = model_name.find(':');
    let cut = match (slash, colon) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let Some(cut) = cut else {
        return model_name.to_owned();
    };
    let prefix = &model_name[..cut];
    let remainder = &model_name[cut + 1..];
    if prefix.trim().is_empty() || remainder.trim().is_empty() {
        return model_name.to_owned();
    }
    let normalized_target = normalize_provider(target_provider);
    if normalized_target == "custom" {
        return if prefix.trim().eq_ignore_ascii_case("custom") {
            remainder.trim().to_owned()
        } else {
            model_name.to_owned()
        };
    }
    let normalized_prefix = normalize_provider(prefix);
    if normalized_prefix == normalized_target {
        remainder.trim().to_owned()
    } else {
        model_name.to_owned()
    }
}

fn normalize_for_deepseek(model_name: &str) -> String {
    let bare = strip_vendor_prefix(model_name).to_ascii_lowercase();
    DEEPSEEK_RETIRED_ALIASES
        .iter()
        .find(|(from, _)| *from == bare)
        .map_or(bare, |(_, to)| (*to).to_owned())
}

/// `normalize_model_for_provider`: translate model input into what the target API expects.
pub fn normalize_model_for_provider(model_input: &str, target_provider: &str) -> String {
    let name = model_input.trim();
    if name.is_empty() {
        return String::new();
    }
    let provider = normalize_provider(target_provider);
    if AGGREGATOR_PROVIDERS.contains(&provider.as_str()) {
        if name.contains('/') {
            return name.to_owned();
        }
        return detect_vendor(name)
            .map_or_else(|| name.to_owned(), |vendor| format!("{vendor}/{name}"));
    }
    if let Some(family) = crate::capabilities::opencode_family(&provider) {
        let mut out = if let Some((_, rest)) = name.split_once('/') {
            let rest = rest.trim();
            if rest.is_empty() {
                name.to_owned()
            } else {
                rest.to_owned()
            }
        } else {
            name.to_owned()
        };
        if family == "opencode-zen" && out.to_ascii_lowercase().starts_with("claude-") {
            out = dots_to_hyphens(&out);
        }
        return out;
    }
    if DOT_TO_HYPHEN_PROVIDERS.contains(&provider.as_str()) {
        let bare = strip_matching_provider_prefix(name, &provider);
        return if bare.contains('/') {
            bare
        } else {
            dots_to_hyphens(&bare)
        };
    }
    if STRIP_VENDOR_ONLY_PROVIDERS.contains(&provider.as_str()) {
        let stripped = strip_matching_provider_prefix(name, &provider);
        if stripped == name
            && let Some(tail) = name
                .strip_prefix("openai/")
                .or_else(|| name.strip_prefix("openai:"))
        {
            return tail.to_owned();
        }
        return stripped;
    }
    if provider == "deepseek" {
        let bare = strip_matching_provider_prefix(name, &provider);
        return if bare.contains('/') {
            bare
        } else {
            normalize_for_deepseek(&bare)
        };
    }
    if MATCHING_PREFIX_STRIP_PROVIDERS.contains(&provider.as_str()) {
        let result = strip_matching_provider_prefix(name, &provider);
        return if LOWERCASE_MODEL_PROVIDERS.contains(&provider.as_str()) {
            result.to_ascii_lowercase()
        } else {
            result
        };
    }
    if CATALOGUE_PREFIX_REPAIR_PROVIDERS.contains(&provider.as_str()) {
        if !name.contains('/') {
            let needle = name.trim().to_ascii_lowercase();
            let matches: Vec<&str> = static_catalog(&provider)
                .iter()
                .copied()
                .filter(|entry| {
                    entry
                        .split_once('/')
                        .is_some_and(|(_, tail)| tail.trim().to_ascii_lowercase() == needle)
                })
                .collect();
            if matches.len() == 1 {
                return matches[0].to_owned();
            }
        }
        return name.to_owned();
    }
    if AUTHORITATIVE_NATIVE_PROVIDERS.contains(&provider.as_str()) {
        return name.to_owned();
    }
    name.to_owned()
}
