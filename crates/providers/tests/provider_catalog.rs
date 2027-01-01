//! Data parity tests for the provider model catalog, default auxiliary models, capability
//! tables and context-length tables against upstream at 403e2102.

use hermes_providers::aux_models;
use hermes_providers::capabilities::{self, BuiltinModelMetadata, ModelCapabilities};
use hermes_providers::catalog::{self, PickerRow};
use hermes_providers::context_lengths;
use hermes_providers::model_normalize;
use hermes_providers::provider_data;
use serde_json::json;

#[test]
fn canonical_provider_catalog_matches_upstream_rows_and_profileless_fallbacks() {
    assert_eq!(catalog::canonical_providers().len(), 52);
    assert_eq!(catalog::canonical_providers()[0].slug, "nous");
    for slug in ["openai-api", "tencent-tokenplan", "xai-oauth"] {
        let row = catalog::canonical_provider(slug).expect("profile-less provider row");
        assert!(!row.label.is_empty(), "{slug} label");
        assert!(!row.description.is_empty(), "{slug} description");
    }
    let row = catalog::canonical_provider("router").unwrap();
    assert_eq!(row.label, "Ramp Router");
    assert!(row.description.contains("cheapest model"));
    assert_eq!(catalog::provider_label("glm"), "Z.AI / GLM");
    assert_eq!(catalog::provider_label("auto"), "Auto");
    assert_eq!(catalog::provider_label("custom"), "Custom endpoint");
    assert_eq!(
        catalog::provider_label("glm"),
        catalog::provider_label("zai")
    );
}

#[test]
fn provider_groups_fold_display_rows_like_upstream() {
    for group in catalog::PROVIDER_GROUPS {
        for member in group.members {
            assert_eq!(catalog::provider_group_for_slug(member), group.id);
        }
    }
    assert_eq!(catalog::provider_group_for_slug("openrouter"), "");
    assert_eq!(catalog::provider_group_for_slug(""), "");

    let rows = catalog::group_providers(&["minimax", "minimax-oauth", "minimax-cn", "openrouter"]);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        PickerRow::Group {
            group_id: "minimax",
            label: "MiniMax",
            description: "Global, OAuth Coding Plan & China endpoints",
            members: vec!["minimax", "minimax-oauth", "minimax-cn"],
        }
    );
    assert_eq!(rows[1], PickerRow::Single { slug: "openrouter" });

    let single = catalog::group_providers(&["gemini"]);
    assert_eq!(single, vec![PickerRow::Single { slug: "gemini" }]);
}

#[test]
fn provider_aliases_normalize_like_upstream() {
    for (alias, canonical) in [
        ("glm", "zai"),
        ("google", "gemini"),
        ("kimi", "kimi-coding"),
        ("moonshot", "kimi-coding"),
        ("kimi-cn", "kimi-coding-cn"),
        ("go", "opencode-go"),
        ("tencent", "tencent-tokenhub"),
        ("tokenhub", "tencent-tokenhub"),
        ("tokenplan", "tencent-tokenplan"),
        ("aws", "bedrock"),
        ("grok-oauth", "xai-oauth"),
        ("qwen", "alibaba"),
        ("ollama_cloud", "ollama-cloud"),
        ("HF", "huggingface"),
    ] {
        assert_eq!(catalog::normalize_provider(alias), canonical, "{alias}");
        assert_eq!(
            catalog::normalize_provider(canonical),
            canonical,
            "{canonical}"
        );
    }
    assert_eq!(catalog::normalize_provider("openrouter"), "openrouter");
}

#[test]
fn curated_catalogs_match_upstream_tables() {
    assert_eq!(catalog::static_catalog("moa"), &["default"]);
    assert_eq!(
        catalog::static_catalog("deepseek"),
        &["deepseek-flash", "deepseek-v4-pro"]
    );
    assert_eq!(
        catalog::static_catalog("deepseek"),
        catalog::static_catalog("deep-seek")
    );
    assert!(catalog::static_catalog("openrouter").is_empty());

    let anthropic = catalog::static_catalog("anthropic");
    assert_eq!(anthropic[0], "claude-fable-5-2");
    assert!(anthropic.contains(&"claude-haiku-4-5-20251001"));

    let codex = catalog::static_catalog("openai-codex");
    assert_eq!(
        codex,
        &[
            "gpt-6-sol",
            "gpt-6-sol-900k",
            "gpt-6-luna",
            "gpt-6-luna-900k",
            "gpt-5.6-sol",
            "gpt-5.6-sol-900k",
            "gpt-5.6-terra",
            "gpt-5.6-terra-900k",
            "gpt-5.6-luna",
            "gpt-5.6-luna-900k",
        ]
    );
    assert_eq!(
        catalog::default_model_for_provider("openai-api"),
        "gpt-6.2-sol"
    );
    assert_eq!(
        catalog::default_model_for_provider("openai-codex"),
        "gpt-6-sol"
    );

    let xai = catalog::static_catalog("xai");
    assert_eq!(xai[0], "grok-4.6");
    assert_eq!(xai, catalog::static_catalog("xai-oauth"));
    assert!(xai.contains(&"grok-composer-2.5-fast"));
    assert!(xai.contains(&"grok-build-0.1"));

    let vertex = catalog::static_catalog("vertex");
    assert_eq!(vertex[0], "google/gemini-3.8-flash");
    assert!(!vertex[0].starts_with("google/gemini-4-"));
    let gemini = catalog::static_catalog("gemini");
    assert_eq!(gemini[0], "gemini-3.8-flash");
    for model in gemini {
        assert!(
            vertex.contains(&format!("google/{model}").as_str()),
            "{model}"
        );
    }
    assert_eq!(catalog::static_catalog("google"), gemini);

    let providers = catalog::static_catalog_providers();
    assert!(providers.contains(&"gemini"));
    assert!(providers.contains(&"vertex"));
    assert!(providers.contains(&"openai-codex"));
    assert!(providers.contains(&"bedrock"));
    assert!(!providers.contains(&"openrouter"));
}

#[test]
fn default_and_silent_model_selection_matches_upstream() {
    assert_eq!(
        catalog::default_model_for_provider("nous"),
        catalog::PREFERRED_SILENT_DEFAULT_MODEL
    );
    assert_eq!(
        catalog::default_model_for_provider("openrouter"),
        catalog::PREFERRED_SILENT_DEFAULT_MODEL
    );
    assert_eq!(
        catalog::default_model_for_provider("vertex"),
        "google/gemini-3.8-flash"
    );
    assert_eq!(
        catalog::default_model_for_provider("gemini"),
        "gemini-3.8-flash"
    );
    assert_eq!(catalog::default_model_for_provider("upstage"), "");

    assert!(catalog::is_anthropic_frontier_tier(
        "anthropic/claude-opus-5.5"
    ));
    assert!(catalog::is_anthropic_frontier_tier("claude-fable-5"));
    assert!(!catalog::is_anthropic_frontier_tier("claude-sonnet-4.6"));
    assert!(!catalog::is_anthropic_frontier_tier("qwopus3.6-27b-coder"));

    assert_eq!(
        catalog::pick_silent_default_model(
            &[
                "anthropic/claude-opus-5.5".to_owned(),
                "openai/gpt-5.4".to_owned()
            ],
            "nous"
        ),
        "openai/gpt-5.4"
    );
    assert_eq!(
        catalog::pick_silent_default_model(
            &[
                "anthropic/claude-opus-5.5".to_owned(),
                "z-ai/glm-5.3".to_owned()
            ],
            "nous"
        ),
        "z-ai/glm-5.3"
    );
    assert_eq!(
        catalog::pick_silent_default_model(&["anthropic/claude-opus-5.5".to_owned()], "nous"),
        "anthropic/claude-opus-5.5"
    );
    assert_eq!(
        catalog::pick_silent_default_model::<String>(&[], "nous"),
        ""
    );
}

#[test]
fn fallback_lists_and_picker_merges_match_upstream() {
    assert_eq!(
        provider_data::resolve_provider_data("deepseek")
            .unwrap()
            .fallback_models,
        &["deepseek-v4-pro", "deepseek-flash"]
    );
    assert_eq!(catalog::fallback_models("upstage"), &["solar-pro3"]);
    assert_eq!(
        catalog::fallback_models("openrouter"),
        &[
            "anthropic/claude-sonnet-4.6",
            "openai/gpt-5.4",
            "deepseek/deepseek-chat",
            "google/gemini-3.8-flash",
            "google/gemini-3.7-flash",
            "qwen/qwen3-plus",
        ]
    );
    assert!(catalog::fallback_models("deepinfra").is_empty());

    // No live catalog: fallback list is the catalog; empty fallback means None.
    assert_eq!(
        catalog::merge_profile_catalog("deepseek", &["deepseek-v4-pro", "deepseek-flash"], None),
        Some(vec![
            "deepseek-v4-pro".to_owned(),
            "deepseek-flash".to_owned()
        ])
    );
    assert_eq!(catalog::merge_profile_catalog("deepinfra", &[], None), None);

    // Curated-first by default, deduped case-insensitively.
    let live = vec![
        "deepseek-flash".to_owned(),
        "deepseek-v4-pro".to_owned(),
        "new-model".to_owned(),
    ];
    let merged = catalog::merge_profile_catalog("deepseek", &[], Some(&live)).unwrap();
    assert_eq!(merged[0], "deepseek-flash");
    assert_eq!(merged[1], "deepseek-v4-pro");
    assert_eq!(merged[2], "new-model");

    // OpenCode Zen/Go are live-first and drop delisted slugs.
    let live = vec![
        "x-preview-f-free".to_owned(),
        "live-only".to_owned(),
        "kimi-k3".to_owned(),
    ];
    let merged = catalog::merge_profile_catalog("opencode-zen", &[], Some(&live)).unwrap();
    assert_eq!(merged[0], "live-only");
    assert!(!merged.iter().any(|m| m == "x-preview-f-free"));

    // models.dev merge: models.dev order first, curated-only appended, case-insensitive dedup.
    let merged = catalog::merge_with_models_dev(
        &["deepseek-flash".to_owned(), "curated-only".to_owned()],
        &["DeepSeek-Flash".to_owned(), "new".to_owned()],
    );
    assert_eq!(merged[0], "DeepSeek-Flash");
    assert!(merged.contains(&"curated-only".to_owned()));
}

#[test]
fn chat_catalog_filters_generation_models_like_upstream() {
    assert!(catalog::model_id_is_generation("flux-schnell"));
    assert!(catalog::model_id_is_generation("stable-diffusion-xl"));
    assert!(catalog::model_id_is_generation("qwen-image-gen"));
    assert!(catalog::model_id_is_generation("text-to-video"));
    assert!(!catalog::model_id_is_generation("deepseek-v4-flash"));
    assert!(!catalog::model_id_is_generation("qwen-vl-max"));
    assert!(!catalog::model_id_is_generation("vision-model"));

    let items = vec![
        json!({"id": "chat-model"}),
        json!({"id": "image-model", "capabilities": {"type": "image"}}),
        json!({"id": "video-model", "architecture": {"output_modalities": ["video"]}}),
        json!({"id": "text-model", "architecture": {"output_modalities": ["text", "image"]}}),
        json!({"id": "tagged", "tags": ["image-generation"]}),
        json!({"id": "image-only", "architecture": {"output_modalities": ["image"]}}),
    ];
    assert_eq!(
        catalog::chat_catalog_ids(&items),
        vec!["chat-model", "text-model"]
    );
    assert!(catalog::catalog_item_is_generation(
        &json!({"id": "x", "metadata": {"tags": ["video"]}})
    ));
    assert!(!catalog::catalog_item_is_generation(
        &json!({"id": "x", "metadata": {"tags": ["tools"]}})
    ));
}

#[test]
fn model_search_aliases_only_affect_search_and_dedup() {
    assert_eq!(catalog::model_alias_canonical("k3"), "kimi-k3");
    assert_eq!(
        catalog::model_alias_canonical("x-preview-f-free"),
        "ox-alpha"
    );
    assert_eq!(catalog::model_alias_canonical("Kimi-K3"), "kimi-k3");
    assert_eq!(catalog::model_search_text("k3"), "k3 kimi-k3 kimi");
    assert_eq!(catalog::model_search_text("gpt-5.4"), "gpt-5.4");
    assert!(catalog::is_openai_fast_model("gpt-5.4"));
    assert!(!catalog::is_openai_fast_model("gpt-5.3-codex"));
    assert!(catalog::model_supports_ultrafast("openai/gpt-6-astra-900k"));
    assert!(catalog::model_supports_ultrafast("gpt-6.2-astra"));
    assert!(!catalog::model_supports_ultrafast("gpt-6.2-astra-pro"));
}

#[test]
fn provider_profile_data_matches_upstream_plugins() {
    for profile in hermes_providers::profiles::ALL {
        assert!(
            provider_data::provider_data(profile.name).is_some(),
            "missing structured data for {}",
            profile.name
        );
    }

    let deepseek = provider_data::provider_data("deepseek").unwrap();
    assert_eq!(deepseek.default_aux_model, Some("deepseek-flash"));
    assert_eq!(deepseek.unsupported_response_formats, &["json_schema"]);
    assert_eq!(
        deepseek.capabilities,
        provider_data::ProviderCapabilities::DEFAULT
    );

    let fireworks = provider_data::provider_data("fireworks").unwrap();
    assert_eq!(
        fireworks.default_aux_model,
        Some("accounts/fireworks/models/glm-5p2")
    );
    assert!(
        fireworks
            .fallback_models
            .iter()
            .all(|model| model.starts_with("accounts/fireworks/models/"))
    );

    assert_eq!(
        provider_data::provider_data("minimax")
            .unwrap()
            .default_aux_model,
        Some("MiniMax-M3")
    );
    assert_eq!(
        provider_data::provider_data("minimax-cn")
            .unwrap()
            .default_aux_model,
        Some("MiniMax-M3")
    );
    assert_eq!(
        provider_data::provider_data("minimax-oauth")
            .unwrap()
            .default_aux_model,
        Some("MiniMax-M2.7")
    );
    assert_eq!(
        provider_data::provider_data("minimax-oauth")
            .unwrap()
            .auth_type,
        "oauth_external"
    );

    let gemini = provider_data::provider_data("gemini").unwrap();
    assert_eq!(gemini.default_aux_model, Some("gemini-3.6-flash"));
    assert!(catalog::static_catalog("gemini").contains(&"gemini-3.6-flash"));
    assert_eq!(gemini.models_dev_id, Some("google"));
    assert!(gemini.capabilities.supports_vision);
    assert!(gemini.capabilities.forwards_max_tokens);
    assert!(gemini.capabilities.supports_model_listing);
    assert_eq!(gemini.hostnames, &["generativelanguage.googleapis.com"]);
    assert_eq!(
        gemini.picker_group,
        Some(("google", "Google Gemini", "Google AI Studio (API key)"))
    );

    let meta = provider_data::provider_data("meta-ai").unwrap();
    assert_eq!(meta.default_aux_model, Some("muse-spark-1.2-contributor"));
    assert_eq!(meta.default_max_tokens, Some(16384));
    assert!(meta.capabilities.supports_vision);
    assert!(!meta.capabilities.supports_vision_tool_messages);

    let xiaomi = provider_data::provider_data("xiaomi").unwrap();
    assert!(xiaomi.capabilities.supports_vision);
    assert!(!xiaomi.capabilities.supports_vision_tool_messages);
    assert!(!xiaomi.capabilities.supports_health_check);

    let kimi = provider_data::provider_data("kimi-coding").unwrap();
    assert_eq!(kimi.default_max_tokens, Some(32000));
    assert!(kimi.omit_temperature);
    assert_eq!(kimi.default_aux_model, Some("kimi-k2-turbo-preview"));
    assert_eq!(
        provider_data::provider_data("kimi-coding-cn")
            .unwrap()
            .default_aux_model,
        Some("kimi-k2-turbo-preview")
    );

    let lmstudio = provider_data::provider_data("lmstudio").unwrap();
    assert!(!lmstudio.capabilities.supports_model_listing);
    assert!(!lmstudio.capabilities.supports_health_check);

    let tokenhub = provider_data::provider_data("tencent-tokenhub").unwrap();
    assert!(!tokenhub.capabilities.supports_health_check);

    let bedrock = provider_data::provider_data("bedrock").unwrap();
    assert_eq!(bedrock.auth_type, "aws_sdk");
    assert!(!bedrock.capabilities.supports_model_listing);

    let vertex = provider_data::provider_data("vertex").unwrap();
    assert_eq!(vertex.auth_type, "vertex");
    assert_eq!(vertex.default_aux_model, Some("google/gemini-3.6-flash"));
    assert!(!vertex.capabilities.supports_model_listing);

    let nous_profile = provider_data::provider_data("nous").unwrap();
    assert_eq!(nous_profile.capabilities.prompt_cache_max_ttl, Some("1h"));
    assert!(nous_profile.capabilities.prompt_cache_markers_from_catalog);

    let go = provider_data::provider_data("opencode-go").unwrap();
    assert!(!go.capabilities.supports_vision_tool_messages);

    let solstice = provider_data::provider_data("solstice").unwrap();
    assert!(solstice.hidden);
    assert!(solstice.capabilities.supports_vision);
    assert!(!solstice.capabilities.supports_model_listing);
    assert_eq!(solstice.default_aux_model, Some("gemini-flash-lite-latest"));
    assert_eq!(
        solstice.fallback_models,
        &[
            "gemini-4-hydrogen",
            "gemini-4-neon",
            "gemini-4-carbon",
            "gemini-3.5-flash-lite",
            "gemini-flash-lite-latest",
        ]
    );

    let router = provider_data::provider_data("router").unwrap();
    assert!(router.capabilities.supports_vision);
    assert_eq!(router.default_aux_model, Some("gpt-5.4-mini"));

    let command = provider_data::provider_data("commandcode").unwrap();
    assert_eq!(
        command.default_aux_model,
        Some("deepseek/deepseek-v4-flash")
    );
    let command_anthropic = provider_data::provider_data("commandcode-anthropic").unwrap();
    assert_eq!(
        command_anthropic.default_aux_model,
        Some("claude-haiku-4-5-20251001")
    );
    assert!(
        command_anthropic
            .fallback_models
            .iter()
            .all(|m| m.starts_with("claude-"))
    );

    assert_eq!(
        provider_data::capabilities("deepseek"),
        provider_data::ProviderCapabilities::DEFAULT
    );
    assert!(provider_data::supports_vision("router"));
    assert!(!provider_data::supports_vision_tool_messages("opencode-go"));
    assert!(!provider_data::supports_model_listing("lmstudio"));
}

#[test]
fn default_auxiliary_models_and_fast_tier_match_upstream() {
    assert_eq!(
        aux_models::default_aux_model("deepseek"),
        Some("deepseek-flash")
    );
    assert_eq!(
        aux_models::default_aux_model("fireworks"),
        Some("accounts/fireworks/models/glm-5p2")
    );
    assert_eq!(
        aux_models::default_aux_model("novita"),
        Some("deepseek/deepseek-v3-0324")
    );
    assert_eq!(
        aux_models::default_aux_model("deepinfra"),
        Some("deepseek-ai/DeepSeek-V4-Flash")
    );
    assert_eq!(
        aux_models::default_aux_model("ollama-cloud"),
        Some("nemotron-3-nano:30b")
    );
    assert_eq!(
        aux_models::default_aux_model("stepfun"),
        Some("step-3.5-flash")
    );
    assert_eq!(aux_models::default_aux_model("zai"), Some("glm-4.5-flash"));
    assert_eq!(
        aux_models::default_aux_model("anthropic"),
        Some("claude-haiku-4-5-20251001")
    );
    assert_eq!(
        aux_models::default_aux_model("tencent-tokenhub"),
        Some("hy4-preview")
    );
    assert_eq!(
        aux_models::default_aux_model("tencent-tokenplan"),
        Some("hy4-preview")
    );
    assert_eq!(aux_models::default_aux_model("upstage"), None);
    assert_eq!(aux_models::default_aux_model("unknown-provider"), None);

    assert_eq!(
        aux_models::aux_model_for_provider("deepseek", None, false),
        Some("deepseek-flash".to_owned())
    );
    let live = vec![
        "claude-opus-5".to_owned(),
        "gpt-5.4-mini".to_owned(),
        "gemini-3.6-flash-thinking".to_owned(),
    ];
    assert_eq!(
        aux_models::aux_model_for_provider("deepseek", Some(&live), true),
        Some("gpt-5.4-mini".to_owned())
    );
    assert_eq!(
        aux_models::aux_model_for_provider("deepseek", Some(&live), false),
        Some("deepseek-flash".to_owned())
    );
    assert_eq!(
        aux_models::fast_model_from_catalog(&[
            "gemini-3.6-flash-thinking".to_owned(),
            "gemini-3.6-flash".to_owned(),
        ]),
        Some("gemini-3.6-flash".to_owned())
    );
    assert_eq!(
        aux_models::fast_model_from_catalog(&[
            "gpt-5.4-mini".to_owned(),
            "gpt-5.4-nano".to_owned()
        ]),
        Some("gpt-5.4-nano".to_owned())
    );
    assert_eq!(aux_models::fast_model_from_catalog(&[]), None);

    // Nous org-policy allowlist narrows the fast rung and refuses a blocked default.
    let allowed: std::collections::BTreeSet<String> = ["vendor/allowed-flash"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let nous_live = vec![
        "vendor/blocked-flash".to_owned(),
        "vendor/allowed-flash".to_owned(),
    ];
    assert_eq!(
        aux_models::aux_model_for_provider_with_policy(
            "nous",
            Some(&nous_live),
            true,
            Some(&allowed)
        ),
        Some("vendor/allowed-flash".to_owned())
    );
    assert_eq!(
        aux_models::aux_model_for_provider_with_policy(
            "nous",
            Some(&nous_live),
            false,
            Some(&allowed)
        ),
        None
    );
    assert_eq!(
        aux_models::aux_model_for_provider_with_policy("nous", Some(&nous_live), true, None),
        Some("vendor/blocked-flash".to_owned())
    );

    assert_eq!(
        aux_models::provider_vision_default("xiaomi"),
        Some("mimo-v2.5")
    );
    assert_eq!(
        aux_models::provider_vision_default("zai"),
        Some("glm-5.3-flash")
    );
    assert_eq!(aux_models::provider_vision_default("openai"), None);
    assert!(aux_models::provider_without_vision("kimi-coding-cn"));
    assert!(!aux_models::provider_without_vision("kimi-coding"));
    assert!(aux_models::is_fast_model_task("title_generation"));
    assert!(!aux_models::is_fast_model_task("compression"));
}

#[test]
fn models_dev_mapping_and_builtin_capabilities_match_upstream() {
    assert_eq!(capabilities::models_dev_id_for("xai-oauth"), Some("xai"));
    assert_eq!(
        capabilities::models_dev_id_for("openai-api"),
        Some("openai")
    );
    assert_eq!(capabilities::models_dev_id_for("meta-ai"), Some("meta"));
    assert_eq!(
        capabilities::models_dev_id_for("ai-gateway"),
        Some("vercel")
    );
    assert_eq!(capabilities::models_dev_id_for("gemini"), Some("google"));
    assert_eq!(capabilities::models_dev_id_for("unknown-provider"), None);
    assert_eq!(provider_data::models_dev_id("meta-ai"), Some("meta"));

    let caps = capabilities::model_capabilities("openai", "gpt-6.2-astra").unwrap();
    assert_eq!(
        caps,
        ModelCapabilities {
            supports_tools: true,
            supports_vision: Some(true),
            supports_reasoning: Some(true),
            context_window: 1_050_000,
            max_output_tokens: Some(128_000),
            model_family: "gpt-6",
        }
    );
    // openai-api resolves to the models.dev "openai" row.
    assert_eq!(
        capabilities::model_capabilities("openai-api", "GPT-6.2-Sol").unwrap(),
        caps
    );
    let deepseek = capabilities::model_capabilities("deepseek", "deepseek-flash").unwrap();
    assert_eq!(
        (deepseek.context_window, deepseek.max_output_tokens),
        (1_000_000, Some(384_000))
    );
    assert_eq!(deepseek.supports_vision, Some(true));
    assert_eq!(deepseek.supports_reasoning, Some(true));
    assert_eq!(deepseek.model_family, "deepseek-flash");
    assert!(capabilities::model_capabilities("deepseek", "deepseek-v4-pro").is_none());
    assert!(capabilities::model_capabilities("unknown", "model").is_none(),);
    assert_eq!(
        context_lengths::builtin_model_context_length("deepseek", "deepseek-v4.1-flash"),
        Some(1_000_000)
    );

    let metadata: &BuiltinModelMetadata =
        capabilities::builtin_model_metadata("openai", "gpt-6-astra").unwrap();
    assert_eq!(metadata.context_window, 1_050_000);
    assert_eq!(metadata.max_output, Some(128_000));
    assert!(metadata.tool_call && metadata.reasoning);
    assert!(capabilities::relay_vision_marker_has_vision(
        "opencode-go",
        "deepseek-v4-flash-vision-exp"
    ));
    assert!(!capabilities::relay_vision_marker_has_vision(
        "deepseek",
        "deepseek-v4-flash-vision-exp"
    ));
}

#[test]
fn openrouter_schema_capability_parsing_matches_upstream() {
    let with_reasoning = json!({
        "supported_parameters": ["tools", "reasoning"],
        "reasoning": {"mandatory": true, "supported_efforts": ["High", "medium", "high", " "]},
    });
    let caps = capabilities::parse_reasoning_capabilities(&with_reasoning).unwrap();
    assert_eq!(caps.supports_reasoning, Some(true));
    assert_eq!(
        caps.supported_efforts,
        Some(vec!["high".to_owned(), "medium".to_owned()])
    );
    assert!(caps.mandatory);

    let without = json!({"supported_parameters": ["tools"]});
    let caps = capabilities::parse_reasoning_capabilities(&without).unwrap();
    assert_eq!(caps.supports_reasoning, Some(false));
    assert_eq!(caps.supported_efforts, None);
    assert!(!caps.mandatory);

    assert!(capabilities::parse_reasoning_capabilities(&json!({})).is_none());
    assert!(capabilities::parse_reasoning_capabilities(&json!("bad")).is_none());
    assert!(capabilities::parse_reasoning_capabilities(&json!([])).is_none());

    assert_eq!(
        capabilities::catalog_item_supports_vision(&json!({
            "architecture": {"input_modalities": ["text", "image"]}
        })),
        Some(true)
    );
    assert_eq!(
        capabilities::catalog_item_supports_vision(&json!({
            "architecture": {"input_modalities": ["text"]}
        })),
        Some(false)
    );
    assert_eq!(capabilities::catalog_item_supports_vision(&json!({})), None);
}

#[test]
fn reasoning_effort_vocabularies_clamps_and_gating_match_upstream() {
    use capabilities::*;

    assert_eq!(
        clamp_effort(Some("ultra"), OPENAI_COMPAT_WIRE_EFFORTS, &[]),
        Some("max".to_owned())
    );
    assert_eq!(
        clamp_effort(Some("xhigh"), &["low", "medium", "high", "max"], &[]),
        Some("high".to_owned())
    );
    assert_eq!(
        clamp_effort(Some("minimal"), &["low", "medium"], &[]),
        Some("low".to_owned())
    );
    assert_eq!(
        clamp_effort(Some("minimal"), &["none", "low", "high"], &[]),
        Some("low".to_owned())
    );
    assert_eq!(
        clamp_effort(Some("none"), &["none", "low", "high"], &[]),
        Some("none".to_owned())
    );
    assert_eq!(
        clamp_effort(Some("turbo-9000"), &["low", "high"], &[]),
        Some("turbo-9000".to_owned())
    );
    assert_eq!(
        clamp_effort(Some("ultra"), &[], &[]),
        Some("ultra".to_owned())
    );
    assert_eq!(clamp_effort(Some(""), &["low"], &[]), Some(String::new()));
    assert_eq!(clamp_effort(None, &["low"], &[]), None);
    assert_eq!(
        clamp_effort(Some("medium"), KIMI_K3_EFFORTS, KIMI_K3_OVERRIDES),
        Some("high".to_owned())
    );
    assert_eq!(
        clamp_effort(Some("xhigh"), KIMI_K3_EFFORTS, KIMI_K3_OVERRIDES),
        Some("max".to_owned())
    );
    assert_eq!(
        clamp_effort(Some("medium"), &["low", "high"], &[("medium", "max")]),
        Some("low".to_owned())
    );
    for set in [
        OPENAI_COMPAT_WIRE_EFFORTS,
        CODEX_GPT56_EFFORTS,
        CODEX_LEGACY_EFFORTS,
        CODEX_ASTRA_EFFORTS,
        XAI_GROK46_EFFORTS,
        ACTUAL_RELAY_EFFORTS,
        KIMI_K3_EFFORTS,
        KIMI_K2_EFFORTS,
        OX_ALPHA_EFFORTS,
        TOKENHUB_EFFORTS,
        GLM52_EFFORTS,
        DEEPSEEK_V4_EFFORTS,
        OLLAMA_CLOUD_EFFORTS,
        META_AI_EFFORTS,
    ] {
        assert!(!set.contains(&"ultra"));
        let mut prev = -1i32;
        for level in EFFORT_LADDER.iter().filter(|level| **level != "none") {
            let out = clamp_effort(Some(level), set, &[]).unwrap();
            let rank = EFFORT_LADDER.iter().position(|l| *l == out).unwrap() as i32;
            assert!(rank >= prev, "{set:?} {level} -> {out}");
            prev = rank;
        }
    }

    assert_eq!(tokenhub_effort(None), "high");
    assert_eq!(tokenhub_effort(Some("low")), "low");
    assert_eq!(tokenhub_effort(Some("medium")), "medium");
    assert_eq!(tokenhub_effort(Some("xhigh")), "high");

    assert_eq!(codex_supported_efforts("gpt-5.6"), CODEX_GPT56_EFFORTS);
    assert_eq!(
        codex_supported_efforts("gpt-5.6-codex"),
        CODEX_GPT56_EFFORTS
    );
    assert_eq!(codex_supported_efforts("gpt-5.5"), CODEX_LEGACY_EFFORTS);
    assert_eq!(codex_supported_efforts("o5-pro"), CODEX_LEGACY_EFFORTS);
    assert_eq!(codex_supported_efforts("gpt-6-astra"), CODEX_ASTRA_EFFORTS);
    assert_eq!(
        codex_supported_efforts("openai/gpt-6.2-sol"),
        CODEX_ASTRA_EFFORTS
    );
    assert_eq!(codex_supported_efforts("gpt-6.1-sol"), CODEX_ASTRA_EFFORTS);
    assert_eq!(
        codex_supported_efforts("gpt-daybreak-blue-latest-900k"),
        CODEX_GPT56_EFFORTS
    );

    for model in [
        "k3",
        "kimi-k3",
        "kimi-k3-cot",
        "moonshotai/kimi-k3",
        "k3-256k",
    ] {
        assert_eq!(kimi_supported_efforts(model), KIMI_K3_EFFORTS, "{model}");
    }
    for model in [
        "kimi-k2.6",
        "moonshotai/kimi-k2-0905",
        "kimi-latest",
        "mk3000",
    ] {
        assert_eq!(kimi_supported_efforts(model), KIMI_K2_EFFORTS, "{model}");
    }

    assert!(grok_supports_reasoning_effort("grok-4.6"));
    assert!(grok_supports_reasoning_effort("x-ai/grok-4.5"));
    assert!(grok_supports_reasoning_effort("grok-4.20-multi-agent-0309"));
    assert!(!grok_supports_reasoning_effort("grok-4.20-0309-reasoning"));
    assert!(!grok_supports_reasoning_effort("grok-4"));
    assert!(is_grok_46_family("x-ai/grok-4.6"));
    assert!(is_grok_46_family("grok-4.6-preview"));
    assert!(!is_grok_46_family("grok-4.5"));
    assert_eq!(xai_supported_efforts("grok-4.6"), XAI_GROK46_EFFORTS);
    assert_eq!(xai_supported_efforts("grok-4.3"), XAI_LEGACY_EFFORTS);

    assert!(openai_model_rejects_reasoning("gpt-4o"));
    assert!(openai_model_rejects_reasoning("gpt-4.1"));
    assert!(openai_model_rejects_reasoning("openai/gpt-4"));
    assert!(openai_model_rejects_reasoning("ft:gpt-4o:org::id"));
    assert!(openai_model_rejects_reasoning("chatgpt-4o-latest"));
    assert!(!openai_model_rejects_reasoning("gpt-5.4"));
    assert!(!openai_model_rejects_reasoning("gpt-40"));
    assert!(!openai_model_rejects_reasoning("o3"));

    for model in [
        "claude-opus-4-8",
        "claude-opus-5",
        "claude-opus-5-5",
        "claude-opus-5.5",
        "anthropic/claude-opus-5.5-20260601",
        "claude-fable-5-2",
        "claude-mythos-5-2",
    ] {
        assert!(is_anthropic_fast_mode_model(model), "{model}");
    }
    for model in [
        "claude-opus-4-7",
        "claude-opus-4-6",
        "claude-sonnet-5",
        "grok-4.6",
    ] {
        assert!(!is_anthropic_fast_mode_model(model), "{model}");
    }

    assert!(deepseek_model_supports_thinking("deepseek-v4-pro"));
    assert!(deepseek_model_supports_thinking("DEEPSEEK-V4-FLASH"));
    assert!(deepseek_model_supports_thinking("deepseek-flash"));
    assert!(!deepseek_model_supports_thinking("deepseek-v3-0324"));
    assert!(!deepseek_model_supports_thinking("deepseek-unknown"));
    assert!(!deepseek_model_supports_thinking(""));
    assert!(opencode_deepseek_supports_thinking(
        "deepseek/deepseek-reasoner"
    ));
    assert!(opencode_deepseek_supports_thinking("deepseek-flash"));

    assert!(glm_model_supports_thinking("glm-4.5"));
    assert!(glm_model_supports_thinking("glm-4.6"));
    assert!(glm_model_supports_thinking("glm-5"));
    assert!(glm_model_supports_thinking("glm-5.2"));
    assert!(!glm_model_supports_thinking("glm-4.4"));
    assert!(!glm_model_supports_thinking("other"));
    assert!(glm_has_token("fireworks/glm-5p2", GLM_5_2_TOKENS));
    assert!(glm_has_token("glm-5p3", GLM_5_3_TOKENS));
}

#[test]
fn lmstudio_reasoning_option_clamping_matches_upstream() {
    use capabilities::*;

    let ladder = [
        ("minimal", 0),
        ("low", 1),
        ("medium", 2),
        ("high", 3),
        ("xhigh", 4),
    ];
    let mut prev = None;
    for (effort, rank) in ladder {
        let resolved = resolve_lmstudio_effort(None, Some(effort), None).unwrap();
        assert_eq!(resolved, effort);
        if let Some(last) = prev {
            assert!(rank >= last);
        }
        prev = Some(rank);
    }
    assert_eq!(
        resolve_lmstudio_effort(None, None, None),
        Some("medium".to_owned())
    );
    assert_eq!(
        resolve_lmstudio_effort(Some(false), None, None),
        Some("none".to_owned())
    );
    assert_eq!(
        resolve_lmstudio_effort(None, Some("on"), None),
        Some("medium".to_owned())
    );
    assert_eq!(
        resolve_lmstudio_effort(None, Some("off"), None),
        Some("none".to_owned())
    );
    assert_eq!(
        resolve_lmstudio_effort(None, Some("max"), None),
        Some("xhigh".to_owned())
    );
    assert_eq!(
        resolve_lmstudio_effort(None, Some("ultra"), None),
        Some("xhigh".to_owned())
    );
    for effort in ["max", "ultra"] {
        let short = vec!["off".to_owned(), "minimal".to_owned(), "low".to_owned()];
        assert_eq!(
            resolve_lmstudio_effort(None, Some(effort), Some(&short)),
            None
        );
        let full = vec![
            "low".to_owned(),
            "medium".to_owned(),
            "high".to_owned(),
            "xhigh".to_owned(),
        ];
        assert_eq!(
            resolve_lmstudio_effort(None, Some(effort), Some(&full)),
            Some("xhigh".to_owned())
        );
    }
    let max_only = vec!["max".to_owned()];
    assert_eq!(
        resolve_lmstudio_effort(None, Some("max"), Some(&max_only)),
        None
    );
    let toggle = vec!["off".to_owned(), "on".to_owned()];
    assert_eq!(
        resolve_lmstudio_effort(None, None, Some(&toggle)),
        Some("medium".to_owned())
    );
    assert_eq!(
        resolve_lmstudio_effort(Some(false), None, Some(&toggle)),
        Some("none".to_owned())
    );
}

#[test]
fn context_length_defaults_and_matching_match_upstream() {
    use context_lengths::*;

    assert_eq!(DEFAULT_FALLBACK_CONTEXT, 256_000);
    assert_eq!(MINIMUM_CONTEXT_LENGTH, 64_000);
    assert_eq!(CONTEXT_PROBE_TIERS[0], DEFAULT_FALLBACK_CONTEXT);

    for model in ["claude-haiku-5-5", "claude-haiku-5.5", "claude-haiku-5"] {
        assert_eq!(
            lookup_default_context_length(model),
            Some(1_000_000),
            "{model}"
        );
    }
    for model in [
        "claude-haiku-4-5",
        "claude-haiku-4-5-20251001",
        "claude-3-5-haiku-20241022",
    ] {
        assert_eq!(
            lookup_default_context_length(model),
            Some(200_000),
            "{model}"
        );
    }
    for mythos in [
        "claude-mythos-5-2",
        "claude-mythos-5",
        "anthropic/claude-mythos-5.2",
    ] {
        assert_eq!(
            lookup_default_context_length(mythos),
            Some(1_000_000),
            "{mythos}"
        );
    }
    assert_eq!(lookup_default_context_length("gpt-5.6"), Some(1_050_000));
    assert_eq!(lookup_default_context_length("gpt-5.4-mini"), Some(400_000));
    assert_eq!(lookup_default_context_length("gpt-5.4-nano"), Some(400_000));
    assert_eq!(lookup_default_context_length("gpt-5"), Some(400_000));
    assert_eq!(lookup_default_context_length("grok-4.20"), Some(1_000_000));
    assert_eq!(lookup_default_context_length("grok-4.7"), Some(500_000));
    assert_eq!(lookup_default_context_length("grok-4.6"), Some(500_000));
    assert_eq!(lookup_default_context_length("glm-5.3"), Some(1_048_576));
    assert_eq!(
        lookup_default_context_length("glm-5.3-flashx"),
        Some(1_048_576)
    );
    assert_eq!(
        lookup_default_context_length("z-ai/glm-5.3:thinking"),
        Some(1_048_576)
    );
    assert_eq!(lookup_default_context_length("solar-mini4"), Some(524_288));
    assert_eq!(
        lookup_default_context_length("deepseek-flash"),
        Some(1_000_000)
    );
    assert_eq!(
        lookup_default_context_length("deepseek-unknown"),
        Some(128_000)
    );
    assert_eq!(lookup_default_context_length("totally-unknown-model"), None);

    // Version separators normalize both sides (relay slug z-ai-glm-5-3 hits glm-5.3).
    assert_eq!(
        lookup_default_context_length("z-ai-glm-5-3"),
        Some(1_048_576)
    );
    // Longest key wins: gpt-5.4-mini beats gpt-5; specific snapshot beats catch-all.
    assert_eq!(
        lookup_default_context_length("gpt-5.4-mini-2026"),
        Some(400_000)
    );

    assert_eq!(
        longest_key_match(DEFAULT_CONTEXT_LENGTHS, "zai-org/glm-5-tee").map(|(_, v)| v),
        Some(204_800)
    );
    for model in [
        "solar-mini4",
        "solar-mini4-preview",
        "upstage/solar-mini4",
        "solar-pro4",
        "solar-pro4-260806",
        "solar-pro4-quant",
        "solar-mini12",
        "solar-foo",
    ] {
        assert_eq!(
            lookup_default_context_length(model),
            Some(524_288),
            "{model}"
        );
    }
    for (variant, bare) in [
        ("solar-mini-250422", "solar-mini"),
        ("upstage/solar-mini", "solar-mini"),
        ("solar-pro2-251215", "solar-pro2"),
        ("solar-pro3-260323", "solar-pro3"),
        ("upstage/solar-pro-3", "solar-pro3"),
        ("solar-pro3.1", "solar-pro3"),
        ("solar-open2@q4_k_m", "solar-open2"),
    ] {
        assert_eq!(
            lookup_default_context_length(variant),
            lookup_default_context_length(bare),
            "{variant} vs {bare}"
        );
    }
    assert_eq!(lookup_default_context_length("solar-mini"), Some(32_768));
    assert!(lookup_default_context_length("solar-mini").unwrap() < MINIMUM_CONTEXT_LENGTH);
    for model in [
        "ft:solar-news-correction",
        "acme-solar-foo",
        "upstage/solar-10.7b-instruct",
    ] {
        assert_ne!(
            lookup_default_context_length(model),
            Some(524_288),
            "{model}"
        );
    }
    assert!(catalog_key_matches("solar-foo", "solar-foo"));
    assert!(!catalog_key_matches("solar-foo", "solar-foo2"));
}

#[test]
fn endpoint_scoped_codex_and_bedrock_context_tables_match_upstream() {
    use context_lengths::*;

    for base_url in [
        "https://api.kimi.com/coding",
        "https://API.KIMI.COM/coding/",
        "https://api.kimi.com:443/coding",
        "https://api.kimi.com/coding/v1",
    ] {
        for model in ["k3", "kimi-k3", "kimi-k3-cot"] {
            assert_eq!(
                endpoint_scoped_context_length(model, base_url),
                Some(1_048_576),
                "{model} @ {base_url}"
            );
            assert_eq!(
                get_model_context_length(model, "kimi-coding", base_url, None),
                1_048_576
            );
        }
    }
    for base_url in [
        "http://api.kimi.com/coding",
        "https://api.kimi.com:8443/coding",
        "https://api.kimi.com/coding/../other",
        "https://api.kimi.com/codingevil",
        "https://example.invalid/coding",
        "https://[api.kimi.com/coding",
        "https://api.moonshot.ai/v1",
    ] {
        assert_eq!(
            endpoint_scoped_context_length("k3", base_url),
            None,
            "{base_url}"
        );
        // Named slugs still hit the global table off-endpoint.
        assert_eq!(
            get_model_context_length("kimi-k3", "kimi-coding", base_url, None),
            1_048_576
        );
    }
    assert_eq!(
        endpoint_scoped_context_length(
            "deepseek-ai/deepseek-v4-pro",
            "https://integrate.api.nvidia.com/v1"
        ),
        Some(262_144)
    );

    assert_eq!(
        get_model_context_length("", "", "", None),
        DEFAULT_FALLBACK_CONTEXT
    );
    assert_eq!(
        get_model_context_length("anything", "custom", "", Some(123_456)),
        123_456
    );
    assert_eq!(
        get_model_context_length("totally-unknown", "custom", "", None),
        DEFAULT_FALLBACK_CONTEXT
    );
    assert_eq!(
        get_model_context_length(
            "claude-haiku-5-5",
            "custom",
            "https://relay.example/v1",
            None
        ),
        1_000_000
    );
    assert_ne!(
        get_model_context_length("k3", "kimi-coding", "https://api.moonshot.ai/v1", None),
        1_048_576
    );
    assert_eq!(
        get_model_context_length("local:gpt-5.4", "custom", "", None),
        1_050_000
    );
    assert_eq!(
        get_model_context_length("qwen:0.5b", "custom", "", None),
        131_072
    );
    assert_eq!(
        get_model_context_length("x-ai/grok-4.6:nitro", "openrouter", "", None),
        500_000
    );
    assert_eq!(
        openrouter_variant_base("x-ai/grok-4.6:nitro"),
        Some("x-ai/grok-4.6")
    );
    assert_eq!(openrouter_variant_base("x-ai/grok-4.6:free"), None);
    assert_eq!(
        strip_openrouter_routing_variant("x-ai/grok-4.6:nitro", "", "openrouter"),
        "x-ai/grok-4.6"
    );
    assert_eq!(
        strip_openrouter_routing_variant("x-ai/grok-4.6:free", "", "openrouter"),
        "x-ai/grok-4.6:free"
    );
    assert_eq!(
        strip_openrouter_routing_variant("x-ai/grok-4.6:nitro", "", "deepseek"),
        "x-ai/grok-4.6:nitro"
    );

    assert_eq!(
        strip_codex_context_variant_suffix("openai/gpt-6-sol-900k"),
        "openai/gpt-6-sol"
    );
    assert_eq!(
        strip_codex_context_variant_suffix("gpt-5.5-900k"),
        "gpt-5.5-900k"
    );
    assert!(is_codex_900k_base("gpt-6-sol"));
    assert!(is_codex_900k_base("gpt-5.6-sol-2026-07-09"));
    assert!(!is_codex_900k_base("gpt-5.5"));
    assert!(!is_codex_900k_base("gpt-6-sol-900k"));
    assert!(is_codex_context_variant("gpt-6-sol-900k"));
    assert!(!is_codex_context_variant("gpt-5.5-900k"));
    assert!(has_codex_context_variant("gpt-5.4"));
    assert_eq!(codex_oauth_context_length("gpt-6-sol", None), Some(272_000));
    assert_eq!(
        codex_oauth_context_length("gpt-6.2-sol", None),
        Some(500_000)
    );
    assert_eq!(
        codex_oauth_context_length("gpt-6-sol-900k", None),
        Some(900_000)
    );
    assert_eq!(
        codex_oauth_context_length("gpt-6-sol-900k", Some(600_000)),
        Some(600_000)
    );
    assert_eq!(
        codex_oauth_context_length("gpt-5.3-codex-spark", None),
        Some(128_000)
    );
    assert_eq!(
        get_model_context_length("gpt-6-sol", "openai-codex", "", None),
        272_000
    );
    assert_eq!(
        get_model_context_length("gpt-6-sol-900k", "openai-codex", "", None),
        900_000
    );

    for scope in ["", "us.", "global."] {
        assert_eq!(
            bedrock_static_context_length(&format!("{scope}anthropic.claude-haiku-5-5")),
            Some(1_000_000)
        );
        assert_eq!(
            bedrock_static_context_length(&format!("{scope}anthropic.claude-mythos-5-2")),
            Some(1_000_000)
        );
    }
    assert_eq!(
        bedrock_static_context_length("us.anthropic.claude-sonnet-4-6"),
        Some(1_000_000)
    );
    assert_eq!(
        bedrock_static_context_length("us.anthropic.claude-sonnet-4-5-20250929-v1:0"),
        Some(200_000)
    );
    assert_eq!(
        bedrock_static_context_length("us.amazon.nova-pro-v1:0"),
        Some(300_000)
    );
    assert_eq!(
        bedrock_static_context_length("deepseek.v3.2"),
        Some(128_000)
    );
    assert_eq!(
        bedrock_static_context_length("openai.gpt-6.1-sol"),
        Some(1_000_000)
    );
    assert_eq!(
        bedrock_static_context_length("openai.gpt-6-astra"),
        Some(1_050_000)
    );
    assert_eq!(bedrock_static_context_length("something-unknown"), None);
    assert_eq!(
        get_bedrock_context_length("something-unknown", None),
        128_000
    );
    assert_eq!(
        get_bedrock_context_length("something-unknown", Some(999_999)),
        999_999
    );
    assert_eq!(
        get_model_context_length("us.anthropic.claude-sonnet-5", "bedrock", "", None),
        1_000_000
    );
}

#[test]
fn model_name_normalization_matches_upstream() {
    use model_normalize::*;

    for (model, expected) in [
        ("minimax-m2.7", "minimax-m2.7"),
        ("glm-4.5", "glm-4.5"),
        ("kimi-k2.5", "kimi-k2.5"),
    ] {
        assert_eq!(normalize_model_for_provider(model, "opencode-go"), expected);
    }
    assert_eq!(
        normalize_model_for_provider("openai/gpt-5.4", "openai-codex"),
        "gpt-5.4"
    );
    assert_eq!(
        normalize_model_for_provider("deepseek-v4-pro", "deepseek"),
        "deepseek-v4-pro"
    );
    assert_eq!(
        normalize_model_for_provider("deepseek-flash", "deepseek"),
        "deepseek-flash"
    );
    assert_eq!(
        normalize_model_for_provider("deepseek-reasoner", "deepseek"),
        "deepseek-flash"
    );
    for model in [
        "deepseek-v4.1-flash",
        "deepseek-v4-flash-0731",
        "deepseek-r1",
        "deepseek-next-preview",
        "my-fine-tune",
    ] {
        assert_eq!(normalize_model_for_provider(model, "deepseek"), model);
    }
    for (model, expected) in [
        (
            "nemotron-3-ultra-550b-a55b",
            "nvidia/nemotron-3-ultra-550b-a55b",
        ),
        (
            "nemotron-3-super-120b-a12b",
            "nvidia/nemotron-3-super-120b-a12b",
        ),
        (
            "nemotron-3-nano-omni-30b-a3b-reasoning",
            "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning",
        ),
        ("glm-5.2", "z-ai/glm-5.2"),
    ] {
        assert_eq!(normalize_model_for_provider(model, "nvidia"), expected);
    }
    for model in [
        "nvidia/nemotron-3-ultra-550b-a55b",
        "z-ai/glm-5.2",
        "my-local-nim-container",
    ] {
        assert_eq!(normalize_model_for_provider(model, "nvidia"), model);
    }
    assert_eq!(
        normalize_model_for_provider("my-model", "custom"),
        "my-model"
    );
    assert_eq!(
        normalize_model_for_provider("claude-sonnet-4.6", "openrouter"),
        "anthropic/claude-sonnet-4.6"
    );
    for (model, provider, expected) in [
        ("openai:gpt-5.4", "openai-codex", "gpt-5.4"),
        ("zai:glm-5.1", "zai", "glm-5.1"),
        ("custom:qwen3:8b", "custom", "qwen3:8b"),
    ] {
        assert_eq!(normalize_model_for_provider(model, provider), expected);
    }
    for (model, provider) in [
        ("qwen3:8b", "custom"),
        ("anthropic:claude-x", "openai-codex"),
    ] {
        assert_eq!(normalize_model_for_provider(model, provider), model);
    }
    assert_eq!(normalize_model_for_provider("", "deepseek"), "");
    assert_eq!(
        normalize_model_for_provider("claude-sonnet-4.6", "anthropic"),
        "claude-sonnet-4-6"
    );
    assert_eq!(
        normalize_model_for_provider("Xiaomi/MiMo-V2.5-Pro", "xiaomi"),
        "mimo-v2.5-pro"
    );
    assert_eq!(
        detect_vendor("claude-sonnet-4.6"),
        Some("anthropic".to_owned())
    );
    assert_eq!(detect_vendor("openai/gpt-5.4"), Some("openai".to_owned()));
    assert_eq!(detect_vendor("qwen3.5-plus"), Some("qwen".to_owned()));
    assert_eq!(detect_vendor("unknown-model"), None);
}

#[test]
fn native_provider_descriptors_expose_env_override_and_transport_flags() {
    let gemini = provider_data::provider_data("gemini").unwrap();
    assert_eq!(gemini.base_url_env_var, Some("GEMINI_BASE_URL"));
    assert!(gemini.replays_tool_call_signatures);
    assert!(gemini.strict_client);
    assert_eq!(gemini.registry_after, Some("lmstudio"));

    assert_eq!(
        provider_data::provider_data("bedrock")
            .unwrap()
            .base_url_env_var,
        Some("BEDROCK_BASE_URL")
    );
    assert_eq!(
        provider_data::provider_data("azure-foundry")
            .unwrap()
            .base_url_env_var,
        Some("AZURE_FOUNDRY_BASE_URL")
    );
    let solstice = provider_data::provider_data("solstice").unwrap();
    assert_eq!(solstice.registry_after, Some("router.com"));
    assert_eq!(solstice.picker_after, Some("router"));
}
