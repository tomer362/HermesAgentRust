//! Loopback HTTP tests for the dashboard ops/health diagnostics, logs viewer, insights/usage
//! analytics, security/egress/debug endpoints, bounded action status, safe git read routes,
//! skills lock, memory-provider setup status and plugin hub/catalog status.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use rusqlite::params;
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

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn assert_no_secret(body: &Value, secrets: &[&str]) {
    let text = body.to_string();
    for secret in secrets {
        assert!(!text.contains(secret), "secret {secret:?} leaked in {text}");
    }
}

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn dashboard_ops_logs_security_egress_debug_and_actions_routes() {
    let (_dir, root) = test_root();
    std::fs::create_dir_all(root.join("logs")).unwrap();
    std::fs::create_dir_all(root.join("checkpoints/sess-1/nested")).unwrap();
    std::fs::create_dir_all(root.join("plugins/demo")).unwrap();
    std::fs::create_dir_all(root.join("proxy")).unwrap();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: test-model\n  provider: openai\nsecurity:\n  redact_secrets: false\n  website_blocklist:\n    enabled: true\n    domains: [evil.example]\n  acked_advisories: [shai-hulud-2026-05]\nproviders:\n  box:\n    api_key: sk-literal-config-secret\nproxy:\n  enabled: true\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".env"),
        "CUSTOM_SECRET=super-secret-env-value\nDEMO_API_KEY=plugin-secret-value\n",
    )
    .unwrap();
    std::fs::write(
        root.join("logs/agent.log"),
        "2026-01-01 10:00:00,000 INFO agent: started with token sk-De2fDe2fDe2fDe2fDe2fDe2f\n\
         2026-01-01 10:00:01,000 ERROR tools: failed https://user:hunter2pw@example.test/?token=abc123\n\
         continuation sk-De2fDe2fDe2fDe2fDe2fDe2f\n\
         2026-01-01 10:00:02,000 INFO cron: quiet line\n",
    )
    .unwrap();
    std::fs::write(
        root.join("plugins/demo/requirements.txt"),
        "requests==2.32.3\nloose>=1.0\n",
    )
    .unwrap();
    std::fs::write(
        root.join("config.yaml"),
        format!(
            "{}\nmcp_servers:\n  tools:\n    command: npx\n    args: [\"-y\", \"@scope/pkg@1.2.3\"]\n",
            std::fs::read_to_string(root.join("config.yaml")).unwrap()
        ),
    )
    .unwrap();
    std::fs::write(root.join("checkpoints/sess-1/a.json"), "12345").unwrap();
    std::fs::write(root.join("checkpoints/sess-1/nested/b.json"), "123").unwrap();
    std::fs::write(root.join("proxy/proxy.yaml"), "proxy: {}\n").unwrap();
    std::fs::write(root.join("proxy/ca.crt"), "ca").unwrap();
    std::fs::write(
        root.join("proxy/mappings.json"),
        r#"{"tokens":[{"proxy_token":"sk-proj-1234567890abcdef","env_name":"OPENAI_API_KEY","upstream_hosts":["api.openai.com"]}]}"#,
    )
    .unwrap();

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();
    let secrets = [
        "sk-literal-config-secret",
        "super-secret-env-value",
        "plugin-secret-value",
        "sk-De2fDe2fDe2fDe2fDe2fDe2f",
        "hunter2pw",
        "abc123",
        "sk-proj-1234567890abcdef",
    ];

    // Authentication fails closed on every new diagnostic/action surface.
    for path in [
        "/api/ops/health",
        "/api/logs?file=agent",
        "/api/logs/files",
        "/api/security/status",
        "/api/egress/status",
        "/api/ops/debug-info",
        "/api/ops/checkpoints",
        "/api/actions/doctor/status",
    ] {
        let response = anonymous.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    for path in [
        "/api/ops/doctor",
        "/api/ops/security-audit",
        "/api/ops/prompt-size",
        "/api/ops/dump",
        "/api/ops/config-migrate",
        "/api/ops/debug-share",
    ] {
        let response = anonymous
            .post(format!("{base}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }

    // Health diagnostics summarize checks/counts without leaking values.
    let health: Value = client
        .get(format!("{base}/api/ops/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["profile"], json!("tester"));
    assert_eq!(health["config_parse_ok"], json!(true));
    assert!(
        health["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["name"] == "config")
    );
    assert!(
        health["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["name"] == "sessions")
    );
    assert!(
        health["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["name"] == "security")
    );
    assert_no_secret(&health, &secrets);

    // Logs: redaction, validation, level/component/search filters, inventory.
    let logs: Value = client
        .get(format!("{base}/api/logs?file=agent&lines=50"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(logs["redacted"], json!(true));
    let lines = logs["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 4);
    assert_no_secret(&logs, &secrets);
    assert!(
        lines
            .iter()
            .any(|line| line.as_str().unwrap().contains("INFO agent"))
    );
    let errors: Value = client
        .get(format!("{base}/api/logs?file=agent&level=ERROR"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(errors["lines"].as_array().unwrap().len(), 2);
    assert!(
        errors["lines"][1]
            .as_str()
            .unwrap()
            .contains("continuation")
    );
    let tools: Value = client
        .get(format!("{base}/api/logs?file=agent&component=tools"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tools["lines"].as_array().unwrap().len(), 2);
    let searched: Value = client
        .get(format!("{base}/api/logs?file=agent&search=quiet"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(searched["lines"].as_array().unwrap().len(), 1);
    let long_search = format!("file=agent&search={}", "x".repeat(300));
    for query in [
        "file=unknown".to_owned(),
        "file=agent&level=NOPE".to_owned(),
        "file=agent&component=unknown".to_owned(),
        "file=agent&lines=abc".to_owned(),
        "file=agent&since=bogus".to_owned(),
        long_search,
    ] {
        let response = client
            .get(format!("{base}/api/logs?{query}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
    }
    let files: Value = client
        .get(format!("{base}/api/logs/files"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let agent_file = files["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "agent")
        .unwrap();
    assert_eq!(agent_file["available"], json!(true));
    assert_eq!(agent_file["filename"], json!("agent.log"));
    assert!(agent_file["path"].as_str().unwrap().ends_with("agent.log"));
    let missing: Value = client
        .get(format!("{base}/api/logs?file=gateway"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(missing["lines"], json!([]));

    // Security status: local advisory/ack/config/vault/supply-chain inventory.
    let security: Value = client
        .get(format!("{base}/api/security/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(security["advisories"]["active"], json!([]));
    assert_eq!(
        security["advisories"]["acked"],
        json!(["shai-hulud-2026-05"])
    );
    assert_eq!(security["config"]["redact_secrets"], json!(false));
    assert_eq!(security["config"]["website_blocklist_enabled"], json!(true));
    assert_eq!(security["config"]["website_blocklist_domains"], json!(1));
    assert_eq!(security["vault"]["initialized"], json!(false));
    let components = security["supply_chain"]["components"].as_array().unwrap();
    assert!(components.iter().any(|component| {
        component["package"] == "requests"
            && component["version"] == "2.32.3"
            && component["source"] == "plugin:demo"
    }));
    assert!(components.iter().any(|component| {
        component["package"] == "@scope/pkg"
            && component["ecosystem"] == "npm"
            && component["source"] == "mcp:tools"
    }));
    assert_no_secret(&security, &secrets);

    // Egress status masks proxy tokens and reports configured/stopped state.
    let egress: Value = client
        .get(format!("{base}/api/egress/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(egress["enabled"], json!(true));
    assert_eq!(egress["configured"], json!(true));
    assert_eq!(egress["listening"], json!(false));
    assert_eq!(egress["tokens_included"], json!(false));
    assert_eq!(egress["mappings"][0]["env_name"], json!("OPENAI_API_KEY"));
    assert_eq!(egress["mappings"][0]["token_preview"], json!("sk-p...cdef"));
    assert!(
        egress["text"]
            .as_str()
            .unwrap()
            .contains("Egress proxy status")
    );
    assert!(
        egress["text"]
            .as_str()
            .unwrap()
            .contains("Next: run `hermes egress start`")
    );
    assert_no_secret(&egress, &secrets);

    // Debug info lists config/env key names only and never values.
    let debug: Value = client
        .get(format!("{base}/api/ops/debug-info"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(debug["redacted"], json!(true));
    let keys = debug["info"]["config_keys"].as_array().unwrap();
    assert!(keys.iter().any(|key| key == "providers.box.api_key"));
    let env_keys = debug["info"]["env_keys_present"].as_array().unwrap();
    assert!(env_keys.iter().any(|key| key == "CUSTOM_SECRET"));
    assert_no_secret(&debug, &secrets);
    assert!(
        debug["text"]
            .as_str()
            .unwrap()
            .contains("providers.box.api_key")
    );

    // Checkpoints inventory.
    let checkpoints: Value = client
        .get(format!("{base}/api/ops/checkpoints"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(checkpoints["sessions"][0]["session"], json!("sess-1"));
    assert_eq!(checkpoints["sessions"][0]["files"], json!(2));
    assert_eq!(checkpoints["sessions"][0]["bytes"], json!(8));

    // Action POSTs record bounded, redacted output pollable through /api/actions/{name}/status.
    for (path, name) in [
        ("/api/ops/doctor", "doctor"),
        ("/api/ops/security-audit", "security-audit"),
        ("/api/ops/prompt-size", "prompt-size"),
        ("/api/ops/dump", "dump"),
        ("/api/ops/config-migrate", "config-migrate"),
    ] {
        let response = client.post(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["name"], json!(name));
        assert_eq!(body["running"], json!(false));
        let status: Value = client
            .get(format!("{base}/api/actions/{name}/status?lines=5"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["name"], json!(name));
        assert_eq!(status["running"], json!(false));
        assert_eq!(status["exit_code"], json!(0), "{name}: {status}");
        assert!(!status["lines"].as_array().unwrap().is_empty());
        assert_no_secret(&status, &secrets);
    }
    let doctor_status: Value = client
        .get(format!("{base}/api/actions/doctor/status?lines=10"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        doctor_status["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap().contains("config"))
    );
    let dump_status: Value = client
        .get(format!("{base}/api/actions/dump/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        dump_status["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap().contains("providers.box.api_key"))
    );
    assert_eq!(
        client
            .get(format!("{base}/api/actions/unknown/status"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .get(format!("{base}/api/actions/doctor/status?lines=abc"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    // Debug share requires explicit consent; uploading is a bounded gap (501).
    let no_consent = client
        .post(format!("{base}/api/ops/debug-share"))
        .json(&json!({"lines": 10}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_consent.status(), StatusCode::BAD_REQUEST);
    let consented = client
        .post(format!("{base}/api/ops/debug-share"))
        .json(&json!({"consent": true, "lines": 10}))
        .send()
        .await
        .unwrap();
    assert_eq!(consented.status(), StatusCode::NOT_IMPLEMENTED);
    let audit = std::fs::read_to_string(root.join("logs/dashboard-auth.log")).unwrap();
    assert!(audit.contains("\"event\":\"ops_action\""), "{audit}");
    assert!(audit.contains("\"event\":\"debug_share\""), "{audit}");
    assert_no_secret(&json!(audit), &secrets);

    // Cookie-authenticated action POSTs still obey the same-origin CSRF guard.
    let browser = no_redirect_client();
    let login = browser
        .post(format!("{base}/auth/password-login"))
        .json(&json!({"provider": "session-token", "password": TOKEN}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = login
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| value.split(';').next().map(str::to_owned))
        .unwrap();
    let cross_origin = browser
        .post(format!("{base}/api/ops/doctor"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "http://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn dashboard_insights_and_analytics_routes() {
    let (_dir, root) = test_root();
    let now = now_secs();
    let session_id: SessionId = "session-a".parse().unwrap();
    {
        let mut session = SqliteSession::open(root.clone(), session_id.clone(), false)
            .await
            .unwrap();
        session
            .append(&[Message::User {
                content: "hello world".to_owned(),
            }])
            .await
            .unwrap();
    }
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE session_metadata SET source = 'cli', started_at = ?1, ended_at = ?1 + 600, \
             input_tokens = 700, output_tokens = 300, api_call_count = 2, \
             estimated_cost_usd = 0.5, cost_status = 'estimated', \
             cost_source = 'official_docs_snapshot' WHERE session_id = 'session-a'",
            params![now - 100.0],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session_model_usage(session_id, model, input_tokens, output_tokens, \
             cache_read_tokens, cache_write_tokens, reasoning_tokens, estimated_cost_usd, \
             actual_cost_usd, api_call_count, cost_status, cost_source) \
             VALUES(?1, 'deepseek-chat', 700, 300, 0, 0, 0, 0.5, 0, 2, 'estimated', 'official_docs_snapshot')",
            params!["session-a"],
        )
        .unwrap();
    drop(connection);

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();
    assert_eq!(
        anonymous
            .get(format!("{base}/api/insights"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let insights: Value = client
        .get(format!("{base}/api/insights?days=30&source=cli"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(insights["days"], json!(30));
    assert_eq!(insights["source"], json!("cli"));
    assert_eq!(insights["empty"], json!(false));
    assert_eq!(insights["overview"]["total_sessions"], json!(1));
    assert_eq!(insights["overview"]["total_tokens"], json!(1000));
    assert_eq!(insights["models"][0]["model"], json!("deepseek-chat"));
    assert_eq!(insights["models"][0]["total_tokens"], json!(1000));
    assert_eq!(insights["platforms"][0]["platform"], json!("cli"));

    let empty: Value = client
        .get(format!("{base}/api/insights?source=telegram"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty["empty"], json!(true));
    assert_eq!(empty["overview"]["total_sessions"], json!(0));

    let usage: Value = client
        .get(format!("{base}/api/analytics/usage?days=30"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(usage["period_days"], json!(30));
    assert_eq!(usage["totals"]["total_sessions"], json!(1));
    assert_eq!(usage["totals"]["total_tokens"], json!(1000));
    assert_eq!(usage["by_model"][0]["model"], json!("deepseek-chat"));
    assert_eq!(usage["by_model"][0]["provider"], json!(""));
    let daily = usage["daily"].as_array().unwrap();
    assert_eq!(daily.len(), 1, "{usage}");
    assert_eq!(daily[0]["input_tokens"], json!(700));
    assert_eq!(daily[0]["output_tokens"], json!(300));
    assert_eq!(daily[0]["sessions"], json!(1));
    assert_eq!(daily[0]["api_calls"], json!(2));
    assert_eq!(usage["by_task"], json!([]));

    let models: Value = client
        .get(format!("{base}/api/analytics/models?days=30"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(models["period_days"], json!(30));
    assert_eq!(models["models"][0]["model"], json!("deepseek-chat"));
    assert_eq!(models["models"][0]["provider"], json!(""));
    assert_eq!(models["models"][0]["actual_cost"], json!(0.0));
    assert_eq!(models["totals"]["distinct_models"], json!(1));

    let long_source = format!("source={}", "x".repeat(100));
    for query in [
        "days=0".to_owned(),
        "days=400".to_owned(),
        "days=abc".to_owned(),
        long_source,
    ] {
        let response = client
            .get(format!("{base}/api/analytics/usage?{query}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
    }
}

#[tokio::test]
async fn dashboard_insights_corrupt_store_returns_structured_503() {
    let (_dir, root) = test_root();
    std::fs::write(root.join("sessions.sqlite3"), b"not a sqlite database").unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    for path in [
        "/api/insights",
        "/api/analytics/usage",
        "/api/analytics/models",
    ] {
        let response = client
            .get(format!("{base}{path}?days=7"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["detail"]["error"], json!("state_db_corrupt"));
    }
}

#[tokio::test]
async fn dashboard_models_analytics_folds_aux_attaches_tool_calls_and_capabilities() {
    let (_dir, root) = test_root();
    let now = now_secs();
    std::fs::write(
        root.join("models_dev_cache.json"),
        json!({
            "openai": {
                "id": "openai",
                "name": "OpenAI",
                "models": {
                    "main-model": {
                        "id": "main-model",
                        "name": "Main Model",
                        "family": "fixture-family",
                        "reasoning": true,
                        "tool_call": true,
                        "attachment": true,
                        "modalities": {"input": ["text", "image"], "output": ["text"]},
                        "limit": {"context": 123456, "output": 4096}
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let session_id: SessionId = "session-analytics".parse().unwrap();
    {
        let mut session = SqliteSession::open(root.clone(), session_id.clone(), false)
            .await
            .unwrap();
        session
            .append(&[Message::User {
                content: "hello".to_owned(),
            }])
            .await
            .unwrap();
    }
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE session_metadata SET source = 'cli', model = 'main-model', \
             billing_provider = 'openai-api', started_at = ?1, ended_at = ?1 + 60, \
             input_tokens = 150, output_tokens = 15, api_call_count = 2, tool_call_count = 2, \
             estimated_cost_usd = 0.5, cost_status = 'estimated', \
             cost_source = 'official_docs_snapshot' WHERE session_id = 'session-analytics'",
            params![now - 100.0],
        )
        .unwrap();
    connection
        .execute_batch(&format!(
            "INSERT INTO session_model_usage(session_id, model, billing_provider, task, \
             input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, \
             estimated_cost_usd, actual_cost_usd, api_call_count, cost_status, cost_source, last_seen) \
             VALUES
             ('session-analytics', 'main-model', 'openai-api', '', 100, 10, 0, 0, 0, 0.4, 0, 1, 'estimated', 'official_docs_snapshot', {now}),
             ('session-analytics', 'main-model', 'openai-api', 'vision', 50, 5, 0, 0, 0, 0.05, 0, 1, 'estimated', 'official_docs_snapshot', {now}),
             ('session-analytics', 'aux-only-model', 'gemini', 'compression', 70, 7, 0, 0, 0, 0.02, 0, 1, 'estimated', 'official_docs_snapshot', {now});"
        ))
        .unwrap();
    drop(connection);

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let models: Value = client
        .get(format!("{base}/api/analytics/models?days=30"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = models["models"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{models}");
    // One folded row per (model, provider): aux tasks on main-model fold into its pair and
    // sort by token volume, with the aux-only model visible after it.
    let main = rows
        .iter()
        .find(|row| row["model"] == "main-model")
        .unwrap();
    assert_eq!(main["provider"], "openai-api");
    assert_eq!(main["input_tokens"], 150);
    assert_eq!(main["output_tokens"], 15);
    assert_eq!(main["sessions"], 1);
    assert_eq!(main["tool_calls"], 2);
    assert_eq!(main["capabilities"]["supports_tools"], true);
    assert_eq!(main["capabilities"]["supports_vision"], true);
    assert_eq!(main["capabilities"]["supports_reasoning"], true);
    assert_eq!(main["capabilities"]["context_window"], 123456);
    assert_eq!(main["capabilities"]["model_family"], "fixture-family");
    let aux = rows
        .iter()
        .find(|row| row["model"] == "aux-only-model")
        .unwrap();
    assert_eq!(aux["provider"], "gemini");
    assert_eq!(aux["input_tokens"], 70);
    assert_eq!(aux["sessions"], 1);
    assert_eq!(aux["tool_calls"], 0);
    assert_eq!(aux["capabilities"], json!({}));
    assert_eq!(models["totals"]["distinct_models"], 2);
    assert_eq!(models["totals"]["total_sessions"], 1);
    assert_eq!(models["totals"]["total_tool_calls"], 2);

    let usage: Value = client
        .get(format!("{base}/api/analytics/usage?days=30"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let main = usage["by_model"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model"] == "main-model")
        .unwrap();
    assert_eq!(main["tool_calls"], 2);
    assert_eq!(main["input_tokens"], 150);
    assert_eq!(usage["totals"]["distinct_models"], 2);
    assert_eq!(usage["by_task"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn dashboard_git_safe_read_routes() {
    let (_dir, root) = test_root();
    let repo = _dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("a.txt"), "one\ntwo\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &[
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=Tester",
            "commit",
            "-qm",
            "init",
        ],
    );
    std::fs::write(repo.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    std::fs::write(repo.join("new.py"), "print(1)\nprint(2)\n").unwrap();

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();
    let path = repo.display().to_string();

    assert_eq!(
        anonymous
            .get(format!("{base}/api/git/status"))
            .query(&[("path", path.as_str())])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let status: Value = client
        .get(format!("{base}/api/git/status"))
        .query(&[("path", path.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status["branch"].is_string(), "{status}");
    assert_eq!(status["changed"], json!(2));
    assert_eq!(status["untracked"], json!(1));
    assert!(
        status["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["path"] == "a.txt" && row["unstaged"] == json!(true) })
    );
    assert!(
        status["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["path"] == "new.py" && row["untracked"] == json!(true) })
    );

    let worktrees: Value = client
        .get(format!("{base}/api/git/worktrees"))
        .query(&[("path", path.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!worktrees["worktrees"].as_array().unwrap().is_empty());
    let branches: Value = client
        .get(format!("{base}/api/git/branches"))
        .query(&[("path", path.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let branch_name = status["branch"].as_str().unwrap();
    assert!(
        branches["branches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == branch_name && row["checkedOut"] == json!(true))
    );
    let base_branches: Value = client
        .get(format!("{base}/api/git/base-branches"))
        .query(&[("path", path.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!base_branches["branches"].as_array().unwrap().is_empty());

    let review: Value = client
        .get(format!("{base}/api/git/review/list"))
        .query(&[("path", path.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(review["files"].as_array().unwrap().len(), 2);
    assert_eq!(review["base"], Value::Null);

    let diff: Value = client
        .get(format!("{base}/api/git/review/diff"))
        .query(&[("path", path.as_str()), ("file", "a.txt")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(diff["diff"].as_str().unwrap().contains("+three"));
    let file_diff: Value = client
        .get(format!("{base}/api/git/file-diff"))
        .query(&[("path", path.as_str()), ("file", "a.txt")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(file_diff["diff"].as_str().unwrap().contains("+three"));
    let new_diff: Value = client
        .get(format!("{base}/api/git/review/diff"))
        .query(&[("path", path.as_str()), ("file", "new.py")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(new_diff["diff"].as_str().unwrap().contains("+print(1)"));

    let rev: Value = client
        .get(format!("{base}/api/git/review/rev-parse"))
        .query(&[("path", path.as_str()), ("ref", "HEAD")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(matches!(rev["sha"].as_str().unwrap().len(), 40 | 64));
    let context: Value = client
        .get(format!("{base}/api/git/review/commit-context"))
        .query(&[("path", path.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(context["diff"].as_str().unwrap().contains("+three"));
    assert!(context["recent"].as_str().unwrap().contains("init"));

    let invalid_file = client
        .get(format!("{base}/api/git/review/diff"))
        .query(&[("path", path.as_str()), ("file", "../outside.txt")])
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_file.status(), StatusCode::BAD_REQUEST);
    let invalid_scope = client
        .get(format!("{base}/api/git/review/list"))
        .query(&[("path", path.as_str()), ("scope", "bogus")])
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_scope.status(), StatusCode::BAD_REQUEST);
    let missing = client
        .get(format!("{base}/api/git/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    let bad_ref = client
        .get(format!("{base}/api/git/review/rev-parse"))
        .query(&[("path", path.as_str()), ("ref", "--all")])
        .send()
        .await
        .unwrap();
    assert_eq!(bad_ref.status(), StatusCode::BAD_REQUEST);

    // A plain directory is not a repo: status returns null, not an error.
    let plain = _dir.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let non_repo: Value = client
        .get(format!("{base}/api/git/status"))
        .query(&[("path", plain.display().to_string())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(non_repo, Value::Null);
}

#[tokio::test]
async fn dashboard_skills_lock_memory_setup_and_plugins_status() {
    let (_dir, root) = test_root();
    std::fs::create_dir_all(root.join("skills/dir-name")).unwrap();
    std::fs::write(
        root.join("skills/dir-name/SKILL.md"),
        "---\nname: shown-name\ndescription: test skill\n---\n\n# Shown\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("plugins/demo")).unwrap();
    std::fs::write(
        root.join("plugins/demo/plugin.yaml"),
        "name: demo\nversion: 1.2.3\ndescription: Demo plugin\nprovides_tools: [demo_tool]\nrequires_env: [DEMO_API_KEY]\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("plugins/fake")).unwrap();
    std::fs::write(
        root.join("plugins/fake/config_schema.json"),
        r#"{"name":"fake","label":"Fake Provider","fields":[{"key":"workspace","label":"Workspace","kind":"text","default":"ws"}]}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: test-model\nplugins:\n  enabled: [demo]\ndashboard:\n  hidden_plugins: [demo]\nmemory:\n  provider: \"\"\n",
    )
    .unwrap();
    std::fs::write(root.join(".env"), "DEMO_API_KEY=plugin-secret-value\n").unwrap();

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    for (method, path) in [
        ("PUT", "/api/skills/lock"),
        ("POST", "/api/memory/providers/fake/setup"),
        ("GET", "/api/dashboard/plugins/hub"),
        ("GET", "/api/dashboard/plugins/catalog"),
        ("GET", "/api/dashboard/plugins/rescan"),
    ] {
        let request = match method {
            "PUT" => anonymous.put(format!("{base}{path}")),
            "POST" => anonymous.post(format!("{base}{path}")),
            _ => anonymous.get(format!("{base}{path}")),
        };
        let response = request.send().await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
    }

    // Skills lock is keyed by the skill's directory name and surfaced on GET /api/skills.
    let response = client
        .put(format!("{base}/api/skills/lock"))
        .json(&json!({"name": "shown-name", "locked": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"ok": true, "name": "shown-name", "locked": true})
    );
    let usage_text = std::fs::read_to_string(root.join("skills/.usage.json")).unwrap();
    assert!(usage_text.contains("\"dir-name\""), "{usage_text}");
    assert!(usage_text.contains("\"locked\": true"), "{usage_text}");
    let skills: Value = client
        .get(format!("{base}/api/skills"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = skills
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "shown-name")
        .unwrap();
    assert_eq!(row["locked"], json!(true));
    let unlock = client
        .put(format!("{base}/api/skills/lock"))
        .json(&json!({"name": "shown-name", "locked": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(unlock.status(), StatusCode::OK);
    let unknown = client
        .put(format!("{base}/api/skills/lock"))
        .json(&json!({"name": "ghost", "locked": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    let missing_flag = client
        .put(format!("{base}/api/skills/lock"))
        .json(&json!({"name": "shown-name"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_flag.status(), StatusCode::BAD_REQUEST);
    std::fs::write(root.join("skills/.usage.json"), "{not json").unwrap();
    let corrupt_list: Value = client
        .get(format!("{base}/api/skills"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(corrupt_list[0]["locked"], json!(false));
    let corrupt_lock = client
        .put(format!("{base}/api/skills/lock"))
        .json(&json!({"name": "shown-name", "locked": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(corrupt_lock.status(), StatusCode::INTERNAL_SERVER_ERROR);

    // Memory provider setup reports readiness/declared-steps without executing commands.
    let setup: Value = client
        .post(format!("{base}/api/memory/providers/fake/setup"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(setup["ok"], json!(true));
    assert_eq!(setup["provider"], json!("fake"));
    assert_eq!(setup["executed"], json!(false));
    assert_eq!(setup["results"][0]["status"], json!("no_declared_steps"));
    assert_eq!(setup["status"]["name"], json!("fake"));
    assert_no_secret(&setup, &["plugin-secret-value"]);
    let setup_values = client
        .post(format!("{base}/api/memory/providers/fake/setup"))
        .json(&json!({"values": {"workspace": "changed"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(setup_values.status(), StatusCode::BAD_REQUEST);
    let setup_unknown = client
        .post(format!("{base}/api/memory/providers/ghost/setup"))
        .send()
        .await
        .unwrap();
    assert_eq!(setup_unknown.status(), StatusCode::NOT_FOUND);

    // Plugin hub/catalog/rescan report native manifest discovery and memory provider options.
    let hub: Value = client
        .get(format!("{base}/api/dashboard/plugins/hub"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let plugin = hub["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "demo")
        .unwrap();
    assert_eq!(plugin["runtime_status"], json!("enabled"));
    assert_eq!(plugin["enabled"], json!(true));
    assert_eq!(plugin["provides_tools"], json!(["demo_tool"]));
    assert_eq!(plugin["user_hidden"], json!(true));
    assert_eq!(plugin["requires_env"], json!(["DEMO_API_KEY"]));
    assert!(
        hub["providers"]["memory_options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "fake")
    );
    assert_no_secret(&hub, &["plugin-secret-value"]);
    let catalog: Value = client
        .get(format!("{base}/api/dashboard/plugins/catalog"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(catalog["catalog_available"], json!(false));
    assert!(
        catalog["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "demo" && row["installed"] == json!(true))
    );
    let rescan: Value = client
        .get(format!("{base}/api/dashboard/plugins/rescan"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rescan["ok"], json!(true));
    assert!(rescan["count"].as_u64().unwrap() >= 1);
}
