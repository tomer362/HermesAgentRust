use super::*;
use hermes_config::model::ModelConfig;

fn providers(yaml: &str) -> CustomProviders {
    ModelConfig::parse(yaml).unwrap().custom_providers
}

#[test]
fn auto_tier_follows_session_pace() {
    assert_eq!(auto_cache_ttl_for_source(Some("cli")), CacheTtl::OneHour);
    assert_eq!(
        auto_cache_ttl_for_source(Some("telegram")),
        CacheTtl::OneHour
    );
    assert_eq!(auto_cache_ttl_for_source(None), CacheTtl::OneHour);
    for source in MACHINE_PACED_SOURCES {
        assert_eq!(
            auto_cache_ttl_for_source(Some(source)),
            CacheTtl::FiveMinutes,
            "{source}"
        );
        assert!(is_machine_paced_source(Some(source)));
    }
    assert!(!is_machine_paced_source(Some("api_server_x")));
    assert!(is_machine_paced_source(Some(" API_SERVER ")));
    assert_eq!(
        auto_start_cache_ttl(Some("cli")),
        (CacheTtl::FiveMinutes, true)
    );
    assert_eq!(
        auto_start_cache_ttl(Some("cron")),
        (CacheTtl::FiveMinutes, false)
    );
}

#[test]
fn route_names_include_configured_and_url_inferred_profiles() {
    assert_eq!(
        route_names(Some("custom"), "https://openrouter.ai/api/v1"),
        vec!["custom".to_owned(), "openrouter".to_owned()]
    );
    assert_eq!(
        route_names(Some("claude"), "https://api.anthropic.com"),
        vec!["claude".to_owned(), "anthropic".to_owned()]
    );
    assert_eq!(
        route_names(Some("nous"), "https://inference-api.nousresearch.com/v1"),
        vec!["nous".to_owned()]
    );
}

#[test]
fn route_ceiling_prefers_named_override_then_profile_data() {
    let ceilings = ceiling_map(&[("anthropic", Some(CacheTtl::FiveMinutes))]);
    assert_eq!(
        route_ttl_ceiling(Some("custom"), "https://api.anthropic.com", &ceilings),
        Some(CacheTtl::FiveMinutes)
    );
    assert_eq!(
        route_ttl_ceiling(
            Some("nous"),
            "https://inference-api.nousresearch.com/v1",
            &ceilings
        ),
        Some(CacheTtl::OneHour)
    );
    let invalid = ceiling_map(&[("nous", None)]);
    assert_eq!(
        route_ttl_ceiling(
            Some("nous"),
            "https://inference-api.nousresearch.com/v1",
            &invalid
        ),
        None
    );
}

#[test]
fn effective_ttl_clamps_qwen_alibaba_bedrock_and_measured_routes() {
    let none = CacheTtlCeilings::new();
    let effective = |ttl, provider: Option<&str>, model: &str, base: &str, auto| {
        effective_cache_ttl(ttl, provider, model, base, auto, &none)
    };
    assert_eq!(
        effective(
            CacheTtl::FiveMinutes,
            Some("anthropic"),
            "claude",
            "",
            false
        ),
        CacheTtl::FiveMinutes
    );
    assert_eq!(
        effective(CacheTtl::Disabled, Some("anthropic"), "claude", "", false),
        CacheTtl::Disabled
    );
    assert_eq!(
        effective(CacheTtl::OneHour, Some("bedrock"), "claude", "", true),
        CacheTtl::FiveMinutes
    );
    assert_eq!(
        effective(CacheTtl::OneHour, Some("bedrock"), "claude", "", false),
        CacheTtl::OneHour
    );
    assert_eq!(
        effective(
            CacheTtl::OneHour,
            Some("anthropic"),
            "qwen3-coder",
            "",
            false
        ),
        CacheTtl::FiveMinutes
    );
    assert_eq!(
        effective(CacheTtl::OneHour, Some("alibaba"), "glm", "", false),
        CacheTtl::FiveMinutes
    );
    assert_eq!(
        effective(
            CacheTtl::OneHour,
            Some("opencode-go"),
            "qwen3.6-plus",
            "",
            false
        ),
        CacheTtl::OneHour
    );
    assert_eq!(
        effective(
            CacheTtl::OneHour,
            Some("opencode-go"),
            "minimax-m2.5",
            "",
            false
        ),
        CacheTtl::FiveMinutes
    );
    assert_eq!(
        effective(
            CacheTtl::OneHour,
            Some("nous"),
            "qwen/qwen3.7-max",
            "https://inference-api.nousresearch.com/v1",
            false
        ),
        CacheTtl::OneHour
    );
    let ceilings = ceiling_map(&[("nous", Some(CacheTtl::FiveMinutes))]);
    assert_eq!(
        effective_cache_ttl(
            CacheTtl::OneHour,
            Some("nous"),
            "qwen/qwen3.7-max",
            "https://inference-api.nousresearch.com/v1",
            false,
            &ceilings
        ),
        CacheTtl::FiveMinutes
    );
}

#[test]
fn custom_provider_model_capabilities_match_normalized_route_and_exact_model() {
    let custom = providers(
        "providers:\n  anthropic-proxy:\n    api: https://gateway.example.com/anthropic/\n    models:\n      fable: {prompt_caching: true}\n      disabled: {prompt_caching: false}\n      invalid: {prompt_caching: 'true'}\n",
    );
    assert_eq!(
        custom.prompt_caching("fable", "https://gateway.example.com/anthropic"),
        Some(true)
    );
    assert_eq!(
        custom.prompt_caching("fable", "HTTPS://Gateway.Example.COM/anthropic"),
        Some(true)
    );
    assert_eq!(
        custom.prompt_caching("disabled", "https://gateway.example.com/anthropic"),
        Some(false)
    );
    assert_eq!(
        custom.prompt_caching("invalid", "https://gateway.example.com/anthropic"),
        None
    );
    assert_eq!(
        custom.prompt_caching("opus", "https://gateway.example.com/anthropic"),
        None
    );
    assert_eq!(
        custom.prompt_caching("fable", "https://other.example.com/anthropic"),
        None
    );
}

fn policy(
    setting: CacheTtl,
    provider: Option<&str>,
    base_url: &str,
    model: &str,
    api_mode: ApiMode,
    custom: Option<&CustomProviders>,
) -> CachePolicyDecision {
    let ceilings = CacheTtlCeilings::new();
    resolve_cache_policy(CachePolicyInput {
        setting,
        auto: setting == CacheTtl::Auto,
        provider,
        base_url,
        model,
        api_mode,
        route_ceilings: &ceilings,
        custom_providers: custom,
    })
}

#[test]
fn explicit_custom_capability_wins_over_bare_model_guesses() {
    let custom = providers(
        "custom_providers:\n  - name: anthropic-proxy\n    base_url: https://gateway.example.com/anthropic\n    models:\n      fable: {prompt_caching: true}\n      claude-fable-5: {prompt_caching: false}\n",
    );
    let enabled = policy(
        CacheTtl::FiveMinutes,
        Some("custom:anthropic-proxy"),
        "https://gateway.example.com/anthropic",
        "fable",
        ApiMode::AnthropicMessages,
        Some(&custom),
    );
    assert!(enabled.enabled && enabled.native_layout);
    let disabled = policy(
        CacheTtl::FiveMinutes,
        Some("custom:anthropic-proxy"),
        "https://gateway.example.com/anthropic",
        "claude-fable-5",
        ApiMode::AnthropicMessages,
        Some(&custom),
    );
    assert!(!disabled.enabled);
    // Operator disable beats an explicit true capability.
    let off = policy(
        CacheTtl::Disabled,
        Some("custom:anthropic-proxy"),
        "https://gateway.example.com/anthropic",
        "fable",
        ApiMode::AnthropicMessages,
        Some(&custom),
    );
    assert!(!off.enabled);
}

#[test]
fn provider_name_and_host_drive_cache_policy() {
    assert!(
        policy(
            CacheTtl::Auto,
            Some("anthropic"),
            "https://proxy.example/anthropic",
            "custom-model",
            ApiMode::AnthropicMessages,
            None
        )
        .enabled
    );
    let m3 = policy(
        CacheTtl::Auto,
        Some("minimax"),
        "https://api.minimax.io/anthropic",
        "MiniMax-M3",
        ApiMode::AnthropicMessages,
        None,
    );
    assert!(!m3.enabled);
    let m2 = policy(
        CacheTtl::Auto,
        Some("minimax"),
        "https://api.minimax.io/anthropic",
        "MiniMax-M2.5",
        ApiMode::AnthropicMessages,
        None,
    );
    assert!(m2.enabled);
    let qwen = policy(
        CacheTtl::OneHour,
        Some("opencode-go"),
        "https://opencode.ai/zen/go/v1",
        "qwen3.6-plus",
        ApiMode::ChatCompletions,
        None,
    );
    assert!(qwen.enabled && !qwen.native_layout);
    assert_eq!(qwen.ttl, CacheTtl::OneHour);
}

#[test]
fn stable_prefix_registry_splits_only_proper_prefixes_with_nonblank_tail() {
    let _guard = super::registry_test_lock();
    clear_stable_prefixes();
    register_stable_prefix("scaffold");
    assert_eq!(
        find_stable_prefix("scaffold volatile").as_deref(),
        Some("scaffold")
    );
    assert_eq!(find_stable_prefix("scaffold"), None);
    assert_eq!(find_stable_prefix("scaffold   "), None);
    assert_eq!(find_stable_prefix("other"), None);
    register_stable_prefix("scaffold extended");
    assert_eq!(
        find_stable_prefix("scaffold extended tail").as_deref(),
        Some("scaffold extended")
    );
    // Longest wins.
    assert_eq!(
        find_stable_prefix("scaffold extended tail").as_deref(),
        Some("scaffold extended")
    );
}

#[test]
fn stable_prefix_registry_evicts_lru_and_keeps_oversized_newest() {
    let _guard = super::registry_test_lock();
    clear_stable_prefixes();
    for index in 0..MAX_PREFIX_ENTRIES {
        register_stable_prefix(&format!("scaffold-{index} "));
    }
    assert_eq!(
        find_stable_prefix("scaffold-0 volatile").as_deref(),
        Some("scaffold-0 ")
    );
    register_stable_prefix("newcomer ");
    assert_eq!(find_stable_prefix("scaffold-1 volatile"), None);
    assert_eq!(
        find_stable_prefix("newcomer volatile").as_deref(),
        Some("newcomer ")
    );
    clear_stable_prefixes();
    let oversized = "x".repeat(MAX_PREFIX_CHARS + 10);
    register_stable_prefix(&oversized);
    assert_eq!(
        find_stable_prefix(&format!("{oversized}tail")).as_deref(),
        Some(oversized.as_str())
    );
    clear_stable_prefixes();
}
