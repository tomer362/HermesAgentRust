use super::*;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tempfile::tempdir;

#[test]
fn endpoints_cover_v1_anthropic_and_models_url_overrides() {
    assert_eq!(
        models_endpoint("deepseek", "https://api.deepseek.com/v1/", "k"),
        Some("https://api.deepseek.com/v1/models".to_owned())
    );
    assert_eq!(
        models_endpoint("anthropic", "https://api.anthropic.com", "k"),
        Some("https://api.anthropic.com/v1/models".to_owned())
    );
    assert_eq!(
        models_endpoint("openrouter", "https://ignored.example/v1", "k"),
        Some("https://openrouter.ai/api/v1/models".to_owned())
    );
    assert_eq!(
        models_endpoint("commandcode", "http://127.0.0.1:9/provider/v1", "k"),
        Some("http://127.0.0.1:9/provider/v1/models".to_owned())
    );
    assert_eq!(
        models_endpoint(
            "commandcode-anthropic",
            "http://127.0.0.1:9/provider/v1",
            "k"
        ),
        Some("http://127.0.0.1:9/provider/v1/models".to_owned())
    );
    assert_eq!(
        models_endpoint("commandcode", "https://api.commandcode.ai/provider/v1", "k"),
        Some("https://api.commandcode.ai/provider/v1/models".to_owned())
    );
    assert_eq!(
        models_endpoint("kimi-coding", "https://api.kimi.com/coding", "k"),
        Some("https://api.kimi.com/coding/v1/models".to_owned())
    );
    assert_eq!(
        models_endpoint("kimi-coding", "https://api.kimi.com/coding/v1", "k"),
        Some("https://api.kimi.com/coding/v1/models".to_owned())
    );
    assert_eq!(
        models_endpoint("kimi-coding", "https://api.moonshot.ai/v1", "k"),
        Some("https://api.moonshot.ai/v1/models".to_owned())
    );
    assert_eq!(models_endpoint("deepseek", "", "k"), None);
}

#[test]
fn provider_specific_live_filters_match_upstream_profiles() {
    assert_eq!(
        filter_models_for_provider(
            "meta-ai",
            "https://api.meta.ai/v1",
            vec![
                "muse-spark-1.2".to_owned(),
                "muse-image-1".to_owned(),
                "muse-voice-1".to_owned()
            ]
        ),
        ["muse-spark-1.2"]
    );
    assert_eq!(
        filter_models_for_provider(
            "commandcode-anthropic",
            "https://api.commandcode.ai/provider/v1",
            vec![
                "claude-sonnet-4-6".to_owned(),
                "deepseek/deepseek-v4-pro".to_owned()
            ]
        ),
        ["claude-sonnet-4-6"]
    );
    assert_eq!(
        filter_models_for_provider(
            "kimi-coding",
            "https://api.moonshot.ai/v1",
            vec!["kimi-k2".to_owned(), "k3".to_owned()]
        ),
        ["kimi-k2"]
    );
    assert_eq!(
        filter_models_for_provider(
            "kimi-coding",
            "https://api.kimi.com/coding",
            vec!["kimi-k2".to_owned(), "k3".to_owned()]
        ),
        ["kimi-k2", "k3"]
    );
}

#[test]
fn payload_parser_accepts_shapes_dedupes_and_drops_generation_models() {
    let payload = json!({
        "data": [
            {"id": "chat-a"},
            {"id": "CHAT-A"},
            {"id": "image-gen"},
            {"id": "seedream", "type": "image"},
            {"id": "chat-b", "name": "ignored"},
            {"name": "fallback-name"},
            "bare-id"
        ]
    });
    let ids = parse_models_payload(&payload);
    assert_eq!(ids, ["chat-a", "chat-b", "fallback-name", "bare-id"]);
    assert_eq!(
        parse_models_payload(&json!({"models": [{"id": "m"}]})),
        ["m"]
    );
    assert_eq!(parse_models_payload(&json!([{"id": "m"}])), ["m"]);
    assert!(parse_models_payload(&json!({"nope": 1})).is_empty());
}

#[test]
fn cache_round_trips_and_clears_one_or_all() {
    let root = tempdir().unwrap();
    let entry = CatalogCacheEntry {
        fp: "fp".into(),
        at: 1.0,
        models: vec!["m1".into()],
        fallback: true,
    };
    store_cache_entry(root.path(), "deepseek", entry.clone());
    let cache = load_provider_cache(root.path());
    assert_eq!(cache["deepseek"], entry);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(provider_cache_path(root.path()))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    clear_provider_models_cache(root.path(), Some("deepseek"));
    assert!(load_provider_cache(root.path()).is_empty());

    store_cache_entry(root.path(), "deepseek", entry);
    clear_provider_models_cache(root.path(), None);
    assert!(!provider_cache_path(root.path()).exists());
}

#[test]
fn manifest_validation_cache_and_ttl() {
    assert!(validate_manifest(&json!({
        "version": 1,
        "providers": {"nous": {"models": [{"id": "hermes-4"}]}}
    })));
    assert!(!validate_manifest(&json!({
        "version": 2,
        "providers": {}
    })));
    assert!(!validate_manifest(&json!({
        "version": 1,
        "providers": {"nous": {"models": [{"id": " "}]}}
    })));
    assert!(!validate_manifest(
        &json!({"version": 1.0, "providers": {}})
    ));
    assert!(!validate_manifest(&json!({"providers": {}})));

    let root = tempdir().unwrap();
    let manifest = json!({
        "version": 1,
        "providers": {"nous": {"models": [{"id": "hermes-4"}, {"id": "hermes-3"}]}}
    });
    assert!(write_manifest_cache(root.path(), &manifest));
    assert_eq!(read_manifest_cache(root.path()), Some(manifest));
    let modified = std::fs::metadata(manifest_cache_path(root.path()))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    assert_eq!(
        manifest_provider_models(root.path(), "nous", modified + 1.0),
        Some(vec!["hermes-4".to_owned(), "hermes-3".to_owned()])
    );
    assert_eq!(
        manifest_provider_models(
            root.path(),
            "nous",
            modified + CATALOG_MANIFEST_TTL_SECONDS + 2.0
        ),
        None
    );
    assert!(!write_manifest_cache(root.path(), &json!({"version": 99})));
}

#[derive(Clone)]
struct Seen(Arc<Mutex<Vec<String>>>);

async fn models(State(seen): State<Seen>, headers: HeaderMap) -> impl IntoResponse {
    let auth = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    seen.0.lock().unwrap().push(auth);
    Json(json!({
        "data": [
            {"id": "live-one"},
            {"id": "text-to-image"},
            {"id": "live-two"}
        ]
    }))
}

#[tokio::test]
async fn fetch_api_models_uses_loopback_endpoint_and_bearer() {
    let seen = Seen(Arc::new(Mutex::new(Vec::new())));
    let app = Router::new()
        .route("/v1/models", get(models))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://{address}/v1");
    let ids = fetch_api_models("deepseek", &base, "secret-key", 2.0)
        .await
        .unwrap();
    assert_eq!(ids, ["live-one", "live-two"]);
    assert_eq!(*seen.0.lock().unwrap(), ["Bearer secret-key"]);

    let error = fetch_api_models("deepseek", "", "k", 1.0)
        .await
        .unwrap_err();
    assert_eq!(error, "no base URL for model discovery");
}

#[tokio::test]
async fn unknown_provider_without_credentials_returns_static_without_probing() {
    let root = tempdir().unwrap();
    let result = provider_model_ids(root.path(), "no-such-provider", false).await;
    assert_eq!(result.provider, "no-such-provider");
    assert_eq!(result.source, CatalogSource::Static);
    assert!(result.fallback);
    assert!(result.models.is_empty());
}

#[test]
fn static_fallback_prefers_curated_then_profile_fallback() {
    let deepseek = static_fallback_models("deepseek");
    let curated = crate::catalog::static_catalog("deepseek");
    assert!(!deepseek.is_empty());
    assert_eq!(deepseek[0], curated[0]);
    let zai = static_fallback_models("zai");
    assert!(!zai.is_empty());
}

struct FixtureProbe {
    calls: Arc<Mutex<Vec<String>>>,
    answer: Result<Vec<String>, String>,
}

#[async_trait::async_trait]
impl ModelListingProbe for FixtureProbe {
    async fn fetch(
        &self,
        provider: &str,
        _base_url: &str,
        api_key: &str,
        _timeout_seconds: f64,
    ) -> Result<Vec<String>, String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("{provider}:{api_key}"));
        self.answer.clone()
    }
}

#[tokio::test]
async fn provider_model_ids_uses_injected_probe_and_caches_without_network() {
    let root = tempdir().unwrap();
    std::fs::write(
        root.path().join("auth.json"),
        json!({
            "version": 1,
            "credential_pool": {
                "deepseek": [
                    {"id": "c1", "label": "one", "auth_type": "api_key", "priority": 0, "source": "manual", "access_token": "tok-secret"}
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let probe = FixtureProbe {
        calls: calls.clone(),
        answer: Ok(vec!["live-one".to_owned()]),
    };
    let first = provider_model_ids_with_probe(root.path(), "deepseek", false, &probe).await;
    assert_eq!(first.source, CatalogSource::Live);
    assert_eq!(
        first.models,
        ["deepseek-flash", "deepseek-v4-pro", "live-one"]
    );
    assert_eq!(*calls.lock().unwrap(), ["deepseek:tok-secret"]);
    let cached = provider_model_ids_with_probe(root.path(), "deepseek", false, &probe).await;
    assert_eq!(cached.source, CatalogSource::Cache);
    assert_eq!(cached.models, first.models);
    assert_eq!(calls.lock().unwrap().len(), 1);
    let refreshed = provider_model_ids_with_probe(root.path(), "deepseek", true, &probe).await;
    assert_eq!(refreshed.source, CatalogSource::Live);
    assert_eq!(calls.lock().unwrap().len(), 2);

    let failing = FixtureProbe {
        calls: calls.clone(),
        answer: Err("offline".to_owned()),
    };
    let fallback = provider_model_ids_with_probe(root.path(), "deepseek", true, &failing).await;
    assert_eq!(fallback.source, CatalogSource::Cache);
    assert_eq!(fallback.error.as_deref(), Some("offline"));
}
#[derive(Clone)]
struct PageSeen(Arc<Mutex<Vec<(String, String, String)>>>);

async fn anthropic_models(
    State(seen): State<PageSeen>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<std::collections::BTreeMap<String, String>>,
) -> impl IntoResponse {
    let after = query.get("after_id").cloned().unwrap_or_default();
    let api_key = headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let version = headers
        .get("anthropic-version")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    seen.0.lock().unwrap().push((after, api_key, version));
    if query.contains_key("after_id") {
        Json(json!({"data": [{"id": "claude-opus-5"}], "has_more": false}))
    } else {
        Json(
            json!({"data": [{"id": "claude-sonnet-5"}], "has_more": true, "last_id": "claude-sonnet-5"}),
        )
    }
}

#[tokio::test]
async fn anthropic_live_listing_follows_cursor_pages_with_anthropic_headers() {
    let seen = PageSeen(Arc::new(Mutex::new(Vec::new())));
    let app = Router::new()
        .route("/v1/models", get(anthropic_models))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let ids = fetch_api_models("anthropic", &format!("http://{address}"), "secret-key", 2.0)
        .await
        .unwrap();
    assert_eq!(ids, ["claude-sonnet-5", "claude-opus-5"]);
    let seen = seen.0.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, "");
    assert_eq!(seen[1].0, "claude-sonnet-5");
    assert!(
        seen.iter()
            .all(|(_, key, version)| { key == "secret-key" && version == "2023-06-01" })
    );
}

async fn router_models() -> Json<Value> {
    Json(json!({"data": [
        {"id": "grok-4.6", "router": {"capabilities": {"reasoning": {
            "supported": true, "efforts": [{"value": "low"}, {"value": "high"}]
        }}}},
        {"id": "plain"}
    ]}))
}

#[tokio::test]
async fn router_live_listing_seeds_catalog_declared_efforts() {
    crate::request_policy::clear_router_efforts();
    let app = Router::new().route("/v1/models", get(router_models));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let ids = fetch_api_models("router", &format!("http://{address}/v1"), "router-key", 2.0)
        .await
        .unwrap();
    assert_eq!(ids, ["grok-4.6", "plain"]);
    assert_eq!(
        crate::request_policy::router_supported_efforts("grok-4.6").unwrap(),
        vec!["low", "high"]
    );
    crate::request_policy::clear_router_efforts();
}
