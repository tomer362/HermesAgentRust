//! Loopback tests for dashboard model catalog metadata, credential-pool/quota/usage summaries
//! and main/auxiliary/MoA assignment persistence.

use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use serde_json::{Value, json};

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
