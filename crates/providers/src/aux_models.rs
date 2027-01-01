//! Default auxiliary model tables (`agent/auxiliary_client.py`).
//!
//! Resolution order upstream: (opt-in `prefer_fast_model`) live-catalog fast-family match →
//! `ProviderProfile.resolve_aux_model` (live Nous recommendation; not ported) → the profile's
//! `default_aux_model` → `_API_KEY_PROVIDER_AUX_MODELS_FALLBACK`. Also carries the vision-default
//! pins, providers without vision detection and the fast-tier family tables.

use crate::provider_data::resolve_provider_data;

/// Fallback for providers without `ProviderProfile.default_aux_model` (plus some pinned here).
pub const API_KEY_PROVIDER_AUX_MODELS_FALLBACK: &[(&str, &str)] = &[
    ("gemini", "gemini-3.6-flash"),
    ("zai", "glm-4.5-flash"),
    ("kimi-coding", "kimi-k2-turbo-preview"),
    ("stepfun", "step-3.5-flash"),
    ("kimi-coding-cn", "kimi-k2-turbo-preview"),
    ("gmi", "google/gemini-3.1-flash-lite-preview"),
    ("anthropic", "claude-haiku-4-5-20251001"),
    ("ai-gateway", "google/gemini-3-flash"),
    ("opencode-zen", "gemini-3-flash"),
    ("opencode-go", "glm-5"),
    ("kilocode", "google/gemini-3.6-flash"),
    ("ollama-cloud", "nemotron-3-nano:30b"),
    ("tencent-tokenhub", "hy4-preview"),
    ("tencent-tokenplan", "hy4-preview"),
];

/// Dedicated vision model pins for direct providers whose main chat model differs.
pub const PROVIDER_VISION_MODELS: &[(&str, &str)] =
    &[("xiaomi", "mimo-v2.5"), ("zai", "glm-5.3-flash")];

/// Providers whose vision auto path skips to the aggregator chain.
pub const PROVIDERS_WITHOUT_VISION: &[&str] = &["kimi-coding-cn"];

/// Tasks that may opt into `auxiliary.<task>.prefer_fast_model`.
pub const FAST_MODEL_TASKS: &[&str] = &["title_generation"];

/// Auxiliary fast-tier families, fastest first (matched as substrings against the catalog).
pub const FAST_MODEL_FAMILIES: &[&str] = &[
    "gpt-mini-latest",
    "gpt-nano-latest",
    "claude-haiku-latest",
    "gemini-flash-latest",
    "gpt-5.4-nano",
    "gpt-5.4-mini",
    "gpt-5-mini",
    "haiku-4.5",
    "gemini-3.6-flash",
    "flash-lite",
    "-nano",
    "-mini",
    "-flash",
    "haiku",
];

/// Disqualifiers for fast auxiliary models (reasoning, batch/free tiers, modality endpoints).
pub const FAST_MODEL_EXCLUDE: &[&str] = &[
    "thinking",
    "reason",
    "-r1",
    "minilm",
    ":batch",
    ":free",
    "o1-",
    "o3-",
    "o4-",
    "codex",
    "audio",
    "-vl",
    "embed",
    "-tts",
    "-transcribe",
    "-realtime",
    "-image",
    "-search-preview",
];

/// The profile/static default auxiliary model for `provider`, or `None` (= use main model).
pub fn default_aux_model(provider: &str) -> Option<&'static str> {
    let raw = provider.trim();
    let lower = raw.to_ascii_lowercase();
    if let Some(row) = resolve_provider_data(&lower)
        && let Some(model) = row.default_aux_model
    {
        return Some(model);
    }
    API_KEY_PROVIDER_AUX_MODELS_FALLBACK
        .iter()
        .find(|(name, _)| *name == lower)
        .map(|(_, model)| *model)
}

/// Whether `task` is eligible for the `prefer_fast_model` ladder when its config opts in.
pub fn is_fast_model_task(task: &str) -> bool {
    FAST_MODEL_TASKS.contains(&task.trim())
}

fn recency_key(model_id: &str) -> Vec<(bool, f64, String)> {
    let lower = model_id.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut rest = lower.as_str();
    while !rest.is_empty() {
        let mut next_number = None;
        for (index, ch) in rest.char_indices() {
            if ch.is_ascii_digit() {
                next_number = Some(index);
                break;
            }
        }
        let Some(start) = next_number else {
            out.push((false, 0.0, rest.to_owned()));
            break;
        };
        if start > 0 {
            out.push((false, 0.0, rest[..start].to_owned()));
        }
        let digits = &rest[start..];
        let mut end = 0;
        let bytes = digits.as_bytes();
        let mut seen_dot = false;
        while end < bytes.len() {
            let byte = bytes[end];
            if byte.is_ascii_digit() {
                end += 1;
            } else if byte == b'.'
                && !seen_dot
                && end + 1 < bytes.len()
                && bytes[end + 1].is_ascii_digit()
            {
                seen_dot = true;
                end += 1;
            } else {
                break;
            }
        }
        let number = digits[..end].parse::<f64>().unwrap_or(0.0);
        out.push((true, number, String::new()));
        rest = &digits[end..];
    }
    out
}

fn recency_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let left_key = recency_key(left);
    let right_key = recency_key(right);
    for (l, r) in left_key.iter().zip(right_key.iter()) {
        let ord = match (l, r) {
            ((true, lf, _), (true, rf, _)) => lf.partial_cmp(rf).unwrap_or(Ordering::Equal),
            ((false, _, ls), (false, _, rs)) => ls.cmp(rs),
            ((true, _, _), (false, _, _)) => Ordering::Greater,
            ((false, _, _), (true, _, _)) => Ordering::Less,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    left_key.len().cmp(&right_key.len())
}

/// `_fast_model_from_catalog`: newest fast-tier family match from the given live catalog.
pub fn fast_model_from_catalog(models: &[String]) -> Option<String> {
    let mut ids: Vec<&String> = models.iter().collect();
    ids.sort_by(|left, right| recency_cmp(right, left));
    for family in FAST_MODEL_FAMILIES {
        for model_id in &ids {
            let lowered = model_id.to_ascii_lowercase();
            if lowered.contains(family)
                && !FAST_MODEL_EXCLUDE
                    .iter()
                    .any(|exclude| lowered.contains(exclude))
            {
                return Some((*model_id).clone());
            }
        }
    }
    None
}

/// Auxiliary model ladder (`_get_aux_model_for_provider`), optionally fed a cached live catalog for
/// the `prefer_fast` rung. `None` when the main model should be kept (`""` upstream).
pub fn aux_model_for_provider(
    provider: &str,
    live_catalog: Option<&[String]>,
    prefer_fast: bool,
) -> Option<String> {
    aux_model_for_provider_with_policy(provider, live_catalog, prefer_fast, None)
}

/// [`aux_model_for_provider`] with an optional Nous org-policy allowlist. Mirrors upstream: the
/// live-catalog fast rung is narrowed before matching, and a static/default pick the org may not
/// reach is dropped so the caller keeps the main model.
pub fn aux_model_for_provider_with_policy(
    provider: &str,
    live_catalog: Option<&[String]>,
    prefer_fast: bool,
    nous_allowed: Option<&std::collections::BTreeSet<String>>,
) -> Option<String> {
    let raw = provider.trim();
    let lower = raw.to_ascii_lowercase();
    let is_nous = crate::catalog::normalize_provider(raw) == "nous";
    let allowed = if is_nous { nous_allowed } else { None };
    let filtered_catalog: Option<Vec<String>> = match (live_catalog, allowed) {
        (Some(models), Some(allowed)) => Some(crate::live_pricing::restrict_to_nous_policy(
            models,
            Some(allowed),
            false,
        )),
        (Some(models), None) => Some(models.to_vec()),
        (None, _) => None,
    };
    let picked = if prefer_fast
        && let Some(models) = filtered_catalog.as_deref()
        && let Some(picked) = fast_model_from_catalog(models)
        && !picked.is_empty()
    {
        Some(picked)
    } else if let Some(rows) = resolve_provider_data(&lower)
        && let Some(picked) = rows.default_aux_model
        && !picked.is_empty()
    {
        Some(picked.to_owned())
    } else {
        let fallback = API_KEY_PROVIDER_AUX_MODELS_FALLBACK
            .iter()
            .find(|(name, _)| *name == lower || *name == raw)
            .map(|(_, model)| (*model).to_owned())
            .unwrap_or_default();
        (!fallback.is_empty()).then_some(fallback)
    };
    let picked = picked?;
    if allowed.is_some()
        && crate::live_pricing::restrict_to_nous_policy(
            std::slice::from_ref(&picked),
            allowed,
            false,
        )
        .is_empty()
    {
        return None;
    }
    Some(picked)
}

/// Static vision default for a provider (`_resolve_provider_vision_default` static table).
pub fn provider_vision_default(provider: &str) -> Option<&'static str> {
    let normalized = crate::catalog::normalize_provider(provider);
    PROVIDER_VISION_MODELS
        .iter()
        .find(|(name, _)| *name == normalized)
        .map(|(_, model)| *model)
}

/// Whether provider is excluded from main vision auto-detection.
pub fn provider_without_vision(provider: &str) -> bool {
    let normalized = crate::catalog::normalize_provider(provider);
    PROVIDERS_WITHOUT_VISION.contains(&normalized.as_str())
}
