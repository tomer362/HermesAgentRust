//! Deterministic tests for the models.dev catalog/cache/metadata layer, pricing conversion,
//! credential-pool limit state, usage-window summaries and list-mode catalog merge.

use std::sync::atomic::{AtomicUsize, Ordering};

use hermes_providers::models_dev::{
    self, FixtureModelsDevSource, LocalFileModelsDevSource, ModelsDevSource,
};
use hermes_providers::usage_windows::{self, UsageCache, UsageSnapshot, UsageWindow};
use hermes_providers::{catalog, catalog_metadata, pricing};
use serde_json::{Value, json};
use tempfile::tempdir;

fn fixture_registry() -> Value {
    json!({
        "openai": {
            "id": "openai",
            "name": "OpenAI",
            "env": ["OPENAI_API_KEY"],
            "api": "https://api.openai.com/v1",
            "doc": "https://platform.openai.com/docs",
            "models": {
                "gpt-test": {
                    "id": "gpt-test",
                    "name": "GPT Test",
                    "family": "gpt-test",
                    "reasoning": true,
                    "tool_call": true,
                    "attachment": true,
                    "temperature": false,
                    "structured_output": true,
                    "open_weights": false,
                    "modalities": {"input": ["text", "image"], "output": ["text"]},
                    "limit": {"context": 1000000, "output": 64000, "input": 900000},
                    "cost": {"input": 2.0, "output": 10.0, "cache_read": 0.2, "cache_write": 1.0},
                    "release_date": "2026-01-01",
                    "knowledge": "2025-06",
                    "status": "stable"
                },
                "gpt-test:cloud": {
                    "id": "gpt-test:cloud",
                    "name": "GPT Test Cloud",
                    "tool_call": true,
                    "reasoning": false,
                    "limit": {"context": 500000},
                    "cost": {"input": 1.0, "output": 5.0}
                },
                "gpt-embedding": {
                    "id": "gpt-embedding",
                    "tool_call": false,
                    "limit": {"context": 8192}
                }
            }
        },
        "opencode-go": {
            "id": "opencode-go",
            "name": "OpenCode Go",
            "models": {
                "tool-new": {"id": "tool-new", "tool_call": true, "reasoning": true, "limit": {"context": 128000}},
                "noise-embedding": {"id": "noise-embedding", "tool_call": true, "limit": {"context": 128000}},
                "curated-only": {"id": "curated-only", "tool_call": true, "limit": {"context": 64000}}
            }
        },
        "deepseek": {
            "id": "deepseek",
            "name": "DeepSeek",
            "models": {
                "deepseek-retired": {"id": "deepseek-retired", "tool_call": true, "limit": {"context": 128000}}
            }
        },
        "openrouter": {
            "id": "openrouter",
            "name": "OpenRouter",
            "models": {
                "anthropic/claude-test": {
                    "id": "anthropic/claude-test",
                    "tool_call": true,
                    "limit": {"context": 200000},
                    "cost": {"input": 0.5, "output": 1.5}
                }
            }
        }
    })
}

struct CountingSource {
    value: Value,
    calls: AtomicUsize,
}

impl ModelsDevSource for CountingSource {
    fn fetch(&self) -> Result<Value, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.value.clone())
    }
    fn identity(&self) -> String {
        "counting".to_owned()
    }
}

struct FailingSource;

impl ModelsDevSource for FailingSource {
    fn fetch(&self) -> Result<Value, String> {
        Err("offline".to_owned())
    }
    fn identity(&self) -> String {
        "failing".to_owned()
    }
}

#[test]
fn registry_cache_feeds_hot_reads_and_falls_back_when_fetch_fails() {
    let root = tempdir().unwrap();
    let registry = fixture_registry();
    let source = FixtureModelsDevSource::new(registry.clone());
    let now = 1_700_000_000.0;
    let loaded = models_dev::load_models_dev(root.path(), Some(&source), now, false);
    assert_eq!(loaded, registry);
    assert_eq!(
        models_dev::read_models_dev_cache(root.path()),
        Some(registry.clone())
    );

    let modified = std::fs::metadata(models_dev::models_dev_cache_path(root.path()))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    // Fresh cache is served without invoking the source.
    let source_calls = CountingSource {
        value: json!({"other": {"models": {}}}),
        calls: AtomicUsize::new(0),
    };
    let cached =
        models_dev::load_models_dev(root.path(), Some(&source_calls), modified + 10.0, false);
    assert_eq!(cached, registry);
    assert_eq!(source_calls.calls.load(Ordering::SeqCst), 0);

    // Stale cache with no source is still served cache-only.
    let stale = models_dev::load_models_dev(
        root.path(),
        None,
        modified + models_dev::MODELS_DEV_CACHE_TTL_SECONDS + 5.0,
        false,
    );
    assert_eq!(stale, registry);

    // Failed forced refresh keeps stale cache and arms a backoff for plain calls.
    models_dev::clear_models_dev_backoff(Some(root.path()));
    let stale_at = modified + models_dev::MODELS_DEV_CACHE_TTL_SECONDS + 10_000.0;
    let failed = models_dev::load_models_dev(root.path(), Some(&FailingSource), stale_at, true);
    assert_eq!(failed, registry);
    let counting = CountingSource {
        value: json!({"other": {"models": {}}}),
        calls: AtomicUsize::new(0),
    };
    let still_stale =
        models_dev::load_models_dev(root.path(), Some(&counting), stale_at + 100.0, false);
    assert_eq!(still_stale, registry);
    assert_eq!(counting.calls.load(Ordering::SeqCst), 0);
    // Past the retry window a plain load refreshes and persists.
    let refreshed = models_dev::load_models_dev(
        root.path(),
        Some(&counting),
        stale_at + models_dev::MODELS_DEV_RETRY_DELAY_SECONDS + 1.0,
        false,
    );
    assert_eq!(refreshed, counting.value);
    assert_eq!(counting.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn local_file_source_and_config_url_load_offline() {
    let root = tempdir().unwrap();
    let fixture_path = root.path().join("models-dev-fixture.json");
    let registry = fixture_registry();
    std::fs::write(&fixture_path, serde_json::to_string(&registry).unwrap()).unwrap();
    let source = LocalFileModelsDevSource::new(&fixture_path);
    let loaded = models_dev::load_models_dev(root.path(), Some(&source), 100.0, true);
    assert_eq!(loaded, registry);

    // Config `models_dev.url` pointing at a local file is an injectable source.
    let profile = root.path().join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    let config = json!({"models_dev": {"url": fixture_path.to_string_lossy()}});
    let loaded = models_dev::load_models_dev_from_config(&profile, &config, 200.0, true);
    assert_eq!(loaded, registry);
    assert!(models_dev::models_dev_cache_path(&profile).exists());
    assert!(models_dev::HttpModelsDevSource::new("http://example.test/api.json").is_err());
    assert!(models_dev::HttpModelsDevSource::new("https://example.test/api.json").is_ok());
}

#[test]
fn metadata_capabilities_overrides_pricing_and_aliases_resolve_like_upstream() {
    let registry = fixture_registry();
    let info = models_dev::get_model_info(&registry, "openai-api", "GPT-TEST", None).unwrap();
    assert_eq!(info.id, "gpt-test");
    assert_eq!(info.provider_id, "openai");
    assert_eq!(info.context_window, 1_000_000);
    assert_eq!(info.max_output, 64_000);
    assert!(info.supports_vision() && info.tool_call && info.reasoning);
    assert_eq!(info.cost_cache_read, Some(0.2));
    assert!(info.format_capabilities().contains("vision"));

    // models.dev router-id suffix fallback and OpenRouter routing variant lookup.
    let cloud = models_dev::get_model_info(&registry, "openai", "gpt-test:cloud", None).unwrap();
    assert_eq!(cloud.context_window, 500_000);
    let suffix = models_dev::get_model_info(&registry, "openai", "gpt-test", None).unwrap();
    assert_eq!(suffix.context_window, 1_000_000);
    let routed =
        models_dev::get_model_info(&registry, "openrouter", "anthropic/claude-test:nitro", None)
            .unwrap();
    assert_eq!(routed.context_window, 200_000);

    let caps = models_dev::get_model_capabilities(&registry, "openai", "gpt-test", None).unwrap();
    assert!(caps.supports_tools);
    assert_eq!(caps.supports_vision, Some(true));
    assert_eq!(caps.supports_reasoning, Some(true));
    assert_eq!(caps.context_window, 1_000_000);
    assert_eq!(caps.model_family, "gpt-test");

    // Context lookup: explicit override wins over catalog; `_default` fills missed models only.
    let config = json!({
        "model_overrides": {
            "openai": {
                "gpt-test": {
                    "context_window": 123456,
                    "supports_vision": false,
                    "supports_reasoning": false,
                    "supports_tools": false,
                    "model_family": "patched"
                },
                "_default": {"context_window": 33333}
            },
            "_default": {"context_window": 44444}
        }
    });
    assert_eq!(
        models_dev::lookup_context(&registry, "openai", "gpt-test", Some(&config)),
        Some(123456)
    );
    let patched =
        models_dev::get_model_capabilities(&registry, "openai", "gpt-test", Some(&config)).unwrap();
    assert_eq!(patched.context_window, 123456);
    assert_eq!(patched.supports_vision, Some(false));
    assert_eq!(patched.supports_reasoning, Some(false));
    assert!(!patched.supports_tools);
    assert_eq!(patched.model_family, "patched");
    assert_eq!(
        models_dev::lookup_context(&registry, "openai", "unknown-model", Some(&config)),
        Some(33333)
    );
    assert_eq!(
        models_dev::lookup_context(&registry, "anthropic", "unknown-model", Some(&config)),
        Some(44444)
    );
    // Unknown model without override returns None capabilities unless relay vision marker.
    assert!(
        models_dev::get_model_capabilities(&registry, "openai", "unknown-model", None).is_none()
    );
    let vision = models_dev::get_model_capabilities(
        &registry,
        "opencode-go",
        "deepseek-v4-flash-vision-exp",
        None,
    )
    .unwrap();
    assert_eq!(vision.supports_vision, Some(true));

    // Custom provider `catalog_provider` alias reaches the catalogued vendor.
    let custom_config = json!({"providers": {"my-box": {"catalog_provider": "openai"}}});
    assert_eq!(
        models_dev::get_model_info(&registry, "custom:my-box", "gpt-test", Some(&custom_config))
            .unwrap()
            .context_window,
        1_000_000
    );

    // Pricing conversion and display formatting.
    let pricing_map = pricing::models_dev_pricing(&registry, "openai", None);
    let priced = pricing::pricing_row(&pricing_map["gpt-test"], "openai");
    assert_eq!(priced["input"], "$2.00");
    assert_eq!(priced["output"], "$10.00");
    assert_eq!(priced["cache"], "$0.20");
    assert_eq!(priced["free"], false);

    // Short model aliases use static catalogs, native providers first.
    let (provider, model) = catalog::resolve_static_model_alias("sonnet", "anthropic").unwrap();
    assert_eq!(provider, "anthropic");
    assert!(model.starts_with("claude-sonnet"));
    let direct = catalog::direct_model_aliases(&json!({
        "model": {"provider": "openrouter", "aliases": {"fast": "openai/gpt-5.4", "box": {"model": "m", "base_url": "http://127.0.0.1:1/v1"}}},
        "model_aliases": {"fast": {"model": "override", "provider": "anthropic"}}
    }));
    assert_eq!(direct["fast"].model, "override");
    assert_eq!(direct["fast"].provider, "anthropic");
    assert_eq!(direct["box"].provider, "openrouter");
}

#[test]
fn preferred_provider_catalog_merge_uses_models_dev_agentic_rows() {
    let registry = fixture_registry();
    let curated = vec!["curated-only".to_owned(), "tool-new".to_owned()];
    let merged = models_dev::merge_provider_catalog(&registry, "opencode-go", &curated, None);
    assert_eq!(
        merged,
        ["curated-only", "tool-new"],
        "models.dev rows lead (serde_json map order), noise filtered, case-insensitive dedup"
    );
    assert!(!merged.iter().any(|model| model.contains("embedding")));
    // Non-preferred providers stay curated-only.
    let deepseek = vec!["deepseek-flash".to_owned()];
    assert_eq!(
        models_dev::merge_provider_catalog(&registry, "deepseek", &deepseek, None),
        deepseek
    );
    // No registry data preserves curated verbatim.
    assert_eq!(
        models_dev::merge_provider_catalog(&json!({}), "opencode-go", &curated, None),
        curated
    );
}

fn write_auth(root: &std::path::Path, entries: Value) {
    std::fs::write(
        root.join("auth.json"),
        json!({"version": 1, "credential_pool": {"openrouter": entries}}).to_string(),
    )
    .unwrap();
}

#[test]
fn credential_pool_summary_and_limit_state_are_read_only_and_non_secret() {
    let root = tempdir().unwrap();
    write_auth(
        root.path(),
        json!([{
            "id": "e1",
            "label": "primary",
            "auth_type": "api_key",
            "priority": 0,
            "source": "manual",
            "access_token": "sk-secret-token",
            "request_count": 4,
            "last_status": "exhausted",
            "last_status_at": 1000.0,
            "last_error_code": 429,
            "last_error_reset_at": 5000.0
        }]),
    );
    let models = vec!["m1".to_owned()];
    let (summary, limit) =
        catalog_metadata::pool_summary_and_limit(root.path(), "openrouter", &models, 2000.0)
            .unwrap();
    assert_eq!(summary["count"], 1);
    assert_eq!(summary["exhausted"], 1);
    assert_eq!(summary["strategy"], "fill_first");
    assert_eq!(summary["entries"][0]["state"], "exhausted");
    assert_eq!(
        limit.unwrap(),
        json!({"scope": "account", "resets_at": "1970-01-01T01:23:20+00:00"})
    );
    let text = summary.to_string();
    assert!(!text.contains("sk-secret-token"), "{text}");
    // Reading never rewrites the pool.
    let disk = std::fs::read_to_string(root.path().join("auth.json")).unwrap();
    assert!(disk.contains("sk-secret-token"));

    // Model-scoped cooldown becomes limit.scope=models when every usable credential is cooled.
    write_auth(
        root.path(),
        json!([{
            "id": "e1",
            "label": "primary",
            "auth_type": "api_key",
            "priority": 0,
            "source": "manual",
            "access_token": "sk-secret-token",
            "model_cooldowns": {"m1": 5000.0},
            "model_cooldown_kinds": {"m1": "window"}
        }]),
    );
    let (_, limit) =
        catalog_metadata::pool_summary_and_limit(root.path(), "openrouter", &models, 2000.0)
            .unwrap();
    assert_eq!(
        limit.unwrap(),
        json!({"scope": "models", "models": {"m1": "1970-01-01T01:23:20+00:00"}})
    );
    // Entitlement bench is not a reset window.
    write_auth(
        root.path(),
        json!([{
            "id": "e1",
            "label": "primary",
            "auth_type": "api_key",
            "priority": 0,
            "source": "manual",
            "access_token": "sk-secret-token",
            "model_cooldowns": {"m1": 5000.0},
            "model_cooldown_kinds": {"m1": "entitlement"}
        }]),
    );
    let (_, limit) =
        catalog_metadata::pool_summary_and_limit(root.path(), "openrouter", &models, 2000.0)
            .unwrap();
    assert!(limit.is_none());
}

#[test]
fn usage_windows_attach_single_and_multi_account_shapes() {
    let root = tempdir().unwrap();
    let now = 10_000.0;
    // Single credential: legacy windows gauge from provider snapshot.
    write_auth(
        root.path(),
        json!([{"id": "c1", "label": "one", "auth_type": "api_key", "priority": 0, "source": "manual", "access_token": "tok-1"}]),
    );
    let mut cache = UsageCache::default();
    cache.insert_provider(
        "openrouter",
        UsageSnapshot {
            provider: "openrouter".to_owned(),
            source: "test".to_owned(),
            title: "Account limits".to_owned(),
            fetched_at: Some(now - 60.0),
            windows: vec![UsageWindow {
                label: "API key quota".to_owned(),
                used_percent: Some(50.0),
                resets_at: Some("2026-01-01T00:00:00+00:00".to_owned()),
                scope: "account".to_owned(),
                detail: None,
            }],
            ..UsageSnapshot::default()
        },
    );
    let single = catalog_metadata::usage_summary(root.path(), "openrouter", &cache, now).unwrap();
    assert_eq!(single["windows"][0]["used_percent"], 50.0);

    // Stale snapshot renders no gauge.
    let stale = catalog_metadata::usage_summary(root.path(), "openrouter", &cache, now + 5_000.0);
    assert!(stale.is_none());

    // Multi-credential pool: per-account rows, never a fabricated provider-wide gauge.
    write_auth(
        root.path(),
        json!([
            {"id": "c1", "label": "one", "auth_type": "api_key", "priority": 0, "source": "manual", "access_token": "tok-1"},
            {"id": "c2", "label": "two", "auth_type": "api_key", "priority": 1, "source": "manual", "access_token": "tok-2"},
            {"id": "c3", "label": "dead", "auth_type": "api_key", "priority": 2, "source": "manual", "access_token": "tok-3", "last_status": "dead", "last_status_at": now - 10.0}
        ]),
    );
    let mut cache = UsageCache::default();
    let id1 = usage_windows::account_identity("openrouter", "tok-1", "c1");
    let id2 = usage_windows::account_identity("openrouter", "tok-2", "c2");
    cache.insert_account(
        "openrouter",
        &id1,
        UsageSnapshot {
            provider: "openrouter".to_owned(),
            fetched_at: Some(now - 10.0),
            windows: vec![UsageWindow {
                label: "Session".to_owned(),
                used_percent: Some(10.0),
                resets_at: None,
                scope: "account".to_owned(),
                detail: None,
            }],
            ..UsageSnapshot::default()
        },
    );
    cache.insert_account(
        "openrouter",
        &id2,
        UsageSnapshot {
            provider: "openrouter".to_owned(),
            fetched_at: Some(now - 10.0),
            windows: vec![UsageWindow {
                label: "Session".to_owned(),
                used_percent: Some(100.0),
                resets_at: Some("2026-01-01T00:00:00+00:00".to_owned()),
                scope: "account".to_owned(),
                detail: None,
            }],
            ..UsageSnapshot::default()
        },
    );
    let multi = catalog_metadata::usage_summary(root.path(), "openrouter", &cache, now).unwrap();
    assert!(multi.get("windows").is_none());
    let accounts = multi["accounts"].as_array().unwrap();
    let by_id: std::collections::BTreeMap<&str, &Value> = accounts
        .iter()
        .map(|account| (account["id"].as_str().unwrap(), account))
        .collect();
    assert_eq!(by_id[id1.as_str()]["state"], "ready");
    assert_eq!(by_id[id2.as_str()]["state"], "limited");
    assert_eq!(
        by_id[id2.as_str()]["resets_at"],
        "2026-01-01T00:00:00+00:00"
    );
    let dead_id = usage_windows::account_identity("openrouter", "tok-3", "c3");
    assert_eq!(by_id[dead_id.as_str()]["state"], "unavailable");
    let text = multi.to_string();
    assert!(!text.contains("tok-1") && !text.contains("tok-2") && !text.contains("tok-3"));
}

#[test]
fn manifest_source_caching_rows_and_defaults_are_offline_and_deterministic() {
    use hermes_providers::catalog_manifest::{
        self, FixtureManifestSource, LocalFileManifestSource,
    };
    let root = tempdir().unwrap();
    let manifest = json!({
        "version": 1,
        "providers": {
            "openrouter": {
                "models": [
                    {"id": "vendor/model-a", "description": "recommended"},
                    {"id": "vendor/model-b"},
                    {"id": "vendor/model-c", "default": true}
                ]
            },
            "nous": {"models": [{"id": "hermes-4"}]}
        }
    });
    let source = FixtureManifestSource::new(manifest.clone());
    let loaded = catalog_manifest::load_manifest(root.path(), Some(&source), 100.0, false);
    assert_eq!(loaded, manifest);
    assert_eq!(
        catalog_manifest::manifest_provider_ids(&manifest, "openrouter"),
        ["vendor/model-a", "vendor/model-b", "vendor/model-c"]
    );
    assert_eq!(
        catalog_manifest::manifest_provider_rows(&manifest, "openrouter")[0],
        ("vendor/model-a".to_owned(), "recommended".to_owned())
    );
    assert_eq!(
        catalog_manifest::manifest_default_model(&manifest, "openrouter").as_deref(),
        Some("vendor/model-c")
    );
    let modified = std::fs::metadata(hermes_providers::live_catalog::manifest_cache_path(
        root.path(),
    ))
    .unwrap()
    .modified()
    .unwrap()
    .duration_since(std::time::UNIX_EPOCH)
    .unwrap()
    .as_secs_f64();
    assert_eq!(
        catalog_manifest::cached_provider_rows(root.path(), "openrouter", modified + 10.0)
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        catalog_manifest::cached_default_model(root.path(), "openrouter", modified + 10.0)
            .as_deref(),
        Some("vendor/model-c")
    );
    assert!(
        catalog_manifest::cached_provider_rows(root.path(), "openrouter", modified + 2000.0)
            .is_none()
    );
    assert!(catalog_manifest::HttpManifestSource::new("http://example.test/catalog.json").is_err());
    assert!(catalog_manifest::HttpManifestSource::new("http://127.0.0.1:9/catalog.json").is_ok());

    // Local file manifest source / config override.
    let path = root.path().join("catalog.json");
    std::fs::write(&path, serde_json::to_string(&manifest).unwrap()).unwrap();
    let profile = root.path().join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    let config = json!({"model_catalog": {"enabled": true, "url": path.to_string_lossy()}});
    let loaded = catalog_manifest::load_manifest_from_config(&profile, &config, 100.0, true);
    assert_eq!(loaded, manifest);
    let local = LocalFileManifestSource::new(&path);
    assert_eq!(
        catalog_manifest::load_manifest(&profile, Some(&local), 50.0, true),
        manifest
    );
    assert_eq!(
        catalog_manifest::merge_manifest_catalog(
            &["vendor/a".to_owned(), "vendor/b".to_owned()],
            &["Vendor/A".to_owned(), "curated".to_owned()]
        ),
        ["vendor/a", "vendor/b", "curated"]
    );
}
