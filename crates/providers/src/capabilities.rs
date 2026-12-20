//! Provider model capability tables (`agent/models_dev.py`, `agent/reasoning_effort.py`,
//! `agent/lmstudio_reasoning.py`).
//!
//! Carries the static capability data the provider layer uses without network or disk: the
//! Hermes→models.dev provider map, built-in per-model metadata patches, OpenRouter-schema
//! reasoning/vision capability parsing, reasoning-effort vocabularies and clamping, and the
//! per-provider model-gating rules (Codex tiers, Kimi K3 vs K2, Grok effort allowlist, OpenAI
//! non-reasoning families, Anthropic fast-mode models, DeepSeek thinking gate, LM Studio option
//! clamping, TokenHub effort).

use hermes_config::model::ReasoningConfig;
use serde_json::Value;

/// Hermes provider id → models.dev provider id (`PROVIDER_TO_MODELS_DEV`).
pub const PROVIDER_TO_MODELS_DEV: &[(&str, &str)] = &[
    ("openrouter", "openrouter"),
    ("novita", "novita-ai"),
    ("anthropic", "anthropic"),
    ("openai", "openai"),
    ("openai-api", "openai"),
    ("openai-codex", "openai"),
    ("zai", "zai"),
    ("kimi", "kimi-for-coding"),
    ("kimi-coding", "kimi-for-coding"),
    ("moonshot", "kimi-for-coding"),
    ("stepfun", "stepfun"),
    ("kimi-coding-cn", "kimi-for-coding"),
    ("minimax", "minimax"),
    ("minimax-oauth", "minimax"),
    ("minimax-cn", "minimax-cn"),
    ("deepseek", "deepseek"),
    ("alibaba", "alibaba"),
    ("qwen-oauth", "alibaba"),
    ("ai-gateway", "vercel"),
    ("opencode-zen", "opencode"),
    ("opencode-go", "opencode-go"),
    ("kilocode", "kilo"),
    ("fireworks", "fireworks-ai"),
    ("huggingface", "huggingface"),
    ("gemini", "google"),
    ("google", "google"),
    ("xai", "xai"),
    ("xai-oauth", "xai"),
    ("xiaomi", "xiaomi"),
    ("nvidia", "nvidia"),
    ("meta-ai", "meta"),
    ("meta", "meta"),
    ("groq", "groq"),
    ("mistral", "mistral"),
    ("togetherai", "togetherai"),
    ("perplexity", "perplexity"),
    ("cohere", "cohere"),
    ("ollama-cloud", "ollama-cloud"),
];

/// models.dev id for an exact Hermes id, else its profile `models_dev_id`.
pub fn models_dev_id_for(provider: &str) -> Option<&'static str> {
    let key = provider.trim();
    if key.is_empty() {
        return None;
    }
    if let Some((_, id)) = PROVIDER_TO_MODELS_DEV.iter().find(|(name, _)| *name == key) {
        return Some(*id);
    }
    crate::provider_data::provider_data(key).and_then(|row| row.models_dev_id)
}

/// `ModelCapabilities` — structured per-model capability metadata (`models_dev.py`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelCapabilities {
    pub supports_tools: bool,
    pub supports_vision: Option<bool>,
    pub supports_reasoning: Option<bool>,
    pub context_window: u64,
    pub max_output_tokens: Option<u64>,
    pub model_family: &'static str,
}

/// Safe defaults for models absent from the catalog: tools on, 200K context, unknown flags absent.
pub const UNKNOWN_MODEL_CONTEXT_WINDOW: u64 = 200_000;

/// Static metadata shape for `_BUILTIN_MODEL_METADATA` entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinModelMetadata {
    pub provider_models_dev_id: &'static str,
    pub model: &'static str,
    pub context_window: u64,
    pub max_input: Option<u64>,
    pub max_output: Option<u64>,
    pub input_modalities: &'static [&'static str],
    pub output_modalities: &'static [&'static str],
    pub tool_call: bool,
    pub reasoning: bool,
    pub structured_output: bool,
    pub temperature: Option<bool>,
    pub family: &'static str,
}

const TEXT_IMAGE: &[&str] = &["text", "image"];
const TEXT_ONLY: &[&str] = &["text"];

pub const BUILTIN_MODEL_METADATA: &[BuiltinModelMetadata] = &[
    BuiltinModelMetadata {
        provider_models_dev_id: "openai",
        model: "gpt-6.2-astra",
        context_window: 1_050_000,
        max_input: Some(922_000),
        max_output: Some(128_000),
        input_modalities: TEXT_IMAGE,
        output_modalities: TEXT_ONLY,
        tool_call: true,
        reasoning: true,
        structured_output: true,
        temperature: Some(false),
        family: "gpt-6",
    },
    BuiltinModelMetadata {
        provider_models_dev_id: "openai",
        model: "gpt-6.2-sol",
        context_window: 1_050_000,
        max_input: Some(922_000),
        max_output: Some(128_000),
        input_modalities: TEXT_IMAGE,
        output_modalities: TEXT_ONLY,
        tool_call: true,
        reasoning: true,
        structured_output: true,
        temperature: Some(false),
        family: "gpt-6",
    },
    BuiltinModelMetadata {
        provider_models_dev_id: "openai",
        model: "gpt-6-astra",
        context_window: 1_050_000,
        max_input: None,
        max_output: Some(128_000),
        input_modalities: TEXT_IMAGE,
        output_modalities: TEXT_ONLY,
        tool_call: true,
        reasoning: true,
        structured_output: false,
        temperature: None,
        family: "gpt-6",
    },
    BuiltinModelMetadata {
        provider_models_dev_id: "deepseek",
        model: "deepseek-flash",
        context_window: 1_000_000,
        max_input: None,
        max_output: Some(384_000),
        input_modalities: TEXT_IMAGE,
        output_modalities: TEXT_ONLY,
        tool_call: true,
        reasoning: true,
        structured_output: false,
        temperature: None,
        family: "deepseek-flash",
    },
    BuiltinModelMetadata {
        provider_models_dev_id: "deepseek",
        model: "deepseek-v4-flash",
        context_window: 1_000_000,
        max_input: None,
        max_output: Some(384_000),
        input_modalities: TEXT_IMAGE,
        output_modalities: TEXT_ONLY,
        tool_call: true,
        reasoning: true,
        structured_output: false,
        temperature: None,
        family: "deepseek-flash",
    },
    BuiltinModelMetadata {
        provider_models_dev_id: "deepseek",
        model: "deepseek-v4.1-flash",
        context_window: 1_000_000,
        max_input: None,
        max_output: Some(384_000),
        input_modalities: TEXT_IMAGE,
        output_modalities: TEXT_ONLY,
        tool_call: true,
        reasoning: true,
        structured_output: false,
        temperature: None,
        family: "deepseek-flash",
    },
    BuiltinModelMetadata {
        provider_models_dev_id: "deepseek",
        model: "deepseek-v4-flash-vision-exp",
        context_window: 1_000_000,
        max_input: None,
        max_output: Some(384_000),
        input_modalities: TEXT_IMAGE,
        output_modalities: TEXT_ONLY,
        tool_call: true,
        reasoning: true,
        structured_output: false,
        temperature: None,
        family: "deepseek-flash",
    },
];

/// `_builtin_model_metadata`: (provider through models.dev mapping, lowercase model) lookup.
pub fn builtin_model_metadata(
    provider: &str,
    model: &str,
) -> Option<&'static BuiltinModelMetadata> {
    let model = model.trim().to_ascii_lowercase();
    let provider_id = models_dev_id_for(provider).unwrap_or(provider.trim());
    BUILTIN_MODEL_METADATA
        .iter()
        .find(|entry| entry.provider_models_dev_id == provider_id && entry.model == model.as_str())
}

/// `get_model_capabilities` over the built-in metadata table (models.dev network/disk cache not
/// ported). Returns `None` when neither the catalog nor builtin table knows the model.
pub fn model_capabilities(provider: &str, model: &str) -> Option<ModelCapabilities> {
    let entry = builtin_model_metadata(provider, model)?;
    Some(ModelCapabilities {
        supports_tools: entry.tool_call,
        supports_vision: Some(entry.input_modalities.contains(&"image")),
        supports_reasoning: Some(entry.reasoning),
        context_window: entry.context_window,
        max_output_tokens: entry.max_output,
        model_family: entry.family,
    })
}

/// Vision marker for OpenCode Zen/Go `*-vision*` ids the catalog does not know yet.
pub fn opencode_family(provider: &str) -> Option<&'static str> {
    let raw = provider.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return None;
    }
    let canonical = crate::catalog::normalize_provider(&raw);
    ["opencode-zen", "opencode-go"]
        .into_iter()
        .find(|family| canonical == *family || raw.starts_with(family))
}

pub fn relay_vision_marker_has_vision(provider: &str, model: &str) -> bool {
    model.trim().to_ascii_lowercase().contains("-vision") && opencode_family(provider).is_some()
}

/// Parsed OpenRouter-schema reasoning capabilities for one `/v1/models` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReasoningCapabilities {
    pub supports_reasoning: Option<bool>,
    pub supported_efforts: Option<Vec<String>>,
    pub mandatory: bool,
}

/// `parse_openrouter_reasoning_capabilities`.
pub fn parse_reasoning_capabilities(item: &Value) -> Option<ReasoningCapabilities> {
    let params = item.get("supported_parameters")?.as_array()?;
    if !params
        .iter()
        .any(|param| param.as_str() == Some("reasoning"))
    {
        return Some(ReasoningCapabilities {
            supports_reasoning: Some(false),
            supported_efforts: None,
            mandatory: false,
        });
    }
    let reasoning = item.get("reasoning");
    let efforts = reasoning
        .and_then(|value| value.get("supported_efforts"))
        .and_then(Value::as_array)
        .map(|values| {
            let mut out = Vec::new();
            for value in values {
                let text = value.as_str().unwrap_or("").trim().to_lowercase();
                if !text.is_empty() && !out.contains(&text) {
                    out.push(text);
                }
            }
            out
        });
    let mandatory = reasoning
        .and_then(|value| value.get("mandatory"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(ReasoningCapabilities {
        supports_reasoning: Some(true),
        supported_efforts: efforts,
        mandatory,
    })
}

/// `_catalog_item_supports_vision`: image input from `architecture.input_modalities`.
pub fn catalog_item_supports_vision(item: &Value) -> Option<bool> {
    let modalities = item
        .get("architecture")
        .and_then(|value| value.get("input_modalities"))
        .and_then(Value::as_array)?;
    Some(modalities.iter().any(|item| item.as_str() == Some("image")))
}

// ── Reasoning effort vocabularies (`agent/reasoning_effort.py`) ───────────────

pub const EFFORT_LADDER: &[&str] = &[
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];
pub const OPENAI_COMPAT_WIRE_EFFORTS: &[&str] =
    &["none", "minimal", "low", "medium", "high", "xhigh", "max"];
pub const CODEX_GPT56_EFFORTS: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];
pub const CODEX_LEGACY_EFFORTS: &[&str] = &["none", "low", "medium", "high", "xhigh"];
pub const CODEX_ASTRA_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
pub const ASTRA_MODEL_IDS: &[&str] = &["gpt-6-astra", "gpt-6-astra-900k"];
pub const GPT62_MODEL_IDS: &[&str] = &["gpt-6.2-astra", "gpt-6.2-sol"];
pub const GPT6_TIER_PREFIXES: &[&str] = &["gpt-6-sol", "gpt-6-luna"];
pub const NO_DISABLE_TIER_PREFIXES: &[&str] = &["gpt-6.1-sol"];
pub const DAYBREAK_MODEL_IDS: &[&str] =
    &["gpt-daybreak-blue-latest", "gpt-daybreak-blue-latest-900k"];
pub const XAI_GROK46_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh"];
pub const XAI_LEGACY_EFFORTS: &[&str] = &["low", "medium", "high"];
pub const ACTUAL_RELAY_EFFORTS: &[&str] = &["none", "low", "medium", "high", "max"];
pub const KIMI_K3_EFFORTS: &[&str] = &["low", "high", "max"];
pub const KIMI_K2_EFFORTS: &[&str] = &["low", "medium", "high"];
pub const KIMI_K3_OVERRIDES: &[(&str, &str)] = &[("medium", "high"), ("xhigh", "max")];
pub const OX_ALPHA_EFFORTS: &[&str] = &["low", "high", "max"];
pub const OX_ALPHA_OVERRIDES: &[(&str, &str)] = &[("xhigh", "max")];
pub const TOKENHUB_EFFORTS: &[&str] = &["low", "medium", "high"];
pub const NEBIUS_EFFORTS: &[&str] = &["low", "medium", "high"];
pub const SOLAR_EFFORTS: &[&str] = &["low", "medium", "high"];
pub const GLM52_EFFORTS: &[&str] = &["high", "max"];
pub const GLM52_OVERRIDES: &[(&str, &str)] = &[("xhigh", "max")];
pub const GLM53_EFFORTS: &[&str] = &["low", "medium", "high", "max"];
pub const GLM53_OVERRIDES: &[(&str, &str)] = &[("xhigh", "max")];
pub const DEEPSEEK_V4_EFFORTS: &[&str] = &["low", "medium", "high", "max"];
pub const DEEPSEEK_V4_OVERRIDES: &[(&str, &str)] = &[("xhigh", "max")];
pub const OLLAMA_CLOUD_EFFORTS: &[&str] = &["none", "low", "medium", "high", "max"];
pub const OLLAMA_CLOUD_OVERRIDES: &[(&str, &str)] = &[("xhigh", "max")];
pub const META_AI_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh"];
pub const GEMINI4_THINKING_LEVELS: &[&str] = &["low", "medium", "high"];
pub const GEMINI4_XHIGH_MODELS: &[&str] = &["gemini-4-hydrogen", "gemini-4-neon"];

/// `clamp_effort`: verbatim if supported, overrides first, else nearest weaker level,
/// otherwise the weakest supported level. Unknown/empty supported sets and bespoke names pass through.
pub fn clamp_effort(
    effort: Option<&str>,
    supported: &[&str],
    overrides: &[(&str, &str)],
) -> Option<String> {
    let raw = effort?;
    let requested = raw.trim().to_ascii_lowercase();
    if requested.is_empty() || supported.is_empty() {
        return Some(raw.to_owned());
    }
    let supported_norm: Vec<&str> = supported
        .iter()
        .map(|level| level.trim().to_ascii_lowercase())
        .filter_map(|level| {
            EFFORT_LADDER
                .iter()
                .find(|candidate| **candidate == level)
                .copied()
        })
        .collect();
    if supported_norm.is_empty() || supported_norm.contains(&requested.as_str()) {
        return Some(raw.to_owned());
    }
    if let Some((_, mapped)) = overrides.iter().find(|(from, _)| *from == requested)
        && supported_norm.contains(&mapped.to_ascii_lowercase().as_str())
    {
        return Some((*mapped).to_owned());
    }
    let Some(requested_index) = EFFORT_LADDER.iter().position(|level| *level == requested) else {
        return Some(raw.to_owned());
    };
    let candidates: Vec<&str> = supported_norm
        .iter()
        .copied()
        .filter(|level| *level != "none")
        .collect();
    if candidates.is_empty() {
        return Some(raw.to_owned());
    }
    let weaker: Vec<&str> = candidates
        .iter()
        .copied()
        .filter(|level| {
            EFFORT_LADDER.iter().position(|l| l == level).unwrap_or(0) < requested_index
        })
        .collect();
    let picked = weaker
        .iter()
        .copied()
        .max_by_key(|level| EFFORT_LADDER.iter().position(|l| l == level).unwrap_or(0))
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .min_by_key(|level| EFFORT_LADDER.iter().position(|l| l == level).unwrap_or(0))
        })?;
    Some(picked.to_owned())
}

/// `requested_effort`: explicit effort or None (missing/disabled/empty).
pub fn requested_effort_from_parts(enabled: Option<bool>, effort: Option<&str>) -> Option<String> {
    if enabled == Some(false) {
        return None;
    }
    let value = effort?.trim().to_ascii_lowercase();
    (!value.is_empty()).then_some(value)
}

/// `requested_effort` over the port's parsed config enum.
pub fn requested_effort(config: Option<&ReasoningConfig>) -> Option<String> {
    match config {
        None | Some(ReasoningConfig::Disabled) => None,
        Some(ReasoningConfig::Effort(effort)) => {
            let value = effort.trim().to_ascii_lowercase();
            (!value.is_empty()).then_some(value)
        }
    }
}

/// `tokenhub_effort`: high when no level chosen, else clamp onto low/medium/high.
pub fn tokenhub_effort(requested: Option<&str>) -> String {
    match requested {
        None => "high".to_owned(),
        Some(value) => {
            clamp_effort(Some(value), TOKENHUB_EFFORTS, &[]).unwrap_or_else(|| "high".to_owned())
        }
    }
}

fn bare_model(model: &str) -> String {
    model
        .trim()
        .to_ascii_lowercase()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_owned()
}

/// `is_astra_model`.
pub fn is_astra_model(model: &str) -> bool {
    ASTRA_MODEL_IDS.contains(&bare_model(model).as_str())
}

/// `codex_supported_efforts`: OpenAI/Codex Responses per-generation vocabulary.
pub fn codex_supported_efforts(model: &str) -> &'static [&'static str] {
    let bare = bare_model(model);
    if is_astra_model(model)
        || GPT62_MODEL_IDS.contains(&bare.as_str())
        || NO_DISABLE_TIER_PREFIXES
            .iter()
            .any(|prefix| bare.starts_with(prefix))
    {
        return CODEX_ASTRA_EFFORTS;
    }
    if bare.contains("gpt-5.6")
        || GPT6_TIER_PREFIXES
            .iter()
            .any(|prefix| bare.starts_with(prefix))
        || DAYBREAK_MODEL_IDS.contains(&bare.as_str())
    {
        CODEX_GPT56_EFFORTS
    } else {
        CODEX_LEGACY_EFFORTS
    }
}

fn kimi_k3_slug(model: &str) -> bool {
    // Matches ``k3`` as a delimited token (k3, k3-256k, kimi-k3-cot), never K2-era names.
    let m = model.trim().to_ascii_lowercase();
    let m = m.rsplit('/').next().unwrap_or("");
    m.split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| token == "k3")
}

/// `xai_supported_efforts` / Grok effort-capable prefixes.
pub fn xai_supported_efforts(model: &str) -> &'static [&'static str] {
    if is_grok_46_family(model) {
        XAI_GROK46_EFFORTS
    } else {
        XAI_LEGACY_EFFORTS
    }
}

/// `kimi_supported_efforts`: K3 vs K2-era vocabulary.
pub fn kimi_supported_efforts(model: &str) -> &'static [&'static str] {
    if kimi_k3_slug(model) {
        KIMI_K3_EFFORTS
    } else {
        KIMI_K2_EFFORTS
    }
}

/// `grok_supports_reasoning_effort`: allowlist of Grok models accepting reasoning.effort.
pub fn grok_supports_reasoning_effort(model: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "grok-3-mini",
        "grok-4.20-multi-agent",
        "grok-4.3",
        "grok-4.5",
        "grok-4.6",
    ];
    let name = bare_model(model);
    !name.is_empty() && PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

/// `is_grok_46_family`.
pub fn is_grok_46_family(model: &str) -> bool {
    let name = model
        .trim()
        .to_ascii_lowercase()
        .replace('_', "-")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_owned();
    name == "grok-4.6" || name.starts_with("grok-4.6-")
}

/// `openai_model_rejects_reasoning`: chat-era OpenAI families that 400 on any reasoning field.
pub fn openai_model_rejects_reasoning(model: &str) -> bool {
    let name = bare_model(model);
    let name = name.strip_prefix("ft:").unwrap_or(&name);
    if name.starts_with("gpt-3.5") || name.starts_with("chatgpt-") {
        return true;
    }
    if let Some(rest) = name.strip_prefix("gpt-4")
        && !rest.starts_with(|ch: char| ch.is_ascii_digit())
    {
        return true;
    }
    false
}

/// Anthropic models that accept `speed: "fast"`.
pub const ANTHROPIC_FAST_MODE_MODELS: &[&str] = &[
    "claude-opus-4-8",
    "claude-opus-5",
    "claude-opus-5-5",
    "claude-fable-5-2",
    "claude-mythos-5-2",
];

/// `is_anthropic_fast_mode_model`: accepts vendor-prefixed, dotted, dated spellings.
pub fn is_anthropic_fast_mode_model(model: &str) -> bool {
    let raw = model.trim().to_ascii_lowercase();
    let bare = raw
        .split(':')
        .next()
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("");
    let dotted_normalized = {
        let mut out = String::with_capacity(bare.len());
        let chars: Vec<char> = bare.chars().collect();
        for (index, ch) in chars.iter().enumerate() {
            if *ch == '.'
                && index > 0
                && chars[index - 1].is_ascii_digit()
                && chars.get(index + 1).is_some_and(char::is_ascii_digit)
            {
                out.push('-');
            } else {
                out.push(*ch);
            }
        }
        out
    };
    let stripped = strip_dated_suffix(&dotted_normalized);
    ANTHROPIC_FAST_MODE_MODELS.contains(&stripped.as_str())
}

fn strip_dated_suffix(name: &str) -> String {
    let bytes = name.as_bytes();
    if bytes.len() > 9 {
        let tail = &name[bytes.len() - 9..];
        if tail.starts_with('-') && tail[1..].bytes().all(|b| b.is_ascii_digit()) {
            return name[..bytes.len() - 9].to_owned();
        }
    }
    name.to_owned()
}

/// DeepSeek thinking-capable version-less ids (`deepseek-flash`, `deepseek-reasoner` on relay).
pub const DEEPSEEK_THINKING_CAPABLE_IDS: &[&str] = &["deepseek-flash"];
pub const OPENCODE_THINKING_CAPABLE_IDS: &[&str] = &["deepseek-reasoner", "deepseek-flash"];

/// DeepSeek V4+ thinking gate: `deepseek-v4...` (not V3) or a version-less thinking id.
pub fn deepseek_model_supports_thinking(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    (m.starts_with("deepseek-v") && !m.starts_with("deepseek-v3"))
        || DEEPSEEK_THINKING_CAPABLE_IDS.contains(&m.as_str())
}

/// OpenCode relay DeepSeek thinking gate (accepts aggregator prefixes and retired reasoner alias).
pub fn opencode_deepseek_supports_thinking(model: &str) -> bool {
    let m = bare_model(model);
    (m.starts_with("deepseek-v") && !m.starts_with("deepseek-v3"))
        || OPENCODE_THINKING_CAPABLE_IDS.contains(&m.as_str())
}

/// GLM thinking-capable families: glm-4.5 and later.
pub fn glm_model_supports_thinking(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("glm-") else {
        return false;
    };
    let mut major = String::new();
    let mut minor = String::new();
    let mut in_minor = false;
    for ch in rest.chars() {
        if ch.is_ascii_digit() {
            if in_minor {
                minor.push(ch);
            } else {
                major.push(ch);
            }
        } else if ch == '.' && !in_minor && !major.is_empty() {
            in_minor = true;
        } else {
            break;
        }
    }
    let major: u32 = major.parse().unwrap_or(0);
    let minor: u32 = minor.parse().unwrap_or(0);
    (major, minor) >= (4, 5)
}

/// GLM-5.2/5.3 relay token spellings.
pub const GLM_5_3_TOKENS: &[&str] = &["glm-5.3", "glm-5-3", "glm-5p3"];
pub const GLM_5_2_TOKENS: &[&str] = &["glm-5.2", "glm-5-2", "glm-5p2"];

pub fn glm_has_token(model: &str, tokens: &[&str]) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    tokens.iter().any(|token| lower.contains(token))
}

/// LM Studio reasoning vocabulary.
pub const LM_VALID_EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh"];
pub const LM_EFFORT_ALIASES: &[(&str, &str)] = &[("off", "none"), ("on", "medium")];
pub const LM_EFFORT_CLAMP: &[(&str, &str)] = &[("max", "xhigh"), ("ultra", "xhigh")];

fn lm_alias(value: &str) -> &str {
    LM_EFFORT_ALIASES
        .iter()
        .find(|(from, _)| *from == value)
        .map_or(value, |(_, to)| *to)
}

/// `resolve_lmstudio_effort`: map the user's config onto LM Studio's vocabulary and clamp to the
/// model's published `allowed_options` (`None` = omit the field).
pub fn resolve_lmstudio_effort(
    enabled: Option<bool>,
    effort: Option<&str>,
    allowed_options: Option<&[String]>,
) -> Option<String> {
    let mut chosen = "medium".to_owned();
    if enabled == Some(false) {
        chosen = "none".to_owned();
    } else if let Some(raw) = effort {
        let raw = raw.trim().to_ascii_lowercase();
        let raw = lm_alias(&raw).to_owned();
        let raw = LM_EFFORT_CLAMP
            .iter()
            .find(|(from, _)| *from == raw)
            .map_or(raw.clone(), |(_, to)| (*to).to_owned());
        if LM_VALID_EFFORTS.contains(&raw.as_str()) {
            chosen = raw;
        }
    }
    if let Some(options) = allowed_options
        && !options.is_empty()
    {
        let allowed = options
            .iter()
            .any(|option| lm_alias(&option.trim().to_ascii_lowercase()) == chosen);
        if !allowed {
            return None;
        }
    }
    Some(chosen)
}

/// `resolve_lmstudio_effort` over the parsed config enum.
pub fn resolve_lmstudio_effort_for_config(
    config: Option<&ReasoningConfig>,
    allowed_options: Option<&[String]>,
) -> Option<String> {
    match config {
        None => resolve_lmstudio_effort(None, None, allowed_options),
        Some(ReasoningConfig::Disabled) => {
            resolve_lmstudio_effort(Some(false), None, allowed_options)
        }
        Some(ReasoningConfig::Effort(effort)) => {
            resolve_lmstudio_effort(None, Some(effort), allowed_options)
        }
    }
}
