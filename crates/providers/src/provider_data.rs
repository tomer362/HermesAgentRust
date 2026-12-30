//! Structured provider profile data (`plugins/model-providers/*/__init__.py`).
//!
//! The routing profiles in `profiles/` carry identity, endpoint and credential variables. The
//! tables here carry the upstream declarative extras for every bundled provider profile (and the
//! profile-less registry entries): descriptions, model catalogs, default auxiliary models,
//! request/transport capability flags, context/capability metadata and request-level data such as
//! `default_max_tokens` and unsupported response formats.
//!
//! Request-time quirks (DeepSeek `thinking` extras, LM Studio reasoning option probing, TokenHub
//! effort emission, Vertex/Bedrock/Azure adapters) are not implemented as transports; their data
//! inputs live here or in [`crate::capabilities`].

/// Request/transport capability flags declared by upstream `ProviderProfile`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProviderCapabilities {
    pub supports_vision: bool,
    pub supports_vision_tool_messages: bool,
    pub supports_prompt_cache_key: bool,
    pub supports_model_listing: bool,
    pub supports_health_check: bool,
    pub supports_streaming: Option<bool>,
    pub prompt_cache_max_ttl: Option<&'static str>,
    pub prompt_cache_markers_from_catalog: bool,
    pub forwards_max_tokens: bool,
}

impl ProviderCapabilities {
    pub const DEFAULT: Self = Self {
        supports_vision: false,
        supports_vision_tool_messages: true,
        supports_prompt_cache_key: false,
        supports_model_listing: true,
        supports_health_check: true,
        supports_streaming: None,
        prompt_cache_max_ttl: None,
        prompt_cache_markers_from_catalog: false,
        forwards_max_tokens: false,
    };
}

/// `picker_group=(group_id, label, description)` from a profile.
pub type PickerGroup = (&'static str, &'static str, &'static str);

/// Declarative data for one provider profile.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProviderData {
    pub name: &'static str,
    pub display_name: Option<&'static str>,
    pub description: &'static str,
    pub signup_url: &'static str,
    /// `api_key | oauth_device_code | oauth_external | oauth_minimax | external_process | aws_sdk | vertex | virtual`
    pub auth_type: &'static str,
    pub api_mode: Option<&'static str>,
    pub base_url: &'static str,
    /// Optional environment variable overriding the route base URL (`ProviderConfig.base_url_env_var`).
    pub base_url_env_var: Option<&'static str>,
    pub models_url: &'static str,
    pub env_vars: &'static [&'static str],
    pub default_aux_model: Option<&'static str>,
    pub fallback_models: &'static [&'static str],
    pub static_models: &'static [&'static str],
    pub model_aliases: &'static [(&'static str, &'static str)],
    pub capabilities: ProviderCapabilities,
    pub default_max_tokens: Option<u32>,
    /// Upstream `fixed_temperature=OMIT_TEMPERATURE` (Kimi).
    pub omit_temperature: bool,
    pub unsupported_response_formats: &'static [&'static str],
    pub hostnames: &'static [&'static str],
    pub metadata_hostnames: &'static [&'static str],
    pub models_dev_id: Option<&'static str>,
    pub hidden: bool,
    pub aggregator: bool,
    pub catalog_aliases: bool,
    pub picker_after: Option<&'static str>,
    pub picker_group: Option<PickerGroup>,
    /// Providers listed after this registry id in upstream's plugin ordering.
    pub registry_after: Option<&'static str>,
    /// The profile owns its transport and replays Gemini tool-call signatures.
    pub replays_tool_call_signatures: bool,
    /// The profile owns its transport (`strict_client`, errors propagate rather than falling back).
    pub strict_client: bool,
}

impl ProviderData {
    pub const DEFAULT: Self = Self {
        name: "",
        display_name: None,
        description: "",
        signup_url: "",
        auth_type: "api_key",
        api_mode: None,
        base_url: "",
        base_url_env_var: None,
        models_url: "",
        env_vars: &[],
        default_aux_model: None,
        fallback_models: &[],
        static_models: &[],
        model_aliases: &[],
        capabilities: ProviderCapabilities::DEFAULT,
        default_max_tokens: None,
        omit_temperature: false,
        unsupported_response_formats: &[],
        hostnames: &[],
        metadata_hostnames: &[],
        models_dev_id: None,
        hidden: false,
        aggregator: false,
        catalog_aliases: false,
        picker_after: None,
        picker_group: None,
        registry_after: None,
        replays_tool_call_signatures: false,
        strict_client: false,
    };
}

const fn caps(
    supports_vision: bool,
    supports_vision_tool_messages: bool,
    supports_model_listing: bool,
    supports_health_check: bool,
) -> ProviderCapabilities {
    ProviderCapabilities {
        supports_vision,
        supports_vision_tool_messages,
        supports_model_listing,
        supports_health_check,
        ..ProviderCapabilities::DEFAULT
    }
}

const ACTUAL_DESC: &str = "Actual Computer - hosted inference via api.actual.inc, or local offline inference via model.base_url in config.yaml";

pub static PROVIDER_DATA: &[ProviderData] = &[
    ProviderData {
        name: "actual",
        display_name: Some("Actual Computer"),
        description: ACTUAL_DESC,
        signup_url: "https://actual.inc",
        api_mode: Some("chat_completions"),
        base_url: "https://api.actual.inc/v1",
        env_vars: &["ACTUAL_API_KEY"],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "ai-gateway",
        display_name: Some("Vercel AI Gateway"),
        description: "Vercel AI Gateway (Multi-model aggregator)",
        signup_url: "https://vercel.com/ai-gateway",
        base_url: "https://ai-gateway.vercel.sh/v1",
        env_vars: &["AI_GATEWAY_API_KEY"],
        default_aux_model: Some("google/gemini-3-flash"),
        aggregator: true,
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "alibaba",
        display_name: Some("Qwen Cloud"),
        description: "Qwen Cloud / DashScope (Qwen + multi-provider)",
        base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        env_vars: &["DASHSCOPE_API_KEY"],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "alibaba-cn",
        display_name: Some("Alibaba Cloud DashScope (China)"),
        description: "Alibaba Cloud DashScope, mainland-China endpoint",
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        env_vars: &["DASHSCOPE_API_KEY", "DASHSCOPE_CN_BASE_URL"],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "alibaba-coding-plan",
        display_name: Some("Alibaba Cloud (Coding Plan)"),
        description: "Alibaba Cloud Coding Plan (Dedicated coding tier)",
        signup_url: "https://help.aliyun.com/zh/model-studio/",
        base_url: "https://coding-intl.dashscope.aliyuncs.com/v1",
        env_vars: &[
            "ALIBABA_CODING_PLAN_API_KEY",
            "DASHSCOPE_API_KEY",
            "ALIBABA_CODING_PLAN_BASE_URL",
        ],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "alibaba-coding-plan-cn",
        display_name: Some("Alibaba Cloud (Coding Plan, China)"),
        description: "Alibaba Cloud Coding Plan, mainland-China endpoint",
        signup_url: "https://help.aliyun.com/zh/model-studio/",
        base_url: "https://coding.dashscope.aliyuncs.com/v1",
        env_vars: &[
            "ALIBABA_CODING_PLAN_CN_API_KEY",
            "ALIBABA_CODING_PLAN_API_KEY",
            "DASHSCOPE_API_KEY",
            "ALIBABA_CODING_PLAN_CN_BASE_URL",
        ],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "alibaba-token-plan",
        display_name: Some("Alibaba Cloud (Token Plan)"),
        description: "Alibaba Cloud Model Studio Token Plan (flat-token tier)",
        signup_url: "https://help.aliyun.com/zh/model-studio/",
        base_url: "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1",
        env_vars: &["ALIBABA_TOKEN_PLAN_API_KEY", "ALIBABA_TOKEN_PLAN_BASE_URL"],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "alibaba-token-plan-cn",
        display_name: Some("Alibaba Cloud (Token Plan, China)"),
        description: "Alibaba Cloud Model Studio Token Plan, mainland-China endpoint",
        signup_url: "https://help.aliyun.com/zh/model-studio/",
        base_url: "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
        env_vars: &[
            "ALIBABA_TOKEN_PLAN_CN_API_KEY",
            "ALIBABA_TOKEN_PLAN_API_KEY",
            "ALIBABA_TOKEN_PLAN_CN_BASE_URL",
        ],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "anthropic",
        display_name: Some("Anthropic"),
        description: "Anthropic (Claude models via API key or Claude Code)",
        api_mode: Some("anthropic_messages"),
        base_url: "https://api.anthropic.com",
        env_vars: &[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ],
        default_aux_model: Some("claude-haiku-4-5-20251001"),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "arcee",
        display_name: Some("Arcee AI"),
        description: "Arcee AI (Trinity models, direct API)",
        base_url: "https://api.arcee.ai/api/v1",
        env_vars: &["ARCEEAI_API_KEY"],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "azure-foundry",
        display_name: Some("Azure Foundry"),
        description: "Microsoft Foundry - OpenAI-compatible endpoint (user-supplied base URL)",
        signup_url: "https://ai.azure.com/",
        base_url: "",
        base_url_env_var: Some("AZURE_FOUNDRY_BASE_URL"),
        env_vars: &["AZURE_FOUNDRY_API_KEY", "AZURE_FOUNDRY_BASE_URL"],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "bedrock",
        display_name: Some("AWS Bedrock"),
        description: "AWS Bedrock (Claude, Nova, Llama, DeepSeek; IAM or API key)",
        auth_type: "aws_sdk",
        api_mode: Some("bedrock_converse"),
        base_url: "https://bedrock-runtime.us-east-1.amazonaws.com",
        base_url_env_var: Some("BEDROCK_BASE_URL"),
        capabilities: caps(false, true, false, true),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "commandcode",
        display_name: Some("CommandCode"),
        description: "CommandCode — 20+ models via OpenAI-compatible API",
        signup_url: "https://commandcode.ai/",
        api_mode: Some("chat_completions"),
        base_url: "https://api.commandcode.ai/provider/v1",
        models_url: "https://api.commandcode.ai/provider/v1/models",
        env_vars: &["COMMANDCODE_API_KEY", "COMMANDCODE_BASE_URL"],
        default_aux_model: Some("deepseek/deepseek-v4-flash"),
        fallback_models: &[
            "deepseek/deepseek-v4-pro",
            "deepseek/deepseek-v4-flash",
            "Qwen/Qwen3.7-Max",
            "Qwen/Qwen3.6-Plus",
            "moonshotai/Kimi-K2.6",
            "zai-org/GLM-5.1",
            "MiniMaxAI/MiniMax-M2.7",
            "stepfun/Step-3.5-Flash",
            "xiaomi/mimo-v2.5-pro",
            "google/gemini-3.5-flash",
            "gpt-5.5",
        ],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "commandcode-anthropic",
        display_name: Some("CommandCode (Anthropic)"),
        description: "CommandCode — Claude models via Anthropic Messages API",
        signup_url: "https://commandcode.ai/",
        api_mode: Some("anthropic_messages"),
        base_url: "https://api.commandcode.ai/provider/v1",
        models_url: "https://api.commandcode.ai/provider/v1/models",
        env_vars: &["COMMANDCODE_API_KEY", "COMMANDCODE_ANTHROPIC_BASE_URL"],
        default_aux_model: Some("claude-haiku-4-5-20251001"),
        fallback_models: &[
            "claude-sonnet-4-6",
            "claude-opus-4-7",
            "claude-haiku-4-5-20251001",
        ],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "custom",
        display_name: Some("Custom endpoint"),
        description: "Custom endpoint (user-configured)",
        base_url: "",
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "deepinfra",
        display_name: Some("DeepInfra"),
        description: "DeepInfra — 100+ open models, pay-per-use",
        signup_url: "https://deepinfra.com/dash/api_keys",
        base_url: "https://api.deepinfra.com/v1/openai",
        env_vars: &["DEEPINFRA_API_KEY", "DEEPINFRA_BASE_URL"],
        default_aux_model: Some("deepseek-ai/DeepSeek-V4-Flash"),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "deepseek",
        display_name: Some("DeepSeek"),
        description: "DeepSeek — native DeepSeek API",
        signup_url: "https://platform.deepseek.com/",
        base_url: "https://api.deepseek.com/v1",
        env_vars: &["DEEPSEEK_API_KEY"],
        default_aux_model: Some("deepseek-flash"),
        fallback_models: &["deepseek-v4-pro", "deepseek-flash"],
        unsupported_response_formats: &["json_schema"],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "fireworks",
        display_name: Some("Fireworks AI"),
        description: "Fireworks AI — OpenAI-compatible direct model API",
        signup_url: "https://app.fireworks.ai/settings/users/api-keys",
        base_url: "https://api.fireworks.ai/inference/v1",
        env_vars: &["FIREWORKS_API_KEY"],
        default_aux_model: Some("accounts/fireworks/models/glm-5p2"),
        fallback_models: &[
            "accounts/fireworks/models/kimi-k2p6",
            "accounts/fireworks/models/glm-5p2",
            "accounts/fireworks/models/kimi-k2p7-code",
        ],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "gemini",
        display_name: Some("Google AI Studio"),
        description: "Google AI Studio (Native Gemini API)",
        api_mode: Some("chat_completions"),
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        base_url_env_var: Some("GEMINI_BASE_URL"),
        env_vars: &["GOOGLE_API_KEY", "GEMINI_API_KEY"],
        default_aux_model: Some("gemini-3.6-flash"),
        static_models: &[
            "gemini-3.8-flash",
            "gemini-4-neon",
            "gemini-4-hydrogen",
            "gemini-4-carbon",
            "gemini-4-argon",
            "gemini-3.7-flash",
            "gemini-3.1-pro-preview",
            "gemini-3-pro-preview",
            "gemini-3.6-flash",
            "gemini-3.1-flash-lite-preview",
        ],
        capabilities: ProviderCapabilities {
            supports_vision: true,
            forwards_max_tokens: true,
            ..ProviderCapabilities::DEFAULT
        },
        hostnames: &["generativelanguage.googleapis.com"],
        models_dev_id: Some("google"),
        catalog_aliases: true,
        picker_after: Some("huggingface"),
        picker_group: Some(("google", "Google Gemini", "Google AI Studio (API key)")),
        registry_after: Some("lmstudio"),
        replays_tool_call_signatures: true,
        strict_client: true,
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "gmi",
        display_name: Some("GMI Cloud"),
        description: "GMI Cloud — multi-model direct API (slash-form model IDs)",
        signup_url: "https://www.gmicloud.ai/",
        base_url: "https://api.gmi-serving.com/v1",
        env_vars: &["GMI_API_KEY", "GMI_BASE_URL"],
        default_aux_model: Some("google/gemini-3.1-flash-lite-preview"),
        fallback_models: &[
            "zai-org/GLM-5.1-FP8",
            "deepseek-ai/DeepSeek-V3.2",
            "moonshotai/Kimi-K2.5",
            "google/gemini-3.1-flash-lite-preview",
            "anthropic/claude-sonnet-5",
            "anthropic/claude-sonnet-4.6",
            "openai/gpt-5.4",
        ],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "huggingface",
        display_name: Some("HuggingFace"),
        description: "HuggingFace Inference API",
        signup_url: "https://huggingface.co/settings/tokens",
        base_url: "https://router.huggingface.co/v1",
        env_vars: &["HF_TOKEN"],
        fallback_models: &["Qwen/Qwen3.5-72B-Instruct", "deepseek-ai/DeepSeek-V3.2"],
        aggregator: true,
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "kilocode",
        display_name: Some("Kilo Code"),
        description: "Kilo Code (Kilo Gateway API)",
        base_url: "https://api.kilo.ai/api/gateway",
        env_vars: &["KILOCODE_API_KEY"],
        default_aux_model: Some("google/gemini-3.6-flash"),
        aggregator: true,
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "kimi-coding",
        display_name: Some("Kimi / Kimi Coding Plan"),
        description: "Kimi Coding Plan (api.kimi.com & Moonshot API)",
        base_url: "https://api.moonshot.ai/v1",
        env_vars: &["KIMI_API_KEY", "KIMI_CODING_API_KEY"],
        default_aux_model: Some("kimi-k2-turbo-preview"),
        default_max_tokens: Some(32000),
        omit_temperature: true,
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "kimi-coding-cn",
        display_name: Some("Kimi / Moonshot (China)"),
        description: "Kimi / Moonshot China (Domestic direct API)",
        base_url: "https://api.moonshot.cn/v1",
        env_vars: &["KIMI_CN_API_KEY"],
        default_aux_model: Some("kimi-k2-turbo-preview"),
        default_max_tokens: Some(32000),
        omit_temperature: true,
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "lmstudio",
        display_name: Some("LM Studio"),
        description: "LM Studio (Local desktop app with built-in model server)",
        base_url: "http://127.0.0.1:1234/v1",
        env_vars: &["LM_API_KEY", "LM_BASE_URL"],
        capabilities: caps(false, true, false, false),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "meta-ai",
        display_name: Some("Meta Model API"),
        description: "Meta Muse Spark family (Meta Superintelligence Labs)",
        signup_url: "https://developer.meta.com/ai/",
        api_mode: Some("codex_responses"),
        base_url: "https://api.meta.ai/v1",
        env_vars: &[
            "MODEL_API_KEY",
            "META_API_KEY",
            "META_MODEL_API_KEY",
            "META_BASE_URL",
        ],
        default_aux_model: Some("muse-spark-1.2-contributor"),
        fallback_models: &["muse-spark-1.2"],
        capabilities: caps(true, false, true, true),
        default_max_tokens: Some(16384),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "minimax",
        display_name: Some("MiniMax"),
        description: "MiniMax (Global direct API)",
        api_mode: Some("anthropic_messages"),
        base_url: "https://api.minimax.io/anthropic",
        env_vars: &["MINIMAX_API_KEY"],
        default_aux_model: Some("MiniMax-M3"),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "minimax-cn",
        display_name: Some("MiniMax (China)"),
        description: "MiniMax China (Domestic direct API)",
        api_mode: Some("anthropic_messages"),
        base_url: "https://api.minimaxi.com/anthropic",
        env_vars: &["MINIMAX_CN_API_KEY"],
        default_aux_model: Some("MiniMax-M3"),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "minimax-oauth",
        display_name: Some("MiniMax (OAuth)"),
        description: "MiniMax via OAuth browser flow — no API key required",
        signup_url: "https://api.minimax.io/",
        auth_type: "oauth_external",
        api_mode: Some("anthropic_messages"),
        base_url: "https://api.minimax.io/anthropic",
        default_aux_model: Some("MiniMax-M2.7"),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "nebius-token-factory",
        display_name: Some("Nebius Token Factory"),
        description: "Nebius Token Factory — OpenAI-compatible inference",
        signup_url: "https://tokenfactory.nebius.com/",
        base_url: "https://api.tokenfactory.nebius.com/v1",
        models_url: "https://api.tokenfactory.nebius.com/v1/models?verbose=true",
        env_vars: &[
            "NEBIUS_API_KEY",
            "NEBIUS_TOKEN_FACTORY_API_KEY",
            "NEBIUS_BASE_URL",
        ],
        default_aux_model: Some("nvidia/NVIDIA-Nemotron-3-Nano-30B-A3B"),
        fallback_models: &[
            "Qwen/Qwen3.5-397B-A17B-fast",
            "deepseek-ai/DeepSeek-V4-Pro",
            "zai-org/GLM-5.1",
            "moonshotai/Kimi-K2.5-fast",
            "MiniMaxAI/MiniMax-M2.5-fast",
            "deepseek-ai/DeepSeek-V3.2-fast",
            "NousResearch/Hermes-4-70B",
            "openai/gpt-oss-120b-fast",
            "meta-llama/Llama-3.3-70B-Instruct",
        ],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "nous",
        display_name: Some("Nous Research"),
        description: "Nous Research — Hermes model family",
        signup_url: "https://nousresearch.com/",
        auth_type: "oauth_device_code",
        base_url: "https://inference-api.nousresearch.com/v1",
        env_vars: &["NOUS_API_KEY"],
        fallback_models: &["hermes-3-405b", "hermes-3-70b"],
        capabilities: ProviderCapabilities {
            prompt_cache_max_ttl: Some("1h"),
            prompt_cache_markers_from_catalog: true,
            ..ProviderCapabilities::DEFAULT
        },
        aggregator: true,
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "novita",
        display_name: Some("NovitaAI"),
        description: "NovitaAI — AI-native cloud for builders and agents",
        signup_url: "https://novita.ai/settings/key-management",
        base_url: "https://api.novita.ai/openai/v1",
        env_vars: &["NOVITA_API_KEY", "NOVITA_BASE_URL"],
        default_aux_model: Some("deepseek/deepseek-v3-0324"),
        fallback_models: &[
            "moonshotai/kimi-k2.5",
            "minimax/minimax-m2.7",
            "zai-org/glm-5",
            "deepseek/deepseek-v3-0324",
            "deepseek/deepseek-r1-0528",
            "qwen/qwen3-235b-a22b-fp8",
        ],
        aggregator: true,
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "nvidia",
        display_name: Some("NVIDIA NIM"),
        description: "NVIDIA NIM — accelerated inference",
        signup_url: "https://build.nvidia.com/",
        base_url: "https://integrate.api.nvidia.com/v1",
        env_vars: &["NVIDIA_API_KEY"],
        fallback_models: &[
            "nvidia/llama-3.1-nemotron-70b-instruct",
            "nvidia/llama-3.3-70b-instruct",
        ],
        default_max_tokens: Some(16384),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "ollama-cloud",
        display_name: Some("Ollama Cloud"),
        description: "Ollama Cloud (Cloud-hosted open models, ollama.com)",
        base_url: "https://ollama.com/v1",
        env_vars: &["OLLAMA_API_KEY"],
        default_aux_model: Some("nemotron-3-nano:30b"),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "openai",
        display_name: Some("OpenAI API"),
        description: "OpenAI API (api.openai.com, API key)",
        base_url: "https://api.openai.com/v1",
        env_vars: &["OPENAI_API_KEY"],
        models_dev_id: Some("openai"),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "openai-api",
        display_name: Some("OpenAI API"),
        description: "OpenAI API (api.openai.com, API key)",
        auth_type: "api_key",
        base_url: "https://api.openai.com/v1",
        env_vars: &["OPENAI_API_KEY"],
        models_dev_id: Some("openai"),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "openai-codex",
        display_name: Some("ChatGPT or Codex Subscription"),
        description: "ChatGPT or Codex Subscription (Sign in with your ChatGPT account, uses Codex models)",
        auth_type: "oauth_external",
        api_mode: Some("codex_responses"),
        base_url: "https://chatgpt.com/backend-api/codex",
        models_dev_id: Some("openai"),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "opencode-zen",
        display_name: Some("OpenCode Zen"),
        description: "OpenCode Zen (Curated models, pay-as-you-go)",
        base_url: "https://opencode.ai/zen/v1",
        env_vars: &["OPENCODE_ZEN_API_KEY"],
        default_aux_model: Some("gemini-3-flash"),
        aggregator: true,
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "opencode-go",
        display_name: Some("OpenCode Go"),
        description: "OpenCode Go (Open models subscription)",
        base_url: "https://opencode.ai/zen/go/v1",
        env_vars: &["OPENCODE_GO_API_KEY"],
        default_aux_model: Some("glm-5"),
        capabilities: caps(false, false, true, true),
        aggregator: true,
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "openrouter",
        display_name: Some("OpenRouter"),
        description: "OpenRouter — unified API for 200+ models",
        signup_url: "https://openrouter.ai/keys",
        base_url: "https://openrouter.ai/api/v1",
        models_url: "https://openrouter.ai/api/v1/models",
        env_vars: &["OPENROUTER_API_KEY"],
        fallback_models: &[
            "anthropic/claude-sonnet-4.6",
            "openai/gpt-5.4",
            "deepseek/deepseek-chat",
            "google/gemini-3.8-flash",
            "google/gemini-3.7-flash",
            "qwen/qwen3-plus",
        ],
        aggregator: true,
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "qwen-oauth",
        display_name: Some("Qwen OAuth (Portal)"),
        description: "Qwen OAuth (Discontinued; existing Qwen CLI login only)",
        auth_type: "oauth_external",
        base_url: "https://portal.qwen.ai/v1",
        env_vars: &["QWEN_API_KEY"],
        default_max_tokens: Some(65536),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "router",
        display_name: Some("Ramp Router"),
        description: "Ramp Router (router.com) — routes each request to the cheapest model that clears your quality bar",
        signup_url: "https://app.router.com/keys",
        api_mode: Some("codex_responses"),
        base_url: "https://api.router.com/v1",
        env_vars: &[
            "RAMP_ROUTER_API_KEY",
            "ROUTER_API_KEY",
            "RAMP_ROUTER_BASE_URL",
        ],
        default_aux_model: Some("gpt-5.4-mini"),
        capabilities: caps(true, true, true, true),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "solstice",
        display_name: Some("Solstice"),
        description: "Solstice (your own per-user quota, OAuth sign-in)",
        auth_type: "oauth_external",
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        fallback_models: &[
            "gemini-4-hydrogen",
            "gemini-4-neon",
            "gemini-4-carbon",
            "gemini-3.5-flash-lite",
            "gemini-flash-lite-latest",
        ],
        default_aux_model: Some("gemini-flash-lite-latest"),
        capabilities: caps(true, true, false, false),
        hidden: true,
        picker_after: Some("router"),
        registry_after: Some("router.com"),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "stepfun",
        display_name: Some("StepFun Step Plan"),
        description: "StepFun Step Plan (Agent / coding models via Step Plan API)",
        base_url: "https://api.stepfun.ai/step_plan/v1",
        env_vars: &["STEPFUN_API_KEY"],
        default_aux_model: Some("step-3.5-flash"),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "tencent-tokenhub",
        display_name: Some("Tencent TokenHub"),
        description: "Tencent TokenHub (Hy4 preview via tokenhub.tencentmaas.com)",
        base_url: "https://tokenhub.tencentmaas.com/v1",
        env_vars: &["TOKENHUB_API_KEY", "TOKENHUB_BASE_URL"],
        capabilities: caps(false, true, true, false),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "tencent-tokenplan",
        display_name: Some("Tencent TokenPlan"),
        description: "Tencent TokenPlan (Hy4 preview via api.lkeap.cloud.tencent.com, Anthropic Messages)",
        api_mode: Some("anthropic_messages"),
        base_url: "https://api.lkeap.cloud.tencent.com/plan/anthropic",
        env_vars: &["TOKENPLAN_API_KEY"],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "upstage",
        display_name: Some("Upstage Solar"),
        description: "Upstage (Solar API)",
        signup_url: "https://console.upstage.ai/api-keys",
        base_url: "https://api.upstage.ai/v1",
        env_vars: &["UPSTAGE_API_KEY", "UPSTAGE_BASE_URL"],
        fallback_models: &["solar-pro3"],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "vertex",
        display_name: Some("Google Vertex AI"),
        description: "Google Vertex AI (Gemini via GCP; OAuth2 service account or ADC, GCP billing/quotas)",
        auth_type: "vertex",
        api_mode: Some("chat_completions"),
        base_url: "https://aiplatform.googleapis.com",
        default_aux_model: Some("google/gemini-3.6-flash"),
        capabilities: caps(false, true, false, true),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "xai",
        display_name: Some("xAI"),
        description: "xAI Grok (Direct API)",
        api_mode: Some("codex_responses"),
        base_url: "https://api.x.ai/v1",
        env_vars: &["XAI_API_KEY"],
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "xai-oauth",
        display_name: Some("xAI Grok OAuth (SuperGrok / Premium+)"),
        description: "xAI Grok OAuth (SuperGrok / Premium+ subscription)",
        auth_type: "oauth_external",
        api_mode: Some("codex_responses"),
        base_url: "https://api.x.ai/v1",
        models_dev_id: Some("xai"),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "xiaomi",
        display_name: Some("Xiaomi MiMo"),
        description: "Xiaomi MiMo (MiMo-V2.5 and V2 models: pro, omni, flash)",
        base_url: "https://api.xiaomimimo.com/v1",
        env_vars: &["XIAOMI_API_KEY"],
        capabilities: caps(true, false, true, false),
        ..ProviderData::DEFAULT
    },
    ProviderData {
        name: "zai",
        display_name: Some("Z.AI (GLM)"),
        description: "Z.AI / GLM — Zhipu AI models",
        signup_url: "https://z.ai/",
        base_url: "https://api.z.ai/api/paas/v4",
        env_vars: &["GLM_API_KEY", "ZAI_API_KEY", "Z_AI_API_KEY"],
        default_aux_model: Some("glm-4.5-flash"),
        fallback_models: &["glm-5.2", "glm-5", "glm-4-9b"],
        ..ProviderData::DEFAULT
    },
];

/// Exact canonical profile data for `name`.
pub fn provider_data(name: &str) -> Option<&'static ProviderData> {
    let wanted = name.trim().to_ascii_lowercase();
    PROVIDER_DATA.iter().find(|row| row.name == wanted)
}

/// Profile data looked up by canonical id or a known alias (catalog + routing aliases).
pub fn resolve_provider_data(name: &str) -> Option<&'static ProviderData> {
    let normalized = crate::catalog::normalize_provider(name);
    if let Some(found) = provider_data(&normalized) {
        return Some(found);
    }
    let routed = crate::registry::route_profile(&normalized)?;
    provider_data(routed.name)
}

/// Capability flags for `name`, if the provider is known.
pub fn capabilities(name: &str) -> ProviderCapabilities {
    resolve_provider_data(name).map_or(ProviderCapabilities::DEFAULT, |data| data.capabilities)
}

/// Whether the provider accepts native image content inside tool-result messages.
pub fn supports_vision(name: &str) -> bool {
    capabilities(name).supports_vision
}

/// Whether the provider accepts list-type tool message content.
pub fn supports_vision_tool_messages(name: &str) -> bool {
    capabilities(name).supports_vision_tool_messages
}

pub fn supports_model_listing(name: &str) -> bool {
    capabilities(name).supports_model_listing
}

pub fn supports_health_check(name: &str) -> bool {
    capabilities(name).supports_health_check
}

/// models.dev provider id for a Hermes provider (profile `models_dev_id` first, then the static
/// models.dev mapping in [`crate::capabilities`]).
pub fn models_dev_id(name: &str) -> Option<&'static str> {
    let normalized = crate::catalog::normalize_provider(name);
    if let Some(id) = resolve_provider_data(&normalized).and_then(|row| row.models_dev_id) {
        return Some(id);
    }
    crate::capabilities::models_dev_id_for(&normalized)
}
