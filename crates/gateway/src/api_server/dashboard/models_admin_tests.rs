//! Loopback tests for dashboard model catalog metadata, credential-pool/quota/usage summaries
//! and main/auxiliary/MoA assignment persistence.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use hermes_providers::live_catalog::ModelListingProbe;
use serde_json::{Value, json};

use super::providers_admin::{OAuthFlowPoll, OAuthFlowStart, ProviderOAuthFlow};
use super::tests::{
    ScriptedRunner, TOKEN, dashboard, no_redirect_client, spawn_gateway, test_root, test_state,
};

fn admin_client() -> reqwest::Client {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
    );
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()
        .unwrap()
}

fn fixture_registry() -> Value {
    json!({
        "openai": {
            "id": "openai",
            "name": "OpenAI",
            "env": ["OPENAI_API_KEY"],
            "api": "https://api.openai.com/v1",
            "doc": "https://platform.openai.com/docs",
            "models": {
                "gpt-6.2-sol": {
                    "id": "gpt-6.2-sol",
                    "name": "GPT 6.2 Sol",
                    "family": "gpt-6",
                    "reasoning": true,
                    "tool_call": true,
                    "attachment": true,
                    "modalities": {"input": ["text", "image"], "output": ["text"]},
                    "limit": {"context": 1000000, "output": 64000},
                    "cost": {"input": 2.0, "output": 10.0, "cache_read": 0.2},
                    "release_date": "2026-01-01",
                    "status": "stable"
                },
                "gpt-6.2-astra": {
                    "id": "gpt-6.2-astra",
                    "tool_call": true,
                    "reasoning": true,
                    "limit": {"context": 200000},
                    "cost": {"input": 25.0, "output": 150.0}
                }
            }
        },
        "opencode-go": {
            "id": "opencode-go",
            "name": "OpenCode Go",
            "models": {
                "tool-extra": {"id": "tool-extra", "tool_call": true, "reasoning": true, "limit": {"context": 128000}}
            }
        }
    })
}

fn seed_metadata(root: &std::path::Path) {
    std::fs::write(
        root.join("models_dev_cache.json"),
        serde_json::to_string(&fixture_registry()).unwrap(),
    )
    .unwrap();
    // One exhausted pooled credential with a far-future reset, so assertions are clock-stable.
    std::fs::write(
        root.join("auth.json"),
        json!({
            "version": 1,
            "credential_pool": {
                "openrouter": [{
                    "id": "c1",
                    "label": "primary",
                    "auth_type": "api_key",
                    "priority": 0,
                    "source": "manual",
                    "access_token": "sk-pool-secret",
                    "request_count": 3,
                    "last_status": "exhausted",
                    "last_status_at": 1000.0,
                    "last_error_code": 429,
                    "last_error_reset_at": 4102444800.0_f64
                }]
            }
        })
        .to_string(),
    )
    .unwrap();
    let fetched = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    std::fs::create_dir_all(root.join("cache")).unwrap();
    std::fs::write(
        root.join("cache").join("account_usage.json"),
        json!({
            "providers": {
                "openrouter": {
                    "provider": "openrouter",
                    "source": "test",
                    "title": "Account limits",
                    "fetched_at": fetched,
                    "windows": [{
                        "label": "API key quota",
                        "used_percent": 92.0,
                        "resets_at": "2030-01-01T00:00:00+00:00",
                        "scope": "account"
                    }]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn model_info_options_expose_metadata_pricing_pool_limit_and_usage() {
    let (_dir, root) = test_root();
    seed_metadata(&root);
    std::fs::write(
        root.join("config.yaml"),
        "# keep comment\nmodel:\n  default: gpt-6.2-sol\n  provider: openai-api\n  context_length: 4096\n",
    )
    .unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // Public model info resolves context/capabilities from the cached models.dev registry.
    let info: Value = client
        .get(format!("{base}/api/model/info"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info["model"], "gpt-6.2-sol");
    assert_eq!(info["provider"], "openai-api");
    assert_eq!(info["auto_context_length"], 1_000_000);
    assert_eq!(info["config_context_length"], 4096);
    assert_eq!(info["effective_context_length"], 4096);
    assert_eq!(info["capabilities"]["supports_tools"], true);
    assert_eq!(info["capabilities"]["supports_vision"], true);
    assert_eq!(info["capabilities"]["supports_reasoning"], true);
    assert_eq!(info["capabilities"]["context_window"], 1_000_000);
    assert_eq!(info["capabilities"]["model_family"], "gpt-6");

    let options: Value = client
        .get(format!("{base}/api/model/options?include_unconfigured=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = options["providers"].as_array().unwrap();
    let openai = rows.iter().find(|row| row["slug"] == "openai-api").unwrap();
    assert_eq!(openai["provider_metadata"]["id"], "openai");
    assert_eq!(openai["provider_metadata"]["name"], "OpenAI");
    assert_eq!(
        openai["model_metadata"]["gpt-6.2-sol"]["context_window"],
        1_000_000
    );
    assert_eq!(openai["pricing"]["gpt-6.2-sol"]["input"], "$2.00");
    assert_eq!(openai["pricing"]["gpt-6.2-sol"]["output"], "$10.00");
    assert_eq!(openai["pricing"]["gpt-6.2-sol"]["cache"], "$0.20");
    assert_eq!(openai["capabilities"]["gpt-6.2-sol"]["reasoning"], true);

    // models.dev preferred provider list merge surfaces tool-extra on opencode-go.
    let opencode = rows
        .iter()
        .find(|row| row["slug"] == "opencode-go")
        .unwrap();
    assert!(
        opencode["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model == "tool-extra"),
        "{opencode}"
    );

    let openrouter = rows.iter().find(|row| row["slug"] == "openrouter").unwrap();
    assert_eq!(openrouter["credential_pool"]["count"], 1);
    assert_eq!(openrouter["credential_pool"]["exhausted"], 1);
    assert_eq!(
        openrouter["credential_pool"]["entries"][0]["state"],
        "exhausted"
    );
    assert_eq!(openrouter["limit"]["scope"], "account");
    assert_eq!(
        openrouter["limit"]["resets_at"],
        "2100-01-01T00:00:00+00:00"
    );
    assert_eq!(openrouter["usage"]["windows"][0]["used_percent"], 92.0);
    let text = options.to_string();
    assert!(!text.contains("sk-pool-secret"), "{text}");
}

#[tokio::test]
async fn auxiliary_assignment_route_validates_persists_and_resets() {
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "# model comment\nmodel:\n  default: main-model\n  provider: openrouter\nauxiliary:\n  compression:\n    provider: auto\n    model: \"\"\n    timeout: 90  # keep timeout\n",
    )
    .unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let initial: Value = client
        .get(format!("{base}/api/model/auxiliary"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(initial["main"]["provider"], "openrouter");
    assert_eq!(initial["main"]["model"], "main-model");
    let tasks = initial["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 11);
    assert!(tasks.iter().any(|task| task["task"] == "compression"));
    assert!(tasks.iter().any(|task| task["task"] == "curator"));
    let compression = tasks
        .iter()
        .find(|task| task["task"] == "compression")
        .unwrap();
    assert_eq!(compression["provider"], "auto");
    assert_eq!(compression["local_endpoint"], false);

    // Assign one auxiliary slot with reasoning effort + custom local URL.
    let response = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "auxiliary",
            "task": "compression",
            "provider": "custom",
            "model": "local-model",
            "base_url": "http://127.0.0.1:11434/v1",
            "reasoning_effort": "high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["scope"], "auxiliary");
    assert_eq!(body["tasks"], json!(["compression"]));
    assert_eq!(body["reasoning_effort"], "high");
    let written = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(written.contains("# model comment"), "{written}");
    assert!(written.contains("# keep timeout"), "{written}");
    assert!(written.contains("provider: custom"), "{written}");
    assert!(written.contains("local-model"), "{written}");
    assert!(written.contains("reasoning_effort: high"), "{written}");
    assert!(written.contains("http://127.0.0.1:11434/v1"), "{written}");

    let updated: Value = client
        .get(format!("{base}/api/model/auxiliary"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let compression = updated["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["task"] == "compression")
        .unwrap();
    assert_eq!(compression["provider"], "custom");
    assert_eq!(compression["model"], "local-model");
    assert_eq!(compression["reasoning_effort"], "high");
    assert_eq!(compression["local_endpoint"], true);

    // Validation failures do not write and never accept literal API keys.
    let before = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    for (payload, expected) in [
        (
            json!({"scope": "auxiliary", "task": "nope", "provider": "openai", "model": "m"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"scope": "auxiliary", "task": "compression", "provider": "openai", "reasoning_effort": "extreme"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"scope": "auxiliary", "task": "compression", "provider": "openai", "model": "m", "api_key": "sk-nope"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"scope": "auxiliary", "task": "compression", "model": "m"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"scope": "bogus", "provider": "openai", "model": "m"}),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = client
            .post(format!("{base}/api/model/set"))
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{payload}");
    }
    assert_eq!(
        before,
        std::fs::read_to_string(root.join("config.yaml")).unwrap()
    );

    // Reset clears every slot to auto and removes route fields.
    let reset = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({"scope": "auxiliary", "task": "__reset__", "provider": "", "model": ""}))
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), StatusCode::OK);
    let reset: Value = reset.json().await.unwrap();
    assert_eq!(reset["reset"], true);
    let written = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(!written.contains("provider: custom"), "{written}");
    assert!(!written.contains("reasoning_effort: high"), "{written}");
    assert!(!written.contains("http://127.0.0.1:11434/v1"), "{written}");
}

#[tokio::test]
async fn moa_routes_validate_persist_and_preserve_metadata() {
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: main-model\nmoa:\n  default_preset: custom\n  privacy_filter: display\n  presets:\n    custom:\n      timeout: 45\n      reference_models:\n        - provider: openrouter\n          model: deepseek\n      aggregator:\n        provider: openrouter\n        model: opus\n",
    )
    .unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let got: Value = client
        .get(format!("{base}/api/model/moa"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["default_preset"], "custom");
    assert_eq!(got["privacy_filter"], "display");
    assert_eq!(
        got["presets"]["custom"]["reference_models"][0]["model"],
        "deepseek"
    );

    // Valid named update preserves the undeclared `timeout` metadata and existing privacy_filter.
    let response = client
        .put(format!("{base}/api/model/moa"))
        .json(&json!({
            "default_preset": "fresh",
            "active_preset": "fresh",
            "presets": {
                "fresh": {
                    "reference_models": [
                        {"provider": "openrouter", "model": "deepseek-flash", "reasoning_effort": "high"}
                    ],
                    "aggregator": {"provider": "anthropic", "model": "claude-sonnet-5"},
                    "reference_temperature": 0.3,
                    "fanout": "every_n:2"
                },
                "custom": {
                    "reference_models": [{"provider": "openrouter", "model": "deepseek"}],
                    "aggregator": {"provider": "openrouter", "model": "opus-new"}
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let saved: Value = response.json().await.unwrap();
    assert_eq!(saved["ok"], true);
    assert_eq!(saved["default_preset"], "fresh");
    assert_eq!(saved["active_preset"], "fresh");
    assert_eq!(saved["privacy_filter"], "display");
    assert_eq!(saved["presets"]["custom"]["timeout"], 45);
    assert_eq!(
        saved["presets"]["custom"]["aggregator"]["model"],
        "opus-new"
    );
    assert_eq!(saved["presets"]["fresh"]["reasoning_effort"], Value::Null);
    let written = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(written.contains("privacy_filter: display"), "{written}");
    assert!(written.contains("default_preset: fresh"), "{written}");
    assert!(written.contains("opus-new"), "{written}");

    // Invalid payloads are rejected 422 without touching config.
    let before = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    let invalid = client
        .put(format!("{base}/api/model/moa"))
        .json(&json!({
            "presets": {
                "bad": {
                    "reference_models": [{"provider": "openrouter"}],
                    "aggregator": {"provider": "moa", "model": "x"}
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let detail: Value = invalid.json().await.unwrap();
    assert!(
        detail["detail"]
            .as_str()
            .unwrap()
            .contains("Invalid MoA config"),
        "{detail}"
    );
    assert_eq!(
        before,
        std::fs::read_to_string(root.join("config.yaml")).unwrap()
    );

    // Named preset map is authoritative: omitting "custom" deletes it.
    let pruned = client
        .put(format!("{base}/api/model/moa"))
        .json(&json!({
            "default_preset": "fresh",
            "presets": {
                "fresh": {
                    "reference_models": [{"provider": "openrouter", "model": "deepseek-flash"}],
                    "aggregator": {"provider": "anthropic", "model": "claude-sonnet-5"}
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pruned.status(), StatusCode::OK);
    let pruned: Value = pruned.json().await.unwrap();
    assert!(pruned["presets"].get("custom").is_none(), "{pruned}");

    // Legacy flat update keeps the existing preset name and other presets.
    let legacy = client
        .put(format!("{base}/api/model/moa"))
        .json(&json!({
            "reference_models": [{"provider": "openrouter", "model": "legacy-ref"}],
            "aggregator": {"provider": "openrouter", "model": "legacy-agg"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(legacy.status(), StatusCode::OK);
    let legacy: Value = legacy.json().await.unwrap();
    assert_eq!(legacy["default_preset"], "fresh");
    assert_eq!(
        legacy["presets"]["fresh"]["reference_models"][0]["model"],
        "legacy-ref"
    );
    assert_eq!(
        legacy["presets"]["fresh"]["aggregator"]["model"],
        "legacy-agg"
    );
}

#[tokio::test]
async fn main_assignment_confirms_expensive_and_data_training_models() {
    let (_dir, root) = test_root();
    seed_metadata(&root);
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: old-model\n  provider: openai-api\n",
    )
    .unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let response = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({"scope": "main", "provider": "openai-api", "model": "gpt-6.2-astra"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["confirm_required"], true);
    assert!(
        body["confirm_message"]
            .as_str()
            .unwrap()
            .contains("EXPENSIVE MODEL WARNING")
    );
    assert!(
        std::fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("old-model")
    );

    let contributor = client
        .post(format!("{base}/api/model/set"))
        .json(
            &json!({"scope": "main", "provider": "meta-ai", "model": "muse-spark-1.3-contributor"}),
        )
        .send()
        .await
        .unwrap();
    let body: Value = contributor.json().await.unwrap();
    assert_eq!(body["confirm_required"], true);
    assert!(
        body["confirm_message"]
            .as_str()
            .unwrap()
            .contains("TRAINS ON YOUR DATA")
    );

    let confirmed = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "main",
            "provider": "openai-api",
            "model": "gpt-6.2-astra",
            "confirm_expensive_model": true
        }))
        .send()
        .await
        .unwrap();
    let body: Value = confirmed.json().await.unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["scope"], "main");
    assert_eq!(body["provider"], "openai-api");
    assert_eq!(body["model"], "gpt-6.2-astra");
    let written = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(written.contains("default: gpt-6.2-astra"), "{written}");
    assert!(written.contains("provider: openai-api"), "{written}");
}

#[tokio::test]
async fn model_admin_routes_require_auth_while_model_info_stays_public() {
    let (_dir, root) = test_root();
    std::fs::write(root.join("config.yaml"), "model:\n  default: main-model\n").unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let anonymous = no_redirect_client();

    for (method, path) in [
        (reqwest::Method::GET, "/api/model/info"),
        (reqwest::Method::GET, "/api/model/auxiliary"),
        (reqwest::Method::GET, "/api/model/moa"),
    ] {
        let response = anonymous
            .request(method.clone(), format!("{base}{path}"))
            .send()
            .await
            .unwrap();
        let expected = if path == "/api/model/info" {
            StatusCode::OK
        } else {
            StatusCode::UNAUTHORIZED
        };
        assert_eq!(response.status(), expected, "{method} {path}");
    }
    let unauthorized = anonymous
        .post(format!("{base}/api/model/set"))
        .json(&json!({"scope": "main", "provider": "openai", "model": "m"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let unauthorized_moa = anonymous
        .put(format!("{base}/api/model/moa"))
        .json(&json!({"default_preset": "default"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized_moa.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn model_options_refresh_merges_live_catalog_pricing_and_peeks_cache() {
    use axum::Router;
    use axum::routing::get;

    async fn catalog() -> axum::Json<Value> {
        axum::Json(json!({
            "data": [
                {"id": "paid-model", "pricing": {
                    "prompt": "0.000001", "completion": "0.000004",
                    "input_cache_read": "0.0000001"
                }},
                {"id": "kilo-auto/free", "isFree": true,
                    "pricing": {"prompt": "0.000002", "completion": "0.000004"}},
                {"id": "varies", "pricing": {"prompt": "-1", "completion": "-1"}}
            ]
        }))
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, Router::new().fallback(get(catalog))).await;
    });
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: paid-model\n  provider: kilocode\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".env"),
        format!("KILOCODE_API_KEY=kilo-live-key\nKILOCODE_BASE_URL=http://{address}/api/gateway\n"),
    )
    .unwrap();
    // The provider row's model list comes from the cached models.dev registry; its stale cost
    // is overridden by the live catalog fetch.
    std::fs::write(
        root.join("models_dev_cache.json"),
        json!({"kilo": {"id": "kilo", "name": "Kilo", "models": {
            "paid-model": {"id": "paid-model", "tool_call": true,
                "cost": {"input": 9.0, "output": 9.0}},
            "kilo-auto/free": {"id": "kilo-auto/free", "tool_call": true},
            "varies": {"id": "varies", "tool_call": true}
        }}})
        .to_string(),
    )
    .unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let options: Value = client
        .get(format!(
            "{base}/api/model/options?refresh=1&include_unconfigured=1"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = options["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "kilocode")
        .unwrap();
    assert_eq!(row["pricing"]["paid-model"]["input"], "$1.00");
    assert_eq!(row["pricing"]["paid-model"]["output"], "$4.00");
    assert_eq!(row["pricing"]["paid-model"]["cache"], "$0.10");
    assert_eq!(row["pricing"]["kilo-auto/free"]["input"], "free");
    assert!(row["pricing"].get("varies").is_none());

    // A non-refresh read peeks the process cache only; no live server needed.
    server.abort();
    let cached: Value = client
        .get(format!("{base}/api/model/options?include_unconfigured=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = cached["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "kilocode")
        .unwrap();
    assert_eq!(row["pricing"]["paid-model"]["input"], "$1.00");
}

struct FakeOAuthFlow {
    starts: Mutex<Vec<String>>,
    polls: AtomicUsize,
}

impl FakeOAuthFlow {
    fn new() -> Self {
        Self {
            starts: Mutex::new(Vec::new()),
            polls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ProviderOAuthFlow for FakeOAuthFlow {
    async fn start(
        &self,
        provider_id: &str,
        _root: &std::path::Path,
    ) -> Result<OAuthFlowStart, String> {
        self.starts.lock().unwrap().push(provider_id.to_owned());
        let mut fields = serde_json::Map::new();
        fields.insert("device_code".to_owned(), json!("fake-device-code"));
        Ok(OAuthFlowStart {
            flow: "device_code".to_owned(),
            user_code: "ABCD-1234".to_owned(),
            verification_url: "https://portal.invalid/device".to_owned(),
            expires_in: 600,
            poll_interval: 1,
            fields,
        })
    }

    async fn poll(
        &self,
        _provider_id: &str,
        _root: &std::path::Path,
        _fields: &serde_json::Map<String, Value>,
    ) -> Result<OAuthFlowPoll, String> {
        if self.polls.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(OAuthFlowPoll::Pending)
        } else {
            Ok(OAuthFlowPoll::Approved {
                account_email: Some("user@example.test".to_owned()),
                model: Some("hermes-4".to_owned()),
            })
        }
    }
}

#[tokio::test]
async fn oauth_provider_routes_status_disconnect_and_injected_device_flow() {
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: main-model\n  provider: nous\n",
    )
    .unwrap();
    std::fs::write(
        root.join("auth.json"),
        json!({
            "version": 1,
            "providers": {
                "nous": {
                    "access_token": "nous-access-token-abcdef123456",
                    "refresh_token": "nous-refresh-secret-000",
                    "inference_base_url": "https://inference.invalid/v1",
                    "expires_at": "2030-01-01T00:00:00+00:00"
                }
            },
            "credential_pool": {
                "xai-oauth": [{
                    "id": "x1",
                    "label": "xai-primary",
                    "auth_type": "oauth",
                    "priority": 0,
                    "source": "manual:device_code",
                    "access_token": "xai-access-token-zyx987654",
                    "refresh_token": "xai-refresh-secret",
                    "expires_at": "2030-01-01T00:00:00+00:00"
                }],
                "anthropic": [
                    {
                        "id": "h1",
                        "label": "anthropic-oauth-1",
                        "auth_type": "oauth",
                        "priority": 0,
                        "source": "manual:hermes_pkce",
                        "access_token": "sk-ant-oat01-hermes-secret-abcdef",
                        "refresh_token": "anth-refresh",
                        "expires_at_ms": 4102444800000_i64
                    },
                    {
                        "id": "c1",
                        "label": "claude_code",
                        "auth_type": "oauth",
                        "priority": 1,
                        "source": "claude_code",
                        "access_token": "sk-ant-oat01-cc-token",
                        "refresh_token": "cc-refresh",
                        "expires_at_ms": 4102444800000_i64
                    },
                    {
                        "id": "k1",
                        "label": "work-api-key",
                        "auth_type": "api_key",
                        "priority": 2,
                        "source": "manual",
                        "access_token": "sk-ant-api03-work-key"
                    }
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    let dash = dashboard(None);
    let flow = Arc::new(FakeOAuthFlow::new());
    dash.set_oauth_driver(flow.clone());
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    assert_eq!(
        anonymous
            .get(format!("{base}/api/providers/oauth"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        anonymous
            .delete(format!("{base}/api/providers/oauth/nous"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let listed: Value = client
        .get(format!("{base}/api/providers/oauth"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let cards = listed["providers"].as_array().unwrap();
    assert_eq!(cards.len(), 7);
    let by_id = |id: &str| {
        cards
            .iter()
            .find(|card| card["id"] == id)
            .unwrap_or_else(|| panic!("missing card {id}: {listed}"))
    };
    let nous = by_id("nous");
    assert_eq!(nous["status"]["logged_in"], true);
    assert_eq!(nous["status"]["token_preview"], "…123456");
    assert_eq!(nous["disconnectable"], true);
    let xai = by_id("xai-oauth");
    assert_eq!(xai["status"]["logged_in"], true);
    assert_eq!(xai["status"]["source"], "credential_pool");
    assert_eq!(xai["status"]["token_preview"], "…987654");
    let anthropic = by_id("anthropic");
    assert_eq!(anthropic["status"]["logged_in"], true);
    assert_eq!(anthropic["status"]["source"], "credential_pool");
    assert_eq!(
        anthropic["status"]["source_label"],
        "Credential pool (anthropic-oauth-1)"
    );
    assert_eq!(anthropic["disconnectable"], true);
    let qwen = by_id("qwen-oauth");
    assert_eq!(qwen["flow"], "external");
    assert_eq!(qwen["disconnectable"], false);
    assert!(
        qwen["disconnect_hint"]
            .as_str()
            .unwrap()
            .contains("Managed")
    );
    let claude = by_id("claude-code");
    assert_eq!(claude["flow"], "external");
    assert_eq!(claude["disconnectable"], false);
    assert!(claude["disconnect_command"].as_str().is_some());
    let text = listed.to_string();
    for secret in [
        "nous-access-token-abcdef123456",
        "nous-refresh-secret-000",
        "xai-access-token-zyx987654",
        "sk-ant-oat01-hermes-secret-abcdef",
        "sk-ant-api03-work-key",
    ] {
        assert!(!text.contains(secret), "secret leaked: {secret}");
    }

    // Unknown providers and external-CLI cards refuse cleanly.
    assert_eq!(
        client
            .delete(format!("{base}/api/providers/oauth/no-such"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .delete(format!("{base}/api/providers/oauth/qwen-oauth"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(format!("{base}/api/providers/oauth/anthropic/start"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    // Anthropic disconnect removes only the Hermes-minted OAuth row; API-key and Claude Code
    // rows survive.
    let disconnected = client
        .delete(format!("{base}/api/providers/oauth/anthropic"))
        .send()
        .await
        .unwrap();
    assert_eq!(disconnected.status(), StatusCode::OK);
    let document: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("auth.json")).unwrap()).unwrap();
    let rows = document["credential_pool"]["anthropic"].as_array().unwrap();
    let ids: Vec<&str> = rows.iter().filter_map(|row| row["id"].as_str()).collect();
    assert_eq!(ids, ["c1", "k1"]);

    // Injected device-code flow: start → pending → approved → cancel.
    let started = client
        .post(format!("{base}/api/providers/oauth/minimax-oauth/start"))
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), StatusCode::OK);
    let started: Value = started.json().await.unwrap();
    let session_id = started["session_id"].as_str().unwrap().to_owned();
    assert_eq!(started["flow"], "device_code");
    assert_eq!(started["user_code"], "ABCD-1234");
    assert_eq!(started["verification_url"], "https://portal.invalid/device");
    assert_eq!(started["expires_in"], 600);
    assert_eq!(started["poll_interval"], 1);
    assert_eq!(flow.starts.lock().unwrap().as_slice(), ["minimax-oauth"]);

    let poll_url = format!("{base}/api/providers/oauth/minimax-oauth/poll/{session_id}");
    let pending: Value = client
        .get(&poll_url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pending["status"], "pending");
    let approved: Value = client
        .get(&poll_url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["account_email"], "user@example.test");
    assert_eq!(approved["model"], "hermes-4");
    let mismatch = client
        .get(format!(
            "{base}/api/providers/oauth/xai-oauth/poll/{session_id}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);
    let submit = client
        .post(format!("{base}/api/providers/oauth/minimax-oauth/submit"))
        .json(&json!({"session_id": session_id, "code": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(submit.status(), StatusCode::BAD_REQUEST);
    let cancel = client
        .delete(format!("{base}/api/providers/oauth/sessions/{session_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel.status(), StatusCode::OK);
    assert_eq!(
        client
            .get(format!(
                "{base}/api/providers/oauth/minimax-oauth/poll/{session_id}"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let unknown_start = client
        .post(format!("{base}/api/providers/oauth/no-such/start"))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_start.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn custom_endpoint_crud_validation_probe_and_origin_credentials() {
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "# keep endpoint comment\nmodel:\n  default: legacy-model\n  provider: custom\n  base_url: http://127.0.0.1:9/legacy/v1\ncustom_providers:\n  - name: Legacy Box\n    base_url: http://127.0.0.1:9/legacy/v1\n    api_key: sk-legacy-secret-123\n    model: legacy-model\nproviders:\n  local-127.0.0.1:8283:\n    name: Local (127.0.0.1:8283)\n    base_url: http://127.0.0.1:8283/v1\n    model: Qwen.gguf\n    key_env: HERMES_CUSTOM_OLD_KEY\n    transport: responses\n    models:\n      Qwen.gguf: {}\n      extra-model: {context_length: 4096}\n",
    )
    .unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let listed: Value = client
        .get(format!("{base}/api/providers/custom-endpoints"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let endpoints = listed["endpoints"].as_array().unwrap();
    let dotted = endpoints
        .iter()
        .find(|row| row["id"] == "local-127.0.0.1:8283")
        .unwrap();
    assert_eq!(dotted["api_mode"], "codex_responses");
    assert_eq!(dotted["models"], json!(["Qwen.gguf", "extra-model"]));
    assert_eq!(dotted["has_api_key"], true);
    assert_eq!(dotted["api_key_preview"], "${HERMES_CUSTOM_OLD_KEY}");
    assert_eq!(dotted["source"], "providers");
    let legacy = endpoints
        .iter()
        .find(|row| row["id"] == "legacy-box")
        .unwrap();
    assert_eq!(legacy["source"], "custom_providers");
    assert_eq!(legacy["is_current"], true);
    assert_eq!(legacy["has_api_key"], true);
    assert_eq!(legacy["api_key_preview"], "«redacted-secret»");
    assert!(!listed.to_string().contains("sk-legacy-secret-123"));

    // Create with an alias detail, pinned transport, `.env` key indirection and default route.
    let secret = "sk-new-custom-endpoint-secret-789";
    let created = client
        .post(format!("{base}/api/providers/custom-endpoints"))
        .json(&json!({
            "id": "custom-responses",
            "name": "custom-responses",
            "base_url": "https://responses-gateway.example.test/v1/",
            "model": "gpt-5.6-sol-high",
            "api_key": secret,
            "api_mode": "codex_responses",
            "make_default": true,
            "models": ["gpt-5.6-sol", "gpt-5.6-sol-high"],
            "model_details": [
                {"id": "gpt-5.6-sol"},
                {"id": "gpt-5.6-sol-high", "canonical_model": "gpt-5.6-sol", "reasoning_effort": "high"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let created: Value = created.json().await.unwrap();
    assert_eq!(created["ok"], true);
    assert_eq!(created["id"], "custom-responses");
    let row = created["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "custom-responses")
        .unwrap();
    assert_eq!(row["api_mode"], "codex_responses");
    assert_eq!(row["model"], "gpt-5.6-sol");
    assert_eq!(row["is_current"], true);
    assert!(
        row["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model == "gpt-5.6-sol-high")
    );
    let key_env = row["api_key_preview"]
        .as_str()
        .unwrap()
        .trim_start_matches("${")
        .trim_end_matches('}')
        .to_owned();
    assert!(key_env.starts_with("HERMES_PROVIDER_"), "{key_env}");
    let config_text = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(
        config_text.contains("# keep endpoint comment"),
        "{config_text}"
    );
    assert!(!config_text.contains(secret), "{config_text}");
    assert!(config_text.contains(&key_env), "{config_text}");
    let env_text = std::fs::read_to_string(root.join(".env")).unwrap();
    assert!(env_text.contains(secret), "{env_text}");
    let parsed = hermes_config::document::parse_document(&config_text).unwrap();
    let entry = &parsed["providers"]["custom-responses"];
    assert_eq!(entry["api_mode"], "codex_responses");
    assert_eq!(entry["model"], "gpt-5.6-sol");
    assert_eq!(entry["key_env"], key_env);
    assert!(entry["models"]["gpt-5.6-sol-high"]["canonical_model"] == "gpt-5.6-sol");
    assert_eq!(
        entry["models"]["gpt-5.6-sol-high"]["reasoning_effort"],
        "high"
    );
    assert_eq!(parsed["model"]["provider"], "custom-responses");
    assert_eq!(parsed["model"]["default"], "gpt-5.6-sol");
    assert_eq!(
        parsed["agent"]["reasoning_overrides"]["gpt-5.6-sol"],
        "high"
    );

    // Older UI payload omitting api_mode keeps the pinned transport; "" clears it.
    let edit = client
        .post(format!("{base}/api/providers/custom-endpoints"))
        .json(&json!({
            "id": "custom-responses",
            "name": "custom-responses",
            "base_url": "https://responses-gateway.example.test/v1",
            "model": "gpt-5.6-sol"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(edit.status(), StatusCode::OK);
    let edit: Value = edit.json().await.unwrap();
    let row = edit["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "custom-responses")
        .unwrap();
    assert_eq!(row["api_mode"], "codex_responses");
    assert!(row["has_api_key"].as_bool().unwrap());
    let cleared = client
        .post(format!("{base}/api/providers/custom-endpoints"))
        .json(&json!({
            "id": "custom-responses",
            "name": "custom-responses",
            "base_url": "https://responses-gateway.example.test/v1",
            "model": "gpt-5.6-sol",
            "api_mode": ""
        }))
        .send()
        .await
        .unwrap();
    let cleared: Value = cleared.json().await.unwrap();
    let row = cleared["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "custom-responses")
        .unwrap();
    assert_eq!(row["api_mode"], "");
    let parsed = hermes_config::document::parse_document(
        &std::fs::read_to_string(root.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert!(
        parsed["providers"]["custom-responses"]
            .get("api_mode")
            .is_none()
    );

    // A non-default endpoint exercises origin-bound credential moves (its key variable is not
    // mirrored into model.key_env, so clearing can remove it from `.env`).
    let move_created = client
        .post(format!("{base}/api/providers/custom-endpoints"))
        .json(&json!({
            "id": "custom-move",
            "name": "custom-move",
            "base_url": "https://llm.old.example.test/v1",
            "model": "m",
            "api_key": "sk-move-secret-123"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(move_created.status(), StatusCode::OK);
    let move_created: Value = move_created.json().await.unwrap();
    let move_row = move_created["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "custom-move")
        .unwrap();
    let move_key_env = move_row["api_key_preview"]
        .as_str()
        .unwrap()
        .trim_start_matches("${")
        .trim_end_matches('}')
        .to_owned();

    // Moving origin with the key field omitted refuses and leaves both files byte-identical.
    let before_config = std::fs::read(root.join("config.yaml")).unwrap();
    let before_env = std::fs::read(root.join(".env")).unwrap();
    let refused = client
        .post(format!("{base}/api/providers/custom-endpoints"))
        .json(&json!({
            "id": "custom-move",
            "name": "custom-move",
            "base_url": "https://llm.new.example.test/v1",
            "model": "m"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert!(
        refused.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("API key for the new address")
    );
    assert_eq!(
        before_config,
        std::fs::read(root.join("config.yaml")).unwrap()
    );
    assert_eq!(before_env, std::fs::read(root.join(".env")).unwrap());

    // Same origin different path keeps the stored key pointer.
    let same_origin = client
        .post(format!("{base}/api/providers/custom-endpoints"))
        .json(&json!({
            "id": "custom-move",
            "name": "custom-move",
            "base_url": "https://llm.old.example.test/v2",
            "model": "m"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(same_origin.status(), StatusCode::OK);
    let parsed = hermes_config::document::parse_document(
        &std::fs::read_to_string(root.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(parsed["providers"]["custom-move"]["key_env"], move_key_env);

    // New origin with an explicit blank key clears the pointer and removes the unused variable.
    let moved = client
        .post(format!("{base}/api/providers/custom-endpoints"))
        .json(&json!({
            "id": "custom-move",
            "name": "custom-move",
            "base_url": "https://llm.new.example.test/v1",
            "model": "m",
            "api_key": ""
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), StatusCode::OK);
    let parsed = hermes_config::document::parse_document(
        &std::fs::read_to_string(root.join("config.yaml")).unwrap(),
    )
    .unwrap();
    let entry = &parsed["providers"]["custom-move"];
    assert!(entry.get("key_env").is_none(), "{entry}");
    assert!(entry.get("api_key").is_none(), "{entry}");
    let env_text = std::fs::read_to_string(root.join(".env")).unwrap_or_default();
    assert!(!env_text.contains(&move_key_env), "{env_text}");

    // A new key at the new origin stores the new secret under the entry's variable.
    let rekeyed = client
        .post(format!("{base}/api/providers/custom-endpoints"))
        .json(&json!({
            "id": "custom-move",
            "name": "custom-move",
            "base_url": "https://llm.new.example.test/v1",
            "model": "m",
            "api_key": "sk-move-new-secret-456"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rekeyed.status(), StatusCode::OK);
    let env_text = std::fs::read_to_string(root.join(".env")).unwrap_or_default();
    assert!(env_text.contains("sk-move-new-secret-456"), "{env_text}");
    let config_text = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(
        !config_text.contains("sk-move-new-secret-456"),
        "{config_text}"
    );

    // Validation failures never mutate config or .env.
    let before_config = std::fs::read(root.join("config.yaml")).unwrap();
    let before_env = std::fs::read(root.join(".env")).unwrap_or_default();
    for payload in [
        json!({"name": "", "base_url": "https://x.test/v1", "model": "m"}),
        json!({"name": "x", "base_url": "", "model": "m"}),
        json!({"name": "x", "base_url": "https://[::1/v1", "model": "m"}),
        json!({"name": "x", "base_url": "https://x.test/v1", "model": "m", "api_mode": "bogus"}),
        json!({"name": "x", "base_url": "https://x.test/v1", "model": "m", "context_length": 0}),
        json!({"name": "x", "base_url": "https://x.test/v1", "model": "m", "models": [1]}),
        json!({"name": "x", "base_url": "https://x.test/v1", "model": "m", "api_key": "«redacted-secret»"}),
    ] {
        let response = client
            .post(format!("{base}/api/providers/custom-endpoints"))
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{payload}");
    }
    assert_eq!(
        before_config,
        std::fs::read(root.join("config.yaml")).unwrap()
    );
    assert_eq!(
        before_env,
        std::fs::read(root.join(".env")).unwrap_or_default()
    );

    // Legacy rows promote on activate and delete detaches the main model mirror.
    let activated = client
        .post(format!(
            "{base}/api/providers/custom-endpoints/legacy-box/activate"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(activated.status(), StatusCode::OK);
    let activated: Value = activated.json().await.unwrap();
    assert_eq!(activated["provider"], "legacy-box");
    let parsed = hermes_config::document::parse_document(
        &std::fs::read_to_string(root.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert!(parsed["providers"]["legacy-box"]["base_url"] == "http://127.0.0.1:9/legacy/v1");
    assert!(parsed.get("custom_providers").is_none());
    assert_eq!(parsed["model"]["provider"], "legacy-box");
    assert_eq!(parsed["model"]["base_url"], "http://127.0.0.1:9/legacy/v1");
    let deleted = client
        .delete(format!("{base}/api/providers/custom-endpoints/legacy-box"))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let parsed = hermes_config::document::parse_document(
        &std::fs::read_to_string(root.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert!(parsed["providers"].get("legacy-box").is_none());
    assert!(parsed["model"].get("provider").is_none());
    assert!(parsed["model"].get("base_url").is_none());
    assert_eq!(
        client
            .delete(format!("{base}/api/providers/custom-endpoints/nope"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn custom_endpoint_validate_probes_loopback_models_and_transport() {
    use axum::Router;
    use axum::routing::{get, post};

    async fn models() -> axum::Json<Value> {
        axum::Json(json!({
            "data": [
                {"id": "gpt-5.6-sol", "object": "model"},
                {"id": "gpt-5.6-sol-high", "canonical_model": "gpt-5.6-sol", "reasoning_effort": "high"}
            ]
        }))
    }
    async fn chat_route() -> StatusCode {
        StatusCode::NOT_FOUND
    }
    async fn responses_route() -> StatusCode {
        StatusCode::BAD_REQUEST
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let app = Router::new()
            .route("/v1/models", get(models))
            .route("/v1/chat/completions", post(chat_route))
            .route("/v1/responses", post(responses_route));
        let _ = axum::serve(listener, app).await;
    });
    let (_dir, root) = test_root();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let url = format!("http://{address}/v1");

    let responses = client
        .post(format!("{base}/api/providers/custom-endpoints/validate"))
        .json(&json!({
            "name": "x",
            "base_url": url,
            "model": "",
            "api_mode": "codex_responses"
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(responses["ok"], true, "{responses}");
    assert_eq!(responses["transport_checked"], "codex_responses");
    assert_eq!(
        responses["models"],
        json!(["gpt-5.6-sol", "gpt-5.6-sol-high"])
    );
    assert_eq!(
        responses["model_details"][1]["canonical_model"],
        "gpt-5.6-sol"
    );
    assert_eq!(responses["resolved_base_url"], url);

    let chat = client
        .post(format!("{base}/api/providers/custom-endpoints/validate"))
        .json(&json!({
            "name": "x",
            "base_url": url,
            "model": "",
            "api_mode": "chat_completions"
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(chat["ok"], false, "{chat}");
    assert_eq!(chat["reachable"], true);
    assert_eq!(chat["transport_checked"], "chat_completions");
    assert!(
        chat["message"]
            .as_str()
            .unwrap()
            .contains("does not serve the Chat Completions API")
    );
    assert_eq!(chat["models"], json!(["gpt-5.6-sol", "gpt-5.6-sol-high"]));

    let local = client
        .post(format!("{base}/api/providers/validate"))
        .json(&json!({"key": "OPENAI_BASE_URL", "value": url}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(local["ok"], true, "{local}");
    assert_eq!(local["models"][0], "gpt-5.6-sol");

    let unknown = client
        .post(format!("{base}/api/providers/validate"))
        .json(&json!({"key": "SOME_PROVIDER_KEY", "value": "x"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(unknown["ok"], true);
    assert_eq!(unknown["reachable"], false);
    server.abort();
}

#[derive(Default)]
struct FakeListingProbe {
    calls: Mutex<Vec<String>>,
    answer: Mutex<Vec<String>>,
}

impl FakeListingProbe {
    fn set_answer(&self, models: Vec<&str>) {
        *self.answer.lock().unwrap() = models.into_iter().map(str::to_owned).collect();
    }
}

#[async_trait]
impl ModelListingProbe for FakeListingProbe {
    async fn fetch(
        &self,
        provider: &str,
        base_url: &str,
        api_key: &str,
        _timeout_seconds: f64,
    ) -> Result<Vec<String>, String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("{provider}:{api_key}:{base_url}"));
        Ok(self.answer.lock().unwrap().clone())
    }
}

#[tokio::test]
async fn main_model_set_normalizes_providers_and_probes_live_catalog() {
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "# main comment\nmodel:\n  default: old-model\n  provider: openrouter\nproviders:\n  myep:\n    name: myep\n    base_url: http://127.0.0.1:8283/v1\n    model: m\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".env"),
        "DEEPSEEK_API_KEY=sk-deepseek-fixture\nDEEPSEEK_BASE_URL=http://127.0.0.1:9/v1\nOPENROUTER_API_KEY=sk-openrouter-fixture\n",
    )
    .unwrap();
    let dash = dashboard(None);
    let probe = Arc::new(FakeListingProbe::default());
    probe.set_answer(vec!["live-one", "acme/model", "acme/other"]);
    dash.set_model_listing_probe(probe.clone());
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // Known native provider normalizes the model id through the provider table.
    let native = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "main",
            "provider": "anthropic",
            "model": "anthropic/claude-opus-4.6",
            "confirm_expensive_model": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(native.status(), StatusCode::OK);
    let native: Value = native.json().await.unwrap();
    assert_eq!(native["ok"], true);
    assert_eq!(native["provider"], "anthropic");
    assert_eq!(native["model"], "claude-opus-4-6");

    // A stray vendor prefix keeps the current aggregator.
    let reset_openrouter = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "main",
            "provider": "openrouter",
            "model": "acme/model",
            "confirm_expensive_model": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reset_openrouter.status(), StatusCode::OK);
    let stray = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "main",
            "provider": "bogus-vendor",
            "model": "acme/other",
            "confirm_expensive_model": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stray.status(), StatusCode::OK);
    let stray: Value = stray.json().await.unwrap();
    assert_eq!(stray["provider"], "openrouter");
    assert_eq!(stray["model"], "acme/other");
    let written = hermes_config::document::parse_document(
        &std::fs::read_to_string(root.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(written["model"]["provider"], "openrouter");

    // Unresolved named custom slug keeps its model verbatim (never rewritten to openrouter).
    let named = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "main",
            "provider": "custom:litellm",
            "model": "ollama/glm-5.2",
            "confirm_expensive_model": true
        }))
        .send()
        .await
        .unwrap();
    let named: Value = named.json().await.unwrap();
    assert_eq!(named["provider"], "custom:litellm");
    assert_eq!(named["model"], "ollama/glm-5.2");

    // Declared custom provider keeps its model and fills base_url from config.
    let declared = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "main",
            "provider": "myep",
            "model": "ollama/glm-5.2",
            "confirm_expensive_model": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(declared.status(), StatusCode::OK);
    let declared: Value = declared.json().await.unwrap();
    assert_eq!(declared["provider"], "myep");
    assert_eq!(declared["model"], "ollama/glm-5.2");
    assert_eq!(declared["base_url"], "http://127.0.0.1:8283/v1");
    let written = hermes_config::document::parse_document(
        &std::fs::read_to_string(root.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(written["model"]["base_url"], "http://127.0.0.1:8283/v1");

    // Explicit custom endpoint keeps the submitted URL and permits whitespace ids.
    let explicit = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "main",
            "provider": "custom",
            "model": "Local Model",
            "base_url": "http://127.0.0.1:1234/v1",
            "confirm_expensive_model": true
        }))
        .send()
        .await
        .unwrap();
    let explicit: Value = explicit.json().await.unwrap();
    assert_eq!(explicit["ok"], true);
    assert_eq!(explicit["provider"], "custom");
    assert_eq!(explicit["model"], "Local Model");
    assert_eq!(explicit["base_url"], "http://127.0.0.1:1234/v1");

    // Loopback provider live catalog probe: listed model persists; unknown model is rejected.
    probe.set_answer(vec!["live-one"]);
    let accepted = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "main",
            "provider": "deepseek",
            "model": "live-one",
            "confirm_expensive_model": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    let accepted: Value = accepted.json().await.unwrap();
    assert_eq!(accepted["provider"], "deepseek");
    assert_eq!(accepted["model"], "live-one");
    assert!(
        probe
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call == "deepseek:sk-deepseek-fixture:http://127.0.0.1:9/v1"),
        "{:?}",
        probe.calls.lock().unwrap()
    );
    let before = std::fs::read(root.join("config.yaml")).unwrap();
    let rejected = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "main",
            "provider": "deepseek",
            "model": "ghost-model",
            "confirm_expensive_model": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let rejected: Value = rejected.json().await.unwrap();
    assert!(
        rejected["detail"]
            .as_str()
            .unwrap()
            .contains("not found in this provider's model listing"),
        "{rejected}"
    );
    assert_eq!(before, std::fs::read(root.join("config.yaml")).unwrap());

    // Generation-only models and whitespace ids on cloud providers are refused.
    let generation = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "main",
            "provider": "openai-api",
            "model": "gpt-image-1",
            "confirm_expensive_model": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(generation.status(), StatusCode::BAD_REQUEST);
    let spaces = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "main",
            "provider": "openai-api",
            "model": "bad model name",
            "confirm_expensive_model": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(spaces.status(), StatusCode::BAD_REQUEST);
}

fn write_gateway_plugin(root: &std::path::Path, name: &str, register_call: &str) {
    let dir = root.join("plugins").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.yaml"),
        format!("name: {name}\nversion: 0.1.0\ndescription: {name} probe\n"),
    )
    .unwrap();
    std::fs::write(
        dir.join("__init__.py"),
        format!("def register(ctx):\n    {register_call}\n"),
    )
    .unwrap();
}

#[tokio::test]
async fn dynamic_plugin_auxiliary_tasks_listing_assignment_and_reset() {
    let (_dir, root) = test_root();
    write_gateway_plugin(
        &root,
        "side",
        "ctx.register_auxiliary_task('side_task', display_name='Side model', description='side model for side', inherit_from='compression')",
    );
    write_gateway_plugin(
        &root,
        "alpha_plugin",
        "ctx.register_auxiliary_task('alpha_task', display_name='Alpha side model', description='side model for alpha_plugin', defaults={'timeout': 7})",
    );
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: main-model\n  provider: openrouter\nplugins:\n  isolation: host\n  enabled: [side, alpha_plugin]\n  entries:\n    side:\n      llm:\n        allow_task_override: true\nauxiliary:\n  compression:\n    provider: openrouter\n    model: vendor/model-a\n",
    )
    .unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let listing: Value = client
        .get(format!("{base}/api/model/auxiliary"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tasks = listing["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 13, "{listing}");
    assert_eq!(tasks[0]["task"], "vision");
    assert!(tasks[0].get("label").is_none());
    let side = tasks.iter().find(|row| row["task"] == "side_task").unwrap();
    assert_eq!(side["label"], "Side model");
    assert_eq!(side["hint"], "side model for side");
    assert_eq!(side["plugin"], "side");
    assert_eq!(side["inherit_from"], "compression");
    assert_eq!(side["provider"], "auto");
    assert_eq!(
        side["effective"],
        json!({"provider": "openrouter", "model": "vendor/model-a", "base_url": ""})
    );
    let alpha = tasks
        .iter()
        .find(|row| row["task"] == "alpha_task")
        .unwrap();
    assert_eq!(alpha["label"], "Alpha side model");
    assert_eq!(alpha["inherit_from"], Value::Null);
    assert!(alpha.get("effective").is_none());

    // Pinning a plugin task persists to config; broadcast + reset cover plugin keys too.
    let pinned = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "auxiliary",
            "task": "side_task",
            "provider": "nous",
            "model": "hermes-4"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pinned.status(), StatusCode::OK);
    let pinned: Value = pinned.json().await.unwrap();
    assert_eq!(pinned["tasks"], json!(["side_task"]));
    let written = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(written.contains("side_task"), "{written}");
    assert!(written.contains("hermes-4"), "{written}");

    let unknown = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "auxiliary",
            "task": "ghost_task",
            "provider": "nous",
            "model": "x"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);

    let main = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({
            "scope": "main",
            "provider": "openai-api",
            "model": "gpt-6.2-astra",
            "confirm_expensive_model": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(main.status(), StatusCode::OK);
    let main: Value = main.json().await.unwrap();
    let stale = main["stale_aux"].as_array().unwrap();
    assert!(
        stale
            .iter()
            .any(|row| row["task"] == "side_task" && row["provider"] == "nous"),
        "{main}"
    );

    let broadcast = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({"scope": "auxiliary", "provider": "nous", "model": "hermes-4"}))
        .send()
        .await
        .unwrap();
    assert_eq!(broadcast.status(), StatusCode::OK);
    let broadcast: Value = broadcast.json().await.unwrap();
    assert!(
        broadcast["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|task| task == "alpha_task")
    );
    let written = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(written.contains("alpha_task"), "{written}");

    let reset = client
        .post(format!("{base}/api/model/set"))
        .json(&json!({"scope": "auxiliary", "task": "__reset__", "provider": "", "model": ""}))
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), StatusCode::OK);
    let written = hermes_config::document::parse_document(
        &std::fs::read_to_string(root.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(written["auxiliary"]["side_task"]["provider"], "auto");
    assert_eq!(written["auxiliary"]["side_task"]["model"], "");
    assert_eq!(written["auxiliary"]["alpha_task"]["provider"], "auto");

    // In-process isolation cannot execute Python registrations; built-ins still work.
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: main-model\nplugins:\n  isolation: in_process\n  enabled: [side, alpha_plugin]\n",
    )
    .unwrap();
    let fallback: Value = client
        .get(format!("{base}/api/model/auxiliary"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fallback["tasks"].as_array().unwrap().len(), 11);
}

struct DashboardPrewarmSource {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl hermes_providers::live_pricing::PricingJsonSource for DashboardPrewarmSource {
    async fn get_json(
        &self,
        _url: &str,
        _headers: &[(String, String)],
        _timeout_seconds: f64,
    ) -> Result<Value, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({
            "data": [{
                "id": "vendor/warm-model",
                "pricing": {"prompt": "0.000001", "completion": "0.000003"}
            }]
        }))
    }
}

struct DashboardUsageFetcher {
    calls: Arc<AtomicUsize>,
}

impl hermes_providers::usage_windows::warm::UsageFetcher for DashboardUsageFetcher {
    fn fetch(
        &self,
        request: &hermes_providers::usage_windows::warm::UsageWarmRequest,
        now: f64,
    ) -> Result<Option<hermes_providers::usage_windows::UsageSnapshot>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(hermes_providers::usage_windows::UsageSnapshot {
            provider: request.provider.clone(),
            source: "test".to_owned(),
            title: "Account limits".to_owned(),
            plan: None,
            fetched_at: Some(now),
            windows: vec![hermes_providers::usage_windows::UsageWindow {
                label: "Session".to_owned(),
                used_percent: Some(55.0),
                resets_at: None,
                scope: "account".to_owned(),
                detail: None,
            }],
            details: Vec::new(),
            unavailable_reason: None,
            identity: None,
            plan_usage: None,
        }))
    }
}

#[tokio::test]
async fn model_options_non_refresh_warms_pricing_and_usage_through_injected_workers() {
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: warm-model\n  provider: openrouter\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".env"),
        "OPENROUTER_API_KEY=warm-key\nOPENROUTER_BASE_URL=https://openrouter.example/api\n",
    )
    .unwrap();
    let base_now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    let fake_clock: Arc<dyn hermes_runtime::clock::Clock> =
        Arc::new(hermes_runtime::clock::FakeClock::new(base_now));
    let worker = hermes_providers::background::ManualWorker::new();
    let source_calls = Arc::new(AtomicUsize::new(0));
    let prewarmer = Arc::new(hermes_providers::live_pricing::PricingPrewarmer::new(
        Arc::new(hermes_providers::pricing::PricingCache::new()),
        Arc::new(DashboardPrewarmSource {
            calls: Arc::clone(&source_calls),
        }),
        Arc::clone(&fake_clock),
        Arc::new(worker.clone()),
    ));
    let usage_worker = hermes_providers::background::ManualWorker::new();
    let usage_calls = Arc::new(AtomicUsize::new(0));
    let usage_fetcher: Arc<dyn hermes_providers::usage_windows::warm::UsageFetcher> =
        Arc::new(DashboardUsageFetcher {
            calls: Arc::clone(&usage_calls),
        });
    let warmer = Arc::new(hermes_providers::usage_windows::warm::UsageWarmer::new(
        root.clone(),
        usage_fetcher,
        fake_clock,
        Arc::new(usage_worker.clone()),
    ));
    let dashboard_state = dashboard(None);
    dashboard_state.set_pricing_prewarmer(prewarmer);
    dashboard_state.set_usage_warmer(warmer);
    let state = test_state(&root, dashboard_state, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let options: Value = client
        .get(format!("{base}/api/model/options?include_unconfigured=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = options["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "openrouter")
        .unwrap();
    assert_eq!(row["authenticated"], true);
    assert_eq!(worker.pending_names(), ["hermes-picker-pricing-prewarm"]);
    assert_eq!(
        usage_worker.pending_names(),
        ["hermes-account-usage-refresh"]
    );

    // Running the queued workers refreshes caches without blocking the HTTP response.
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(usage_worker.run_pending(), 1);
    assert_eq!(source_calls.load(Ordering::SeqCst), 1);
    assert_eq!(usage_calls.load(Ordering::SeqCst), 1);
    let cached = hermes_providers::usage_windows::load_usage_cache(&root);
    assert_eq!(
        cached.provider("openrouter").unwrap().windows[0].used_percent,
        Some(55.0)
    );

    // The next non-refresh read serves the warmed usage gauge; usage refresh is throttled for
    // 120 s while pricing prewarm reuses the warm catalog cache.
    let second: Value = client
        .get(format!("{base}/api/model/options?include_unconfigured=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = second["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "openrouter")
        .unwrap();
    assert_eq!(row["usage"]["windows"][0]["used_percent"], 55.0);
    assert_eq!(usage_worker.pending(), 0, "usage refresh throttled");
    assert_eq!(worker.pending(), 1);
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(source_calls.load(Ordering::SeqCst), 1, "warm cache reused");
}

struct FakeNousPolicyAllowlist {
    allowed: Option<std::collections::BTreeSet<String>>,
}

impl hermes_providers::live_pricing::NousPolicyAllowlist for FakeNousPolicyAllowlist {
    fn allowed_ids(
        &self,
        _profile_root: &std::path::Path,
    ) -> Option<std::collections::BTreeSet<String>> {
        self.allowed.clone()
    }
}

#[tokio::test]
async fn dashboard_model_options_and_recommended_default_apply_nous_policy_allowlist() {
    let allowed: std::collections::BTreeSet<String> = ["openai/gpt-6.2-sol"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let static_ids: Vec<String> = hermes_providers::catalog::static_catalog("nous")
        .iter()
        .map(|model| (*model).to_owned())
        .collect();
    assert!(static_ids.len() > 2);
    for (policy, expected_models, expected_default) in [
        (
            Some(allowed.clone()),
            vec!["openai/gpt-6.2-sol".to_owned()],
            "openai/gpt-6.2-sol".to_owned(),
        ),
        (None, static_ids, "z-ai/glm-5.3".to_owned()),
    ] {
        let (_dir, root) = test_root();
        std::fs::write(
            root.join("config.yaml"),
            "model:\n  default: z-ai/glm-5.3\n  provider: nous\n",
        )
        .unwrap();
        let dash = dashboard(None);
        dash.set_nous_policy_allowlist(Arc::new(FakeNousPolicyAllowlist { allowed: policy }));
        let state = test_state(&root, dash, Arc::new(ScriptedRunner));
        let (base, _server) = spawn_gateway(state).await;
        let client = admin_client();

        let options: Value = client
            .get(format!("{base}/api/model/options?include_unconfigured=1"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let nous = options["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["slug"] == "nous")
            .unwrap();
        assert_eq!(nous["models"], json!(expected_models), "{nous}");
        assert_eq!(nous["default_model"], expected_default, "{nous}");
        if expected_models.len() == 1 {
            assert!(nous.get("pricing").is_none() || nous["pricing"].get("z-ai/glm-5.3").is_none());
        }

        let recommended: Value = client
            .get(format!(
                "{base}/api/model/recommended-default?provider=nous"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(recommended["provider"], "nous");
        assert_eq!(recommended["model"], expected_default);
    }
}

#[tokio::test]
async fn dashboard_cold_process_reads_nous_policy_and_pricing_from_disk_mirror() {
    use base64::Engine as _;
    use hermes_providers::pricing::{PricingEntry, UsageBasis};

    let (_dir, root) = test_root();
    let base_url = "https://nous-dashboard-mirror.example/v1";
    let env_key = "dashboard-mirror-key";
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: z-ai/glm-5.3\n  provider: nous\n",
    )
    .unwrap();
    let token = {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(json!({"policy_present": true}).to_string());
        format!("h.{payload}.s")
    };
    std::fs::write(
        root.join(".env"),
        format!("NOUS_API_KEY={env_key}\nNOUS_INFERENCE_BASE_URL={base_url}\n"),
    )
    .unwrap();
    std::fs::write(
        root.join("auth.json"),
        json!({
            "version": 1,
            "providers": {"nous": {"access_token": token}}
        })
        .to_string(),
    )
    .unwrap();
    let rows = std::collections::BTreeMap::from([(
        "openai/gpt-6.2-sol".to_owned(),
        PricingEntry {
            prompt: "0.000003".to_owned(),
            completion: "0.000015".to_owned(),
            usage_multiplier: Some(3.0),
            ..PricingEntry::default()
        },
    )]);
    let basis = UsageBasis {
        model_id: "openai/gpt-6.2-sol".to_owned(),
        name: "GPT 6.2 Sol".to_owned(),
    };
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    // Dashboard pricing reads the profile `.env` credential while the cached-only policy
    // allowlist resolves the stored OAuth token: mirror both credential-scoped catalogs.
    for credential in [env_key, token.as_str()] {
        let scope =
            hermes_providers::live_pricing::pricing_cache_scope("nous", base_url, credential)
                .unwrap();
        assert!(hermes_providers::pricing_mirror::store_catalog(
            &root,
            &scope,
            credential,
            &rows,
            Some(&basis),
            now,
            Some(300.0),
        ));
    }

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // recommended-default reads the cached-only policy allowlist without any prior options read;
    // the disk mirror fills the cold process cache and the blocked default is never suggested.
    let recommended: Value = client
        .get(format!(
            "{base}/api/model/recommended-default?provider=nous"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(recommended["provider"], "nous");
    assert_eq!(recommended["model"], "openai/gpt-6.2-sol");

    let options: Value = client
        .get(format!("{base}/api/model/options?include_unconfigured=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let nous = options["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "nous")
        .unwrap();
    assert_eq!(nous["models"], json!(["openai/gpt-6.2-sol"]), "{nous}");
    assert_eq!(nous["default_model"], "openai/gpt-6.2-sol", "{nous}");
    assert_eq!(nous["pricing"]["openai/gpt-6.2-sol"]["input"], "$3.00");
    assert_eq!(nous["pricing"]["openai/gpt-6.2-sol"]["output"], "$15.00");
    assert!(nous["pricing"].get("z-ai/glm-5.3").is_none(), "{nous}");
}

#[tokio::test]
async fn dashboard_nous_row_attaches_plan_usage_chrome_and_subscription_ids() {
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: z-ai/glm-5.3\n  provider: nous\n",
    )
    .unwrap();
    let base_url = "http://127.0.0.1:43111/v1";
    std::fs::write(
        root.join(".env"),
        format!("NOUS_API_KEY=nous-live-test-key\nNOUS_INFERENCE_BASE_URL={base_url}\n"),
    )
    .unwrap();
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    let now_ms = (now * 1000.0) as i64;
    std::fs::create_dir_all(root.join("cache")).unwrap();
    std::fs::write(
        root.join("cache").join("account_usage.json"),
        json!({
            "providers": {
                "nous": {
                    "provider": "nous",
                    "source": "portal-account",
                    "title": "Nous credits",
                    "plan": "Pro",
                    "fetched_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    "windows": [
                        {"label": "Today", "used_percent": 100.0, "resets_at": null, "scope": "account"},
                        {"label": "This week", "used_percent": 40.0, "resets_at": null, "scope": "account"}
                    ],
                    "details": [],
                    "plan_usage": {
                        "kind": "usage_window",
                        "plan": "Pro",
                        "gauges": [
                            {"label": "day", "left_fraction": 0.0, "style": "red", "resets_at_ms": now_ms + 3_600_000, "scope": "all", "title": "Today"},
                            {"label": "week", "left_fraction": 0.6, "style": "green", "resets_at_ms": now_ms + 86_400_000, "scope": "all", "title": "This week"}
                        ],
                        "subscription_model_ids": [],
                        "featured_model_ids": ["openai/gpt-6.2-sol"],
                        "paused_reason": null,
                        "credits_pay": false
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let scope =
        hermes_providers::live_pricing::pricing_cache_scope("nous", base_url, "nous-live-test-key")
            .unwrap();
    let mut rows = std::collections::BTreeMap::new();
    let entry = |prompt: &str, completion: &str| hermes_providers::pricing::PricingEntry {
        prompt: prompt.to_owned(),
        completion: completion.to_owned(),
        ..Default::default()
    };
    let paid = hermes_providers::pricing::PricingEntry {
        usage_multiplier: Some(3.0),
        ..entry("0.000003", "0.000015")
    };
    rows.insert("openai/gpt-6.2-sol".to_owned(), paid);
    rows.insert("z-ai/glm-5.3".to_owned(), entry("0", "0"));
    let sub = hermes_providers::pricing::PricingEntry {
        billing_mode: Some("subscription".to_owned()),
        ..entry("0.000001", "0.000002")
    };
    rows.insert("anthropic/claude-opus-5.5".to_owned(), sub);
    let cache = hermes_providers::live_pricing::global_pricing_cache();
    cache.store_with_usage_basis(
        &scope,
        "nous-live-test-key",
        rows,
        Some(hermes_providers::pricing::UsageBasis {
            model_id: "z-ai/glm-5.3".to_owned(),
            name: "GLM 5.3".to_owned(),
        }),
        now,
        Some(300.0),
    );

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let options: Value = client
        .get(format!("{base}/api/model/options?include_unconfigured=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let nous = options["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "nous")
        .unwrap();
    assert_eq!(nous["plan_usage"]["kind"], "usage_window", "{nous}");
    assert_eq!(
        nous["usage"]["plan_usage"]["kind"], "usage_window",
        "{nous}"
    );
    assert_eq!(
        nous["usage"]["plan_usage"]["subscription_model_ids"],
        json!(["anthropic/claude-opus-5.5"])
    );
    assert_eq!(
        nous["usage_free_models"],
        json!(["anthropic/claude-opus-5.5", "z-ai/glm-5.3"])
    );
    assert_eq!(nous["usage_multipliers"]["openai/gpt-6.2-sol"], 3.0);
    assert!(nous["usage_multipliers"].get("z-ai/glm-5.3").is_none());
    assert_eq!(nous["usage_basis"], "z-ai/glm-5.3");
    assert_eq!(nous["usage_basis_name"], "GLM 5.3");
    assert_eq!(nous["plan_usage"]["gauges"][0]["style"], "red");
    assert_eq!(nous["plan_usage"]["gauges"][1]["left_fraction"], 0.6);
    assert_eq!(nous["pricing"]["openai/gpt-6.2-sol"]["input"], "$3.00");
}

type HookCall = (String, Option<String>, Option<String>);

struct DashboardPluginUsageHooks {
    calls: Arc<Mutex<Vec<HookCall>>>,
}

#[async_trait]
impl hermes_providers::usage_windows::hooks::AccountUsageHookRunner for DashboardPluginUsageHooks {
    async fn fetch_account_usage(
        &self,
        provider: &str,
        base_url: Option<&str>,
        api_key: Option<&str>,
    ) -> Result<Vec<Value>, String> {
        self.calls.lock().unwrap().push((
            provider.to_owned(),
            base_url.map(str::to_owned),
            api_key.map(str::to_owned),
        ));
        Ok(vec![json!({
            "provider": provider,
            "source": "plugin_usage_api",
            "title": "Plugin limits",
            "plan": "Pro",
            "windows": [{"label": "Weekly", "used_percent": 42.0, "scope": "account"}],
            "details": ["Plugin detail"]
        })])
    }
}

struct RegisteredPluginUsageProfile(&'static str);

impl Drop for RegisteredPluginUsageProfile {
    fn drop(&mut self) {
        hermes_providers::registry::unregister_plugin_profiles(self.0);
    }
}

#[tokio::test]
async fn model_options_non_refresh_warms_registered_plugin_provider_through_hook_fetcher() {
    const OWNER: &str = "dashboard-plugin-usage-owner";
    let _cleanup = RegisteredPluginUsageProfile(OWNER);
    hermes_providers::registry::unregister_plugin_profiles(OWNER);
    hermes_providers::registry::register_plugin_profiles(
        OWNER,
        vec![hermes_providers::registry::PluginProviderProfile {
            owner: OWNER.to_owned(),
            name: "plugusage".to_owned(),
            base_url: "https://plugin.test/v1".to_owned(),
            key_env: Some("PLUG_USAGE_KEY".to_owned()),
            aliases: Vec::new(),
            api_mode: None,
            display_name: None,
            model: Some("plugin-model".to_owned()),
        }],
    )
    .unwrap();
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: plugin-model\n  provider: openrouter\nproviders:\n  plugusage:\n    name: Plugin Usage\n    base_url: https://plugin.test/v1\n    model: plugin-model\n    key_env: PLUG_USAGE_KEY\n",
    )
    .unwrap();
    std::fs::write(root.join(".env"), "PLUG_USAGE_KEY=plugin-hook-key\n").unwrap();
    let base_now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    let fake_clock: Arc<dyn hermes_runtime::clock::Clock> =
        Arc::new(hermes_runtime::clock::FakeClock::new(base_now));
    let usage_worker = hermes_providers::background::ManualWorker::new();
    let primary_calls = Arc::new(AtomicUsize::new(0));
    let primary: Arc<dyn hermes_providers::usage_windows::warm::UsageFetcher> =
        Arc::new(DashboardUsageFetcher {
            calls: Arc::clone(&primary_calls),
        });
    let hooks = Arc::new(DashboardPluginUsageHooks {
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let hook_fetcher: Arc<dyn hermes_providers::usage_windows::warm::UsageFetcher> = Arc::new(
        hermes_providers::usage_windows::hooks::HookUsageFetcher::new(root.clone(), hooks.clone()),
    );
    let warmer = Arc::new(
        hermes_providers::usage_windows::warm::UsageWarmer::new(
            root.clone(),
            primary,
            fake_clock,
            Arc::new(usage_worker.clone()),
        )
        .with_hook_fetcher(hook_fetcher),
    );
    let dashboard_state = dashboard(None);
    dashboard_state.set_usage_warmer(warmer);
    let state = test_state(&root, dashboard_state, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let options: Value = client
        .get(format!("{base}/api/model/options?include_unconfigured=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = options["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "plugusage")
        .unwrap();
    assert_eq!(row["authenticated"], true);
    assert_eq!(
        usage_worker.pending_names(),
        ["hermes-account-usage-refresh"]
    );
    assert_eq!(usage_worker.run_pending(), 1);
    assert_eq!(primary_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        hooks.calls.lock().unwrap().as_slice(),
        [(
            "plugusage".to_owned(),
            Some("https://plugin.test/v1".to_owned()),
            Some("plugin-hook-key".to_owned())
        )]
    );
    let cached = hermes_providers::usage_windows::load_usage_cache(&root);
    assert_eq!(
        cached.provider("plugusage").unwrap().windows[0].used_percent,
        Some(42.0)
    );

    let second: Value = client
        .get(format!("{base}/api/model/options?include_unconfigured=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = second["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "plugusage")
        .unwrap();
    assert_eq!(row["usage"]["windows"][0]["used_percent"], 42.0);
    assert_eq!(usage_worker.pending(), 0, "usage refresh throttled");
}

struct FakePortalAccountSeams {
    document: Value,
    account: Value,
}

impl hermes_providers::nous_account::PortalAccountSeams for FakePortalAccountSeams {
    fn auth_document(
        &self,
        _profile: &std::path::Path,
    ) -> Result<Option<Value>, hermes_providers::nous_account::PortalAccountError> {
        Ok(Some(self.document.clone()))
    }

    fn fetch_account(
        &self,
        _portal_base_url: &str,
        _token: &str,
    ) -> Result<Value, hermes_providers::nous_account::PortalAccountError> {
        Ok(self.account.clone())
    }

    fn env(&self, _profile: &std::path::Path, _name: &str) -> Option<String> {
        None
    }
}

#[tokio::test]
async fn dashboard_nous_row_reads_plan_usage_from_normalized_account_snapshot_cache() {
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: z-ai/glm-5.3\n  provider: nous\n",
    )
    .unwrap();
    std::fs::write(root.join(".env"), "NOUS_API_KEY=nous-live-test-key\n").unwrap();
    let auth = json!({
        "version": 1,
        "providers": {
            "nous": {
                "access_token": "opaque-snapshot-token",
                "portal_base_url": "https://portal.example.test"
            }
        }
    });
    std::fs::write(root.join("auth.json"), auth.to_string()).unwrap();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let seams = FakePortalAccountSeams {
        document: auth,
        account: json!({
            "subscription": {"plan": "Window Plan"},
            "paid_service_access": {
                "allowed": true,
                "paid_access": true,
                "purchased_credits_remaining": 5.0
            },
            "usage_window": {
                "gauges": [
                    {"id": "day", "scope": "all", "label": "Today", "used_bp": 5000,
                     "resets_at_ms": now_ms + 3_600_000},
                    {"id": "week", "scope": "all", "label": "This week", "used_bp": 2500,
                     "resets_at_ms": now_ms + 86_400_000}
                ],
                "featured_model_ids": ["openai/gpt-6.2-sol"],
                "keep_going_on_credits": true
            }
        }),
    };
    hermes_providers::nous_account::reset_nous_portal_account_info_cache(&root);
    let info = hermes_providers::nous_account::get_nous_portal_account_info_with(
        &root,
        &seams,
        &hermes_providers::nous_account::PortalAccountOptions {
            force_fresh: true,
            ..hermes_providers::nous_account::PortalAccountOptions::default()
        },
    );
    assert_eq!(info.org_slug, None);
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let options: Value = admin_client()
        .get(format!("{base}/api/model/options?include_unconfigured=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let nous = options["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "nous")
        .unwrap();
    assert_eq!(nous["plan_usage"]["kind"], "usage_window", "{nous}");
    assert_eq!(
        nous["usage"]["plan_usage"]["kind"], "usage_window",
        "{nous}"
    );
    assert_eq!(
        nous["plan_usage"]["plan"].as_str(),
        Some("Window Plan"),
        "{nous}"
    );
    assert_eq!(
        nous["plan_usage"]["gauges"].as_array().unwrap().len(),
        2,
        "{nous}"
    );
    assert_eq!(
        nous["plan_usage"]["gauges"][0]["left_fraction"], 0.5,
        "{nous}"
    );
    hermes_providers::nous_account::reset_nous_portal_account_info_cache(&root);
}
