use super::*;
use serde_json::json;
use tempfile::tempdir;

use crate::oauth::store::ActiveMode;

fn write_profile_env(root: &Path, body: &str) {
    std::fs::write(root.join(".env"), body).unwrap();
}

#[test]
fn chain_merges_legacy_normalizes_aliases_and_preserves_extras() {
    let config = json!({
        "fallback_providers": [
            {
                "provider": "deep-seek",
                "model": " deepseek-chat ",
                "base_url": "https://api.example/v1/",
                "api_mode": "anthropic_messages",
                "label": "kept"
            },
            {"provider": "opencode-zen", "model": "kimi-k3"},
            {"provider": "missing-model"},
            {"provider": "openrouter", "model": "openai/gpt-5"}
        ],
        "fallback_model": {
            "provider": "deepseek",
            "model": "DEEPSEEK-CHAT",
            "base_url": "https://api.example/v1"
        }
    });
    let chain = get_fallback_chain(&config);
    let providers: Vec<&str> = chain.iter().map(|entry| entry.provider.as_str()).collect();
    assert_eq!(providers, ["deep-seek", "opencode-zen", "openrouter"]);
    // Legacy entry duplicates the normalized deepseek route.
    assert_eq!(chain[0].base_url.as_deref(), Some("https://api.example/v1"));
    assert_eq!(chain[0].api_mode.as_deref(), Some("anthropic_messages"));
    assert_eq!(chain[0].raw["label"], "kept");
    assert_eq!(chain[1].identity().0, "opencode");
    assert_eq!(
        normalize_fallback_provider("opencode-zen"),
        normalize_fallback_provider("opencode")
    );
    let values = chain_values(&chain);
    assert_eq!(values[0]["label"], "kept");
    assert_eq!(
        describe_entry(&chain[0]),
        "deepseek-chat  (via deep-seek)  [https://api.example/v1]"
    );
}

#[test]
fn resolve_api_key_prefers_inline_then_key_env() {
    let root = tempdir().unwrap();
    write_profile_env(root.path(), "CUSTOM_KEY=from-dotenv\n");
    let env = ProfileEnv::load(root.path());
    let inline = FallbackEntry::from_value(&json!({
        "provider": "deepseek",
        "model": "deepseek-chat",
        "api_key": " inline-key ",
        "key_env": "CUSTOM_KEY"
    }))
    .unwrap();
    assert_eq!(inline.resolve_api_key(&env).as_deref(), Some("inline-key"));

    let key_env = FallbackEntry::from_value(&json!({
        "provider": "deepseek",
        "model": "deepseek-chat",
        "api_key_env": "CUSTOM_KEY"
    }))
    .unwrap();
    assert_eq!(
        key_env.resolve_api_key(&env).as_deref(),
        Some("from-dotenv")
    );
}

#[test]
fn resolves_builtin_custom_and_oauth_routes() {
    let root = tempdir().unwrap();
    write_profile_env(
        root.path(),
        "DEEPSEEK_API_KEY=sk-deepseek\nDEEPSEEK_BASE_URL=http://127.0.0.1:9/v1/\n",
    );
    std::fs::write(
        root.path().join("config.yaml"),
        "custom_providers:\n  - name: Box\n    base_url: http://127.0.0.1:8/v1\n    api_key: box-key\n",
    )
    .unwrap();
    store::save_provider_state(
        root.path(),
        "xai-oauth",
        &json!({"tokens": {"access_token": "xai-access", "refresh_token": "xai-refresh"}}),
        ActiveMode::Keep,
    )
    .unwrap();
    let env = ProfileEnv::load(root.path());

    let builtin = FallbackEntry::from_value(&json!({
        "provider": "deepseek",
        "model": "deepseek-chat",
        "key_env": "DEEPSEEK_API_KEY"
    }))
    .unwrap();
    let route = resolve_entry_route(root.path(), &builtin, &env).unwrap();
    assert_eq!(route.provider, "deepseek");
    assert_eq!(route.base_url, "http://127.0.0.1:9/v1");
    assert_eq!(route.key, "sk-deepseek");
    assert_eq!(route.model.as_deref(), Some("deepseek-chat"));
    assert_eq!(route.mode, ApiMode::ChatCompletions);

    let custom = FallbackEntry::from_value(&json!({
        "provider": "Box",
        "model": "box-model",
        "api_mode": "anthropic_messages"
    }))
    .unwrap();
    let route = resolve_entry_route(root.path(), &custom, &env).unwrap();
    assert_eq!(route.provider, "Box");
    assert_eq!(route.base_url, "http://127.0.0.1:8/v1");
    assert_eq!(route.key, "box-key");
    assert_eq!(route.mode, ApiMode::AnthropicMessages);
    assert_eq!(route.pool_key, "custom:box");

    let xai = FallbackEntry::from_value(&json!({
        "provider": "xai-oauth",
        "model": "grok-4"
    }))
    .unwrap();
    let route = resolve_entry_route(root.path(), &xai, &env).unwrap();
    assert_eq!(route.provider, "xai-oauth");
    assert_eq!(route.key, "xai-access");
    assert_eq!(route.base_url, crate::oauth::xai::DEFAULT_BASE_URL);
    assert_eq!(route.mode, ApiMode::CodexResponses);

    let missing = FallbackEntry::from_value(&json!({
        "provider": "openrouter",
        "model": "openai/gpt-5"
    }))
    .unwrap();
    let error = resolve_entry_route(root.path(), &missing, &env).unwrap_err();
    assert_eq!(error, "No usable credentials found for openrouter.");

    let unknown = FallbackEntry::from_value(&json!({
        "provider": "nowhere",
        "model": "m"
    }))
    .unwrap();
    let error = resolve_entry_route(root.path(), &unknown, &env).unwrap_err();
    assert!(error.starts_with("Unknown provider 'nowhere'."), "{error}");
}

#[test]
fn first_usable_fallback_skips_unknown_and_unauthenticated_entries() {
    let root = tempdir().unwrap();
    write_profile_env(root.path(), "DEEPSEEK_API_KEY=sk-deepseek\n");
    let config = json!({
        "fallback_providers": [
            {"provider": "nowhere", "model": "m"},
            {"provider": "openrouter", "model": "openai/gpt-5"},
            {"provider": "deepseek", "model": "deepseek-chat"}
        ]
    });
    let (entry, route) = first_usable_fallback(root.path(), &config).unwrap();
    assert_eq!(entry.provider, "deepseek");
    assert_eq!(route.provider, "deepseek");
    assert_eq!(chain_json(&config)["entries"].as_array().unwrap().len(), 3);
}

#[test]
fn custom_route_uses_no_key_placeholder_when_needed() {
    let root = tempdir().unwrap();
    let env = ProfileEnv::load(root.path());
    let entry = FallbackEntry::from_value(&json!({
        "provider": "custom",
        "model": "m",
        "base_url": "http://127.0.0.1:7/v1"
    }))
    .unwrap();
    let route = resolve_entry_route(root.path(), &entry, &env).unwrap();
    assert_eq!(route.key, "no-key-required");
    assert_eq!(route.provider, "custom");
}
