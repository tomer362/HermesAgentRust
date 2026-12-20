//! Static context-length tables and offline lookup (`agent/model_metadata.py`,
//! `agent/bedrock_adapter.py`).
//!
//! Network probes, persistent cache and provider live catalogs are not ported; this module carries
//! the deterministic tables and matching rules used when those sources miss: the family-pattern
//! table with normalized version separators and Solar id-boundary rules, endpoint-scoped bounds,
//! Codex OAuth fallback caps and `-900k` variants, and the Bedrock static table. Live probing /
//! disk caching / provider catalog lookups remain noted gaps.

use std::sync::OnceLock;

use regex::Regex;

pub const CONTEXT_PROBE_TIERS: &[u64] = &[256_000, 128_000, 64_000, 32_000, 16_000, 8_000];
pub const DEFAULT_FALLBACK_CONTEXT: u64 = 256_000;
pub const MINIMUM_CONTEXT_LENGTH: u64 = 64_000;

/// Family-pattern fallbacks, longest-key-first substring matches.
pub const DEFAULT_CONTEXT_LENGTHS: &[(&str, u64)] = &[
    ("claude-fable-5", 1_000_000),
    ("claude-fable", 1_000_000),
    ("claude-mythos", 1_000_000),
    ("claude-opus-5", 1_000_000),
    ("claude-sonnet-5", 1_000_000),
    ("claude-haiku-5", 1_000_000),
    ("claude-opus-4-8", 1_000_000),
    ("claude-opus-4.8", 1_000_000),
    ("claude-opus-4-7", 1_000_000),
    ("claude-opus-4.7", 1_000_000),
    ("claude-opus-4-6", 1_000_000),
    ("claude-sonnet-4-6", 1_000_000),
    ("claude-opus-4.6", 1_000_000),
    ("claude-sonnet-4.6", 1_000_000),
    ("claude", 200_000),
    ("gpt-6.2-astra", 1_050_000),
    ("gpt-6.2-sol", 1_050_000),
    ("gpt-6-astra", 1_050_000),
    ("gpt-6.1-sol", 1_050_000),
    ("gpt-6.1-terra", 1_050_000),
    ("gpt-6-sol", 1_050_000),
    ("gpt-6-luna", 1_050_000),
    ("gpt-5.6", 1_050_000),
    ("gpt-5.6-luna", 1_050_000),
    ("gpt-5.6-terra", 1_050_000),
    ("gpt-5.6-sol", 1_050_000),
    ("gpt-5.5", 1_050_000),
    ("gpt-5.4-nano", 400_000),
    ("gpt-5.4-mini", 400_000),
    ("gpt-5.4", 1_050_000),
    ("gpt-5.3-codex-spark", 128_000),
    ("gpt-5.1-chat", 128_000),
    ("gpt-5", 400_000),
    ("gpt-4.1", 1_047_576),
    ("gpt-4", 128_000),
    ("gemini", 1_048_576),
    ("gemma-4", 256_000),
    ("gemma4", 256_000),
    ("gemma-4-31b", 256_000),
    ("gemma-3", 131_072),
    ("gemma", 8_192),
    ("deepseek-v4-pro", 1_000_000),
    ("deepseek-v4.1-flash", 1_000_000),
    ("deepseek-v4-flash", 1_000_000),
    ("deepseek-chat", 1_000_000),
    ("deepseek-reasoner", 1_000_000),
    ("deepseek-flash", 1_000_000),
    ("deepseek", 128_000),
    ("llama", 131_072),
    ("muse-spark-1.3", 1_048_576),
    ("muse-spark", 1_048_576),
    ("inkling", 1_048_576),
    ("qwen3.8-max", 1_000_000),
    ("qwen3.8-flash", 1_000_000),
    ("qwen3.6-plus", 1_048_576),
    ("qwen3.7-plus", 1_048_576),
    ("qwen3-coder-plus", 1_000_000),
    ("qwen3-coder", 262_144),
    ("qwen3-max", 262_144),
    ("qwen", 131_072),
    ("minimax-m3", 1_000_000),
    ("minimax", 204_800),
    ("glm-5.3", 1_048_576),
    ("glm-5.3-flash", 1_048_576),
    ("glm-5.3:batch", 1_048_576),
    ("glm-5.3:us", 1_048_576),
    ("glm-5.3-flash:batch", 1_048_576),
    ("glm-5.3-flash:us", 1_048_576),
    ("glm-5.3-flashx", 1_048_576),
    ("glm-5.2", 1_048_576),
    ("glm-5.2:free", 256_000),
    ("glm-5.1", 204_800),
    ("glm-5-turbo", 202_752),
    ("glm-5v-turbo", 202_752),
    ("glm-5", 204_800),
    ("glm-4.7-flash", 202_752),
    ("glm-4.7", 204_800),
    ("glm-4.6v", 131_072),
    ("glm-4.6", 204_800),
    ("glm", 202_752),
    ("grok-composer", 200_000),
    ("grok-build-latest", 500_000),
    ("grok-build", 256_000),
    ("grok-code-fast", 256_000),
    ("grok-2-vision", 8_192),
    ("grok-4-fast", 2_000_000),
    ("grok-4.20", 1_000_000),
    ("grok-4.7", 500_000),
    ("grok-4.6", 500_000),
    ("grok-4.5", 500_000),
    ("grok-4.3", 1_000_000),
    ("grok-4", 256_000),
    ("grok-3", 131_072),
    ("grok-2", 131_072),
    ("grok", 131_072),
    ("kimi-k3", 1_048_576),
    ("kimi", 262_144),
    ("solar-open2", 262_144),
    ("solar-pro3", 131_072),
    ("solar-pro2", 65_536),
    ("solar-mini", 32_768),
    ("solar-", 524_288),
    ("hy4-preview", 1_048_576),
    ("hy3-preview", 262_144),
    ("hy3", 262_144),
    ("ergo-1", 1_048_576),
    ("x-preview-f", 1_048_576),
    ("ox-alpha", 1_048_576),
    ("union-alpha", 262_144),
    ("nemotron-3.5-lightning", 1_000_000),
    ("nemotron-3.5-super-vl", 1_000_000),
    ("nemotron", 131_072),
    ("laguna-s-2.1", 262_144),
    ("laguna-xs-2.1", 262_144),
    ("trinity", 262_144),
    ("elephant", 262_144),
    ("Qwen/Qwen3.5-397B-A17B", 131_072),
    ("Qwen/Qwen3.5-35B-A3B", 131_072),
    ("deepseek-ai/DeepSeek-V3.2", 65_536),
    ("moonshotai/Kimi-K2.5", 262_144),
    ("moonshotai/Kimi-K2.6", 262_144),
    ("moonshotai/Kimi-K2-Thinking", 262_144),
    ("MiniMaxAI/MiniMax-M2.5", 204_800),
    ("XiaomiMiMo/MiMo-V2-Flash", 262_144),
    ("mimo-v2.6-pro-ultraspeed", 1_048_576),
    ("mimo-v2.6-pro", 1_048_576),
    ("mimo-v2.6-flash", 1_048_576),
    ("mimo-v2-pro", 1_048_576),
    ("mimo-v2.5-pro", 1_048_576),
    ("mimo-v2.5", 1_048_576),
    ("mimo-v2-omni", 262_144),
    ("mimo-v2-flash", 262_144),
    ("zai-org/GLM-5", 202_752),
];

/// Codex OAuth enforced context windows (fallback when live probe fails).
pub const CODEX_OAUTH_CONTEXT_FALLBACK: &[(&str, u64)] = &[
    ("gpt-6.2-astra", 272_000),
    ("gpt-6.2-sol", 500_000),
    ("gpt-6-astra", 272_000),
    ("gpt-6.1-sol", 272_000),
    ("gpt-6-sol", 272_000),
    ("gpt-6-luna", 272_000),
    ("gpt-5.1-codex-max", 272_000),
    ("gpt-5.1-codex-mini", 272_000),
    ("gpt-5.3-codex", 272_000),
    ("gpt-5.3-codex-spark", 128_000),
    ("gpt-5.2-codex", 272_000),
    ("gpt-5.4-mini", 272_000),
    ("gpt-5.6-sol", 272_000),
    ("gpt-5.6-terra", 272_000),
    ("gpt-5.6-luna", 272_000),
    ("gpt-daybreak-blue-latest", 272_000),
    ("gpt-5.5", 272_000),
    ("gpt-5.4", 272_000),
    ("gpt-5.2", 272_000),
    ("gpt-5", 272_000),
];

pub const CODEX_OAUTH_VERIFIED_ABOVE_ADVERTISED_PREFIXES: &[(&str, u64)] = &[
    ("gpt-5.6", 900_000),
    ("gpt-6-sol", 900_000),
    ("gpt-6-luna", 900_000),
];
pub const CODEX_OAUTH_VERIFIED_ABOVE_ADVERTISED_EXACT: &[(&str, u64)] = &[
    ("gpt-5.4", 900_000),
    ("gpt-daybreak-blue-latest", 900_000),
    ("gpt-6-astra", 900_000),
    ("gpt-6.1-sol", 900_000),
];
pub const CODEX_OAUTH_STALE_ADVERTISED_CTX: u64 = 272_000;
pub const CODEX_CONTEXT_VARIANT_SUFFIX: &str = "-900k";
pub const CODEX_900K_SNAPSHOT_BASES: &[&str] = &[
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-6-sol",
    "gpt-6-luna",
];
pub const CODEX_900K_ELIGIBLE_BASES: &[&str] = &[
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-5.4",
    "gpt-daybreak-blue-latest",
    "gpt-6-astra",
    "gpt-6.1-sol",
];

/// Endpoint-scoped context bounds `(host, canonical paths, model ids, context)`.
pub const ENDPOINT_SCOPED_CONTEXT: &[(&str, &[&str], &[&str], u64)] = &[
    (
        "api.kimi.com",
        &["/coding", "/coding/v1"],
        &["k3", "kimi-k3", "kimi-k3-cot"],
        1_048_576,
    ),
    (
        "integrate.api.nvidia.com",
        &["/v1"],
        &["deepseek-ai/deepseek-v4-pro"],
        262_144,
    ),
];

/// Bedrock static context table (longest substring match).
pub const BEDROCK_CONTEXT_LENGTHS: &[(&str, u64)] = &[
    ("xai.grok-4.6", 500_000),
    ("anthropic.claude-fable-5", 1_000_000),
    ("anthropic.claude-fable", 1_000_000),
    ("anthropic.claude-sonnet-5", 1_000_000),
    ("anthropic.claude-opus-5", 1_000_000),
    ("anthropic.claude-opus-4-8", 1_000_000),
    ("anthropic.claude-opus-4-7", 1_000_000),
    ("anthropic.claude-mythos", 1_000_000),
    ("anthropic.claude-opus-4-6", 1_000_000),
    ("anthropic.claude-sonnet-4-6", 1_000_000),
    ("anthropic.claude-sonnet-4-5", 200_000),
    ("anthropic.claude-haiku-4-5", 200_000),
    ("anthropic.claude-opus-4", 200_000),
    ("anthropic.claude-sonnet-4", 200_000),
    ("anthropic.claude-3-5-sonnet", 200_000),
    ("anthropic.claude-3-5-haiku", 200_000),
    ("anthropic.claude-3-opus", 200_000),
    ("anthropic.claude-3-sonnet", 200_000),
    ("anthropic.claude-3-haiku", 200_000),
    ("amazon.nova-pro", 300_000),
    ("amazon.nova-lite", 300_000),
    ("amazon.nova-micro", 128_000),
    ("meta.llama4-maverick", 128_000),
    ("meta.llama4-scout", 128_000),
    ("meta.llama3-3-70b-instruct", 128_000),
    ("mistral.mistral-large", 128_000),
    ("deepseek.v3", 128_000),
    ("amazon.nova-2-lite", 1_000_000),
    ("ai21.jamba-1-5", 256_000),
    ("google.gemma-4-26b", 256_000),
    ("google.gemma-4-31b", 256_000),
    ("minimax.minimax-m2.1", 196_000),
    ("minimax.minimax-m2.5", 196_000),
    ("mistral.devstral-2", 256_000),
    ("mistral.mistral-large-3", 256_000),
    ("moonshotai.kimi-k2.5", 256_000),
    ("moonshot.kimi-k2-thinking", 256_000),
    ("moonshotai.kimi-k2-thinking", 256_000),
    ("moonshotai.kimi-k3", 1_000_000),
    ("qwen.qwen3-coder", 256_000),
    ("zai.glm-4.7", 203_000),
    ("zai.glm-5", 200_000),
    ("zai.glm-5.3", 1_000_000),
    ("openai.gpt-6.1-sol", 1_000_000),
    ("openai.gpt-6-astra", 1_050_000),
    ("openai.gpt-6.1-terra", 1_050_000),
    ("openai.gpt-6-sol", 1_050_000),
    ("openai.gpt-6-luna", 1_050_000),
    ("openai.gpt-5.5", 1_050_000),
    ("openai.gpt-5.6-sol", 1_050_000),
    ("openai.gpt-5.6-terra", 1_050_000),
    ("openai.gpt-5.6-luna", 1_050_000),
    ("openai.gpt-5.4", 1_050_000),
];

pub const BEDROCK_DEFAULT_CONTEXT_LENGTH: u64 = 128_000;
pub const BEDROCK_PROBE_TIERS: &[u64] = &[1_300_000, 2_200_000];

pub const OPENROUTER_VARIANT_SUFFIXES: &[&str] = &["nitro", "floor", "exacto", "online"];
const OLLAMA_TAG_RE: &str =
    r"^(?:\d+\.?\d*b|latest|stable|q\d|fp?\d|instruct|chat|coder|vision|text)";

/// `_normalize_model_version`: dots → dashes.
pub fn normalize_model_version(model: &str) -> String {
    model.replace('.', "-")
}

fn boundary_matched(key: &str) -> bool {
    key.starts_with("solar-")
}

fn hyphenated_generation_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"((?:solar-)[a-z]+)-(\d{1,2})([-:.@]|$)").expect("valid solar regex")
    })
}

/// `_catalog_key_matches`: substring with version-separator normalization and Solar boundary rules.
pub fn catalog_key_matches(key: &str, model_lower: &str) -> bool {
    if boundary_matched(key) {
        let normalized = hyphenated_generation_regex()
            .replace_all(model_lower, "${1}${2}${3}")
            .into_owned();
        if key.ends_with('-') {
            let bare = normalized.rsplit('/').next().unwrap_or("");
            return bare.strip_prefix(key).is_some_and(|rest| {
                rest.chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_lowercase())
            });
        }
        let mut start = 0;
        while let Some(found) = normalized[start..].find(key) {
            let after = start + found + key.len();
            let next = normalized[after..].chars().next();
            if matches!(next, None | Some('-' | ':' | '.' | '@')) {
                return true;
            }
            start = after;
            if start >= normalized.len() {
                break;
            }
        }
        return false;
    }
    model_lower.contains(key)
        || normalize_model_version(model_lower).contains(&normalize_model_version(key))
}

/// `_longest_key_match`: longest matching key first; table order breaks ties.
pub fn longest_key_match<'a>(
    table: &'a [(&'a str, u64)],
    model_lower: &str,
) -> Option<(&'a str, u64)> {
    let mut indices: Vec<usize> = (0..table.len()).collect();
    indices.sort_by(|a, b| table[*b].0.len().cmp(&table[*a].0.len()));
    for index in indices {
        let (key, value) = table[index];
        if catalog_key_matches(key, model_lower) {
            return Some((key, value));
        }
    }
    None
}

/// `openrouter_variant_base`: strip recognized routing variant suffix (`:nitro` etc).
pub fn openrouter_variant_base(model_id: &str) -> Option<&str> {
    let (base, suffix) = model_id.rsplit_once(':')?;
    if base.is_empty() {
        return None;
    }
    if OPENROUTER_VARIANT_SUFFIXES.contains(&suffix.to_ascii_lowercase().as_str()) {
        Some(base)
    } else {
        None
    }
}

/// `_strip_provider_prefix`: `"local:m"` → `"m"`; Ollama `model:tag` ids stay intact.
pub fn strip_provider_prefix(model: &str) -> String {
    if !model.contains(':') || model.starts_with("http") {
        return model.to_owned();
    }
    let Some((prefix, suffix)) = model.split_once(':') else {
        return model.to_owned();
    };
    let lower = prefix.trim().to_ascii_lowercase();
    let known = crate::registry::route_profile(&lower).is_some()
        || crate::provider_data::resolve_provider_data(&lower).is_some()
        || crate::catalog::PROVIDER_ALIASES
            .iter()
            .any(|(alias, _)| *alias == lower);
    let tag = Regex::new(OLLAMA_TAG_RE)
        .map(|re| re.is_match(suffix.trim()))
        .unwrap_or(false);
    if known && !tag {
        suffix.to_owned()
    } else {
        model.to_owned()
    }
}

/// `_strip_openrouter_routing_variant`: lookup-only rewrite for OpenRouter routing suffixes.
pub fn strip_openrouter_routing_variant(model: &str, base_url: &str, provider: &str) -> String {
    if model.is_empty() {
        return model.to_owned();
    }
    let is_openrouter = provider.trim().eq_ignore_ascii_case("openrouter")
        || reqwest::Url::parse(base_url.trim())
            .ok()
            .and_then(|url| {
                url.host_str()
                    .map(|host| host.eq_ignore_ascii_case("openrouter.ai"))
            })
            .unwrap_or(false);
    if !is_openrouter {
        return model.to_owned();
    }
    openrouter_variant_base(model).map_or_else(|| model.to_owned(), str::to_owned)
}

fn normalize_base_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    }
}

/// `_endpoint_scoped_context_length`: canonical HTTPS host+path+model bound.
pub fn endpoint_scoped_context_length(model: &str, base_url: &str) -> Option<u64> {
    let normalized = normalize_base_url(base_url);
    let url = reqwest::Url::parse(&normalized).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    if url.port().is_some_and(|port| port != 443) {
        return None;
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let path = url.path().trim_end_matches('/').to_owned();
    let model_key = model.trim().to_ascii_lowercase();
    ENDPOINT_SCOPED_CONTEXT
        .iter()
        .find_map(|(scoped_host, paths, models, ctx)| {
            (*scoped_host == host
                && paths.contains(&path.as_str())
                && models.contains(&model_key.as_str()))
            .then_some(*ctx)
        })
}

/// `_bare_codex_slug`: lowercase without `vendor/`.
pub fn bare_codex_slug(model: &str) -> String {
    model
        .trim()
        .to_ascii_lowercase()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_owned()
}

fn snapshot_date_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}$").expect("valid date regex"))
}

/// `is_codex_900k_base`: optional `-900k` picker variant eligibility.
pub fn is_codex_900k_base(model: &str) -> bool {
    let slug = bare_codex_slug(model);
    if slug.is_empty() || slug.ends_with(CODEX_CONTEXT_VARIANT_SUFFIX) {
        return false;
    }
    if CODEX_900K_ELIGIBLE_BASES.contains(&slug.as_str()) {
        return true;
    }
    CODEX_900K_SNAPSHOT_BASES.iter().any(|base| {
        slug.strip_prefix(base)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|date| snapshot_date_regex().is_match(date))
    })
}

/// `_codex_variant_base`: lowercased eligible base of a valid `-900k` variant.
pub fn codex_variant_base(model: &str) -> Option<String> {
    let slug = bare_codex_slug(model);
    let base = slug.strip_suffix(CODEX_CONTEXT_VARIANT_SUFFIX)?;
    is_codex_900k_base(base).then(|| base.to_owned())
}

/// `is_codex_context_variant`: suffix on an eligible base.
pub fn is_codex_context_variant(model: &str) -> bool {
    codex_variant_base(model).is_some()
}

/// `has_codex_context_variant`: picker-side alias of [`is_codex_900k_base`].
pub fn has_codex_context_variant(model_bare: &str) -> bool {
    is_codex_900k_base(model_bare)
}

/// `strip_codex_context_variant_suffix`: wire-safe slug with a valid `-900k` suffix removed.
pub fn strip_codex_context_variant_suffix(model: &str) -> String {
    let raw = model.trim();
    if codex_variant_base(raw).is_none() {
        return raw.to_owned();
    }
    raw.strip_suffix(CODEX_CONTEXT_VARIANT_SUFFIX)
        .unwrap_or(raw)
        .to_owned()
}

/// `_verified_codex_ctx_for_slug`: live-verified cap for a valid `-900k` variant only.
pub fn verified_codex_ctx_for_slug(model: &str) -> Option<u64> {
    let base = codex_variant_base(model)?;
    if let Some((_, ctx)) = CODEX_OAUTH_VERIFIED_ABOVE_ADVERTISED_EXACT
        .iter()
        .find(|(slug, _)| *slug == base)
    {
        return Some(*ctx);
    }
    CODEX_OAUTH_VERIFIED_ABOVE_ADVERTISED_PREFIXES
        .iter()
        .find(|(prefix, _)| {
            base == *prefix
                || base.starts_with(&format!("{prefix}-"))
                || base.starts_with(&format!("{prefix}."))
        })
        .map(|(_, ctx)| *ctx)
}

fn apply_codex_verified_bump(model_bare: &str, ctx: u64, catalog_max: Option<u64>) -> u64 {
    if let Some(bumped) = verified_codex_ctx_for_slug(model_bare)
        && ctx == CODEX_OAUTH_STALE_ADVERTISED_CTX
    {
        return catalog_max.map_or(bumped, |cap| bumped.min(cap));
    }
    ctx
}

/// `_resolve_codex_oauth_context_length_with_source` fallback table (no live probe).
pub fn codex_oauth_context_length(model: &str, catalog_max: Option<u64>) -> Option<u64> {
    let model_bare = strip_provider_prefix(model.trim());
    if model_bare.trim().is_empty() {
        return None;
    }
    let lookup_bare = bare_codex_slug(&strip_codex_context_variant_suffix(model_bare.trim()));
    let (_, ctx) = longest_key_match(CODEX_OAUTH_CONTEXT_FALLBACK, &lookup_bare.to_lowercase())?;
    Some(apply_codex_verified_bump(
        model_bare.trim(),
        ctx,
        catalog_max,
    ))
}

/// Default-table lookup for a model id (`DEFAULT_CONTEXT_LENGTHS`).
pub fn lookup_default_context_length(model: &str) -> Option<u64> {
    longest_key_match(DEFAULT_CONTEXT_LENGTHS, &model.to_lowercase()).map(|(_, value)| value)
}

fn is_bedrock_context(base_url: &str, provider: &str) -> bool {
    provider.trim().eq_ignore_ascii_case("bedrock")
        || reqwest::Url::parse(base_url.trim())
            .ok()
            .and_then(|url| {
                url.host_str()
                    .map(|host| host.starts_with("bedrock-runtime."))
            })
            .unwrap_or(false)
}

/// Offline context-length resolution: config override → endpoint-scoped → profile bound (none ported)
/// → Bedrock static / Codex OAuth fallback → family table → 256K fallback.
pub fn get_model_context_length(
    model: &str,
    provider: &str,
    base_url: &str,
    config_context_length: Option<u64>,
) -> u64 {
    if let Some(value) = config_context_length.filter(|value| *value > 0) {
        return value;
    }
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return DEFAULT_FALLBACK_CONTEXT;
    }
    let stripped = strip_provider_prefix(trimmed);
    let model = strip_openrouter_routing_variant(&stripped, base_url, provider);
    if let Some(ctx) = endpoint_scoped_context_length(&model, base_url) {
        return ctx;
    }
    if is_bedrock_context(base_url, provider) {
        return get_bedrock_context_length(&model, None);
    }
    if provider.trim().eq_ignore_ascii_case("openai-codex")
        && let Some(ctx) = codex_oauth_context_length(&model, None)
    {
        return ctx;
    }
    lookup_default_context_length(&model).unwrap_or(DEFAULT_FALLBACK_CONTEXT)
}

fn catalog_family_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[./])(?:anthropic|openai|xai)\.([a-z0-9][a-z0-9.:-]*)$")
            .expect("valid family regex")
    })
}

/// `bedrock_static_context_length`: longest substring row, else catalog family window for
/// Anthropic/OpenAI/xAI ids.
pub fn bedrock_static_context_length(model_id: &str) -> Option<u64> {
    let lowered = model_id.trim().to_ascii_lowercase();
    let matches: Vec<(&str, u64)> = BEDROCK_CONTEXT_LENGTHS
        .iter()
        .copied()
        .filter(|(key, _)| lowered.contains(key))
        .collect();
    if let Some((_, value)) = matches.iter().max_by_key(|(key, _)| key.len()) {
        return Some(*value);
    }
    let family = catalog_family_id_regex().captures(&lowered)?;
    let family_model = family.get(1)?.as_str();
    longest_key_match(DEFAULT_CONTEXT_LENGTHS, family_model).map(|(_, value)| value)
}

/// `get_bedrock_context_length` offline: supplied probe value, else static table, else 128K default.
pub fn get_bedrock_context_length(model_id: &str, probed: Option<u64>) -> u64 {
    if let Some(value) = probed.filter(|value| *value > 0) {
        return value;
    }
    bedrock_static_context_length(model_id).unwrap_or(BEDROCK_DEFAULT_CONTEXT_LENGTH)
}

/// Context length from the built-in models.dev metadata table, when one exists.
pub fn builtin_model_context_length(provider: &str, model: &str) -> Option<u64> {
    crate::capabilities::builtin_model_metadata(provider, model).map(|entry| entry.context_window)
}
