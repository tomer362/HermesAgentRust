//! Loopback tests for the dashboard routes depth slice: themes/fonts, dashboard plugin
//! discovery/assets/visibility, raw config + env credential lifecycle, cron UI/blueprints,
//! profile-guarded git mutations, profile-scoped logs/ops/analytics and profile fan-out.

use std::path::{Path, PathBuf};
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

fn create_sibling_profile(state_root: &Path, name: &str, config: &str) -> PathBuf {
    let dir = state_root.join("profiles").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.yaml"), config).unwrap();
    dir
}

fn git(repo: &Path, args: &[&str]) -> String {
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
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_repo(repo: &Path) {
    std::fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "core.autocrlf", "false"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "Test"]);
}

#[tokio::test]
async fn dashboard_themes_fonts_plugins_assets_visibility_and_raw_config() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    std::fs::write(
        root.join("config.yaml"),
        "# keep top comment\nmodel:\n  default: old-model\nplugins:\n  enabled: [demo]\n",
    )
    .unwrap();
    let themes_dir = root.join("dashboard-themes");
    std::fs::create_dir_all(&themes_dir).unwrap();
    std::fs::write(
        themes_dir.join("ocean.yaml"),
        "name: ocean\nlabel: Ocean\npalette:\n  background:\n    hex: \"#0a1628\"\n    alpha: 1.0\nlayout:\n  density: spacious\n",
    )
    .unwrap();
    std::fs::write(themes_dir.join("broken.yaml"), "name: [bad\n").unwrap();
    let dashboard_dir = root.join("plugins/demo/dashboard");
    std::fs::create_dir_all(dashboard_dir.join("dist")).unwrap();
    std::fs::write(
        dashboard_dir.join("manifest.json"),
        r#"{"name":"demo","label":"Demo","description":"Demo dashboard plugin","entry":"dist/index.js","api":"plugin_api.py"}"#,
    )
    .unwrap();
    std::fs::write(dashboard_dir.join("dist/index.js"), "export {};\n").unwrap();
    std::fs::write(dashboard_dir.join("plugin_api.py"), "raise SystemExit\n").unwrap();

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    for (method, path) in [
        ("PUT", "/api/dashboard/theme"),
        ("PUT", "/api/dashboard/font"),
        ("POST", "/api/dashboard/plugins/demo/visibility"),
        ("PUT", "/api/config/raw"),
    ] {
        let response = match method {
            "POST" => anonymous.post(format!("{base}{path}")),
            _ => anonymous.put(format!("{base}{path}")),
        };
        let response = response.json(&json!({})).send().await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
    }

    let themes: Value = client
        .get(format!("{base}/api/dashboard/themes"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(themes["active"], json!("default"));
    let rows = themes["themes"].as_array().unwrap();
    assert!(rows.iter().any(|row| row["name"] == "default"));
    let ocean = rows.iter().find(|row| row["name"] == "ocean").unwrap();
    assert_eq!(ocean["label"], json!("Ocean"));
    assert_eq!(
        ocean["definition"]["palette"]["background"]["hex"],
        json!("#0a1628")
    );
    assert_eq!(ocean["definition"]["layout"]["density"], json!("spacious"));

    let set_theme = client
        .put(format!("{base}/api/dashboard/theme"))
        .json(&json!({"name": "ocean"}))
        .send()
        .await
        .unwrap();
    assert_eq!(set_theme.status(), StatusCode::OK);
    let themes: Value = client
        .get(format!("{base}/api/dashboard/themes"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(themes["active"], json!("ocean"));
    let written = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(written.contains("# keep top comment"), "{written}");
    assert!(written.contains("theme: ocean"), "{written}");

    let font: Value = client
        .get(format!("{base}/api/dashboard/font"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(font["font"], json!("theme"));
    let set_font = client
        .put(format!("{base}/api/dashboard/font"))
        .json(&json!({"font": "jetbrains-mono"}))
        .send()
        .await
        .unwrap();
    assert_eq!(set_font.status(), StatusCode::OK);
    let font: Value = client
        .get(format!("{base}/api/dashboard/font"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(font["font"], json!("jetbrains-mono"));
    let coerced = client
        .put(format!("{base}/api/dashboard/font"))
        .json(&json!({"font": "not-a-font"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(coerced["font"], json!("theme"));

    // Dashboard extension discovery and visibility persistence.
    let plugins: Value = client
        .get(format!("{base}/api/dashboard/plugins"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let demo = plugins
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "demo")
        .unwrap();
    assert_eq!(demo["label"], json!("Demo"));
    assert_eq!(demo["source"], json!("user"));
    assert_eq!(demo["has_api"], json!(true));
    assert!(!demo.to_string().contains("_dir"));

    // Static assets are public (host guarded) and restricted to the browser allowlist.
    for path in [
        "/dashboard-plugins/demo/dist/index.js",
        "/dashboard-plugins/demo/manifest.json",
    ] {
        let response = anonymous.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
    let js = anonymous
        .get(format!("{base}/dashboard-plugins/demo/dist/index.js"))
        .send()
        .await
        .unwrap();
    assert!(
        js.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .starts_with("application/javascript")
    );
    let python = anonymous
        .get(format!("{base}/dashboard-plugins/demo/plugin_api.py"))
        .send()
        .await
        .unwrap();
    assert_eq!(python.status(), StatusCode::NOT_FOUND);
    let traversal = anonymous
        .get(format!("{base}/dashboard-plugins/demo/..%2Fplugin_api.py"))
        .send()
        .await
        .unwrap();
    assert!(
        matches!(
            traversal.status(),
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN
        ),
        "{}",
        traversal.status()
    );

    let hidden = client
        .post(format!("{base}/api/dashboard/plugins/demo/visibility"))
        .json(&json!({"hidden": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(hidden.status(), StatusCode::OK);
    let plugins: Value = client
        .get(format!("{base}/api/dashboard/plugins"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        plugins
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["name"] != "demo")
    );
    let written = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(written.contains("hidden_plugins"), "{written}");
    assert!(written.contains("demo"), "{written}");
    let asset = anonymous
        .get(format!("{base}/dashboard-plugins/demo/dist/index.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(asset.status(), StatusCode::OK);

    // Disabling the user plugin withholds its assets and listing.
    let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    std::fs::write(
        root.join("config.yaml"),
        config.replace("enabled: [demo]", "enabled: []"),
    )
    .unwrap();
    let asset = anonymous
        .get(format!("{base}/dashboard-plugins/demo/dist/index.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(asset.status(), StatusCode::NOT_FOUND);

    // Raw YAML editor: GET returns the exact file, PUT replaces the full document.
    let raw: Value = client
        .get(format!("{base}/api/config/raw"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(raw["yaml"].as_str().unwrap().contains("# keep top comment"));
    assert_eq!(
        raw["path"].as_str().unwrap(),
        root.join("config.yaml").to_str().unwrap()
    );
    let replacement = "# replaced comment\nmodel:\n  default: raw-model\ndisplay:\n  skin: mono\n";
    let put_raw = client
        .put(format!("{base}/api/config/raw"))
        .json(&json!({"yaml_text": replacement}))
        .send()
        .await
        .unwrap();
    assert_eq!(put_raw.status(), StatusCode::OK);
    assert_eq!(
        std::fs::read_to_string(root.join("config.yaml")).unwrap(),
        replacement
    );
    for bad in ["display: [unterminated", "- a\n- b\n", "just a string\n"] {
        let response = client
            .put(format!("{base}/api/config/raw"))
            .json(&json!({"yaml_text": bad}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(
        std::fs::read_to_string(root.join("config.yaml")).unwrap(),
        replacement
    );

    let worker = create_sibling_profile(&state_root, "worker", "model:\n  default: worker-model\n");
    let put_worker = client
        .put(format!("{base}/api/config/raw"))
        .json(&json!({"yaml_text": "display:\n  skin: worker-skin\n", "profile": "worker"}))
        .send()
        .await
        .unwrap();
    assert_eq!(put_worker.status(), StatusCode::OK);
    assert!(
        std::fs::read_to_string(worker.join("config.yaml"))
            .unwrap()
            .contains("worker-skin")
    );
    assert_eq!(
        std::fs::read_to_string(root.join("config.yaml")).unwrap(),
        replacement
    );
    let worker_themes = client
        .get(format!("{base}/api/dashboard/themes?profile=worker"))
        .send()
        .await
        .unwrap();
    assert_eq!(worker_themes.status(), StatusCode::OK);
    let unknown = client
        .get(format!("{base}/api/config/raw?profile=ghost"))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    assert!(
        unknown.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("ghost")
    );
}

#[tokio::test]
async fn dashboard_env_rotation_and_delete_reconcile_config_mirrors_and_auth_pool() {
    let (_dir, root) = test_root();
    let config = "# mirror comment\nmodel:\n  default: test-model\n  api_key: old-secret\nauxiliary:\n  title:\n    api_key: old-secret\nproviders:\n  box:\n    api_key: old-secret\n  other:\n    api_key: keep-other\ncustom_providers:\n  - name: legacy\n    api_key: old-secret\n";
    std::fs::write(root.join("config.yaml"), config).unwrap();
    std::fs::write(root.join(".env"), "MY_PROVIDER_KEY=old-secret\n").unwrap();
    std::fs::write(
        root.join("auth.json"),
        json!({
            "credential_pool": {
                "box": [
                    {"source": "env:MY_PROVIDER_KEY", "access_token": "old-secret"},
                    {"source": "oauth", "access_token": "oauth-token"}
                ],
                "other": [{"source": "env:OTHER_KEY", "access_token": "other"}]
            }
        })
        .to_string(),
    )
    .unwrap();

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let rotated = client
        .put(format!("{base}/api/env"))
        .json(&json!({"key": "my_provider_key", "value": "new-secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(rotated.status(), StatusCode::OK);
    let body: Value = rotated.json().await.unwrap();
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["key"], json!("MY_PROVIDER_KEY"));
    let updates = body["config_updates"].as_array().unwrap();
    for expected in [
        "model.api_key",
        "auxiliary.title.api_key",
        "providers.box.api_key",
        "custom_providers.0.api_key",
    ] {
        assert!(updates.iter().any(|path| path == expected), "{updates:?}");
    }
    let written = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(written.contains("# mirror comment"), "{written}");
    assert!(!written.contains("old-secret"), "{written}");
    assert_eq!(written.matches("new-secret").count(), 4, "{written}");
    assert!(written.contains("keep-other"), "{written}");
    assert_eq!(
        std::fs::read_to_string(root.join(".env")).unwrap(),
        "MY_PROVIDER_KEY=new-secret\n"
    );

    let deleted = client
        .delete(format!("{base}/api/env"))
        .json(&json!({"key": "MY_PROVIDER_KEY"}))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let body: Value = deleted.json().await.unwrap();
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["removed"], json!(true));
    assert_eq!(body["pool_pruned"], json!(["box"]));
    let scrubbed = body["config_scrubbed"].as_array().unwrap();
    assert_eq!(scrubbed.len(), 4, "{scrubbed:?}");
    let written = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(!written.contains("new-secret"), "{written}");
    assert!(written.contains("keep-other"), "{written}");
    let auth: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("auth.json")).unwrap()).unwrap();
    let box_entries = auth["credential_pool"]["box"].as_array().unwrap();
    assert_eq!(box_entries.len(), 1);
    assert_eq!(box_entries[0]["source"], json!("oauth"));
    assert_eq!(
        auth["credential_pool"]["other"].as_array().unwrap().len(),
        1
    );
    let missing = client
        .delete(format!("{base}/api/env"))
        .json(&json!({"key": "MY_PROVIDER_KEY"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn dashboard_cron_ui_routes_profiles_runs_delivery_and_blueprints() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: test-model\nplatforms:\n  telegram:\n    enabled: true\n    home_channel:\n      chat_id: \"42\"\n  discord:\n    enabled: true\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("scripts")).unwrap();
    std::fs::write(root.join("scripts/check.sh"), "echo ok\n").unwrap();
    std::fs::write(root.join("outside.sh"), "echo outside\n").unwrap();
    let _worker =
        create_sibling_profile(&state_root, "worker", "model:\n  default: worker-model\n");

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();
    for path in [
        "/api/cron/jobs",
        "/api/cron/delivery-targets",
        "/api/cron/blueprints",
    ] {
        let response = anonymous.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }

    let created = client
        .post(format!("{base}/api/cron/jobs"))
        .json(&json!({
            "name": "job-one",
            "schedule": "every 1h",
            "prompt": "do work",
            "repeat": 2,
            "skills": ["dashboard-skill"],
            "catch_up": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK, "{created:?}");
    let job: Value = created.json().await.unwrap();
    let job_id = job["id"].as_str().unwrap().to_owned();
    assert_eq!(job["name"], json!("job-one"));
    assert_eq!(job["profile"], json!("tester"));
    assert_eq!(job["is_default_profile"], json!(false));
    assert_eq!(job["repeat"]["times"], json!(2));
    assert_eq!(job["skills"], json!(["dashboard-skill"]));
    assert_eq!(job["catch_up"], json!(false));

    for bad in [json!(0), json!(-1), json!("not-a-count"), json!(1.5)] {
        let response = client
            .post(format!("{base}/api/cron/jobs"))
            .json(&json!({"schedule": "every 1h", "prompt": "x", "repeat": bad}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    let once = client
        .post(format!("{base}/api/cron/jobs"))
        .json(&json!({"schedule": "every 1h", "prompt": "once", "repeat": "once"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(once["repeat"]["times"], json!(1));

    // Script jobs validate the profile scripts/ sandbox and no_agent mode.
    let script_job = client
        .post(format!("{base}/api/cron/jobs"))
        .json(
            &json!({"schedule": "every 1h", "prompt": "", "no_agent": true, "script": "check.sh"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(script_job.status(), StatusCode::OK);
    assert_eq!(
        script_job.json::<Value>().await.unwrap()["script"],
        json!("check.sh")
    );
    for payload in [
        json!({"schedule": "every 1h", "prompt": "", "no_agent": true}),
        json!({"schedule": "every 1h", "prompt": "x", "script": "../outside.sh"}),
        json!({"schedule": "every 1h", "prompt": "x", "script": "missing.sh"}),
        json!({"schedule": "every 1h", "prompt": ""}),
    ] {
        let response = client
            .post(format!("{base}/api/cron/jobs"))
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{payload}");
    }

    let listed: Value = client
        .get(format!("{base}/api/cron/jobs?profile=tester"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == job_id)
    );
    let fetched: Value = client
        .get(format!("{base}/api/cron/jobs/{job_id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fetched["id"], json!(job_id));
    let by_name: Value = client
        .get(format!("{base}/api/cron/jobs/job-one"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(by_name["id"], json!(job_id));
    assert_eq!(
        client
            .get(format!("{base}/api/cron/jobs/missing-job"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    let updated: Value = client
        .put(format!("{base}/api/cron/jobs/{job_id}"))
        .json(&json!({"updates": {"skills": ["a", "b"]}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated["skills"], json!(["a", "b"]));
    let cleared: Value = client
        .put(format!("{base}/api/cron/jobs/{job_id}"))
        .json(&json!({"updates": {"skills": []}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cleared["skills"], json!([]));
    let forbidden = client
        .put(format!("{base}/api/cron/jobs/{job_id}"))
        .json(&json!({"updates": {"manual_run_prompt": "evil"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::BAD_REQUEST);
    assert!(
        forbidden.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("manual_run_prompt")
    );
    let zero_tools: Value = client
        .put(format!("{base}/api/cron/jobs/{job_id}"))
        .json(&json!({"updates": {"enabled_toolsets": []}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(zero_tools["enabled_toolsets"], json!([]));
    let keep_zero: Value = client
        .put(format!("{base}/api/cron/jobs/{job_id}"))
        .json(&json!({"updates": {"enabled_toolsets": null}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(keep_zero["enabled_toolsets"], json!([]));

    let paused: Value = client
        .post(format!("{base}/api/cron/jobs/{job_id}/pause"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(paused["enabled"], json!(false));
    assert_eq!(paused["state"], json!("paused"));
    let resumed: Value = client
        .post(format!("{base}/api/cron/jobs/{job_id}/resume"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed["enabled"], json!(true));
    assert_eq!(resumed["state"], json!("scheduled"));
    let triggered = client
        .post(format!("{base}/api/cron/jobs/{job_id}/trigger"))
        .send()
        .await
        .unwrap();
    assert_eq!(triggered.status(), StatusCode::OK);
    let triggered: Value = triggered.json().await.unwrap();
    assert!(triggered.get("manual_run_at").is_some(), "{triggered}");
    let cancelled: Value = client
        .post(format!("{base}/api/cron/jobs/{job_id}/cancel"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cancelled["cancelled"], json!(false));
    assert_eq!(cancelled["job_id"], json!(job_id));

    // Run history reads the durable claims ledger bounded by limit.
    {
        let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS cron_claims (job_id TEXT, occurrence TEXT, claimed_at INTEGER);",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO cron_claims(job_id, occurrence, claimed_at) VALUES (?1, '2026-01-01T00:00:00Z', 1700000000)",
                params![job_id],
            )
            .unwrap();
    }
    let runs: Value = client
        .get(format!("{base}/api/cron/jobs/{job_id}/runs?limit=5"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(runs["limit"], json!(5));
    let rows = runs["runs"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["job_id"], json!(job_id));
    assert_eq!(rows[0]["status"], json!("claimed"));

    // Cross-profile create/list/owner lookup.
    let worker_job: Value = client
        .post(format!("{base}/api/cron/jobs?profile=worker"))
        .json(&json!({"name": "worker-job", "schedule": "every 2h", "prompt": "worker work"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let worker_id = worker_job["id"].as_str().unwrap().to_owned();
    assert_eq!(worker_job["profile"], json!("worker"));
    let all_jobs: Value = client
        .get(format!("{base}/api/cron/jobs?profile=all"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        all_jobs
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == worker_id)
    );
    assert!(
        all_jobs
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == job_id)
    );
    let located: Value = client
        .get(format!("{base}/api/cron/jobs/{worker_id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(located["profile"], json!("worker"));
    let unknown = client
        .get(format!("{base}/api/cron/jobs?profile=ghost"))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    assert!(
        unknown.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("ghost")
    );

    // Delivery target discovery from profile config/secrets plus local and bot-chat targets.
    let targets: Value = client
        .get(format!("{base}/api/cron/delivery-targets"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let targets = targets["targets"].as_array().unwrap();
    assert_eq!(targets[0]["id"], json!("local"));
    let telegram = targets.iter().find(|row| row["id"] == "telegram").unwrap();
    assert_eq!(telegram["home_target_set"], json!(true));
    let discord = targets.iter().find(|row| row["id"] == "discord").unwrap();
    assert_eq!(discord["home_target_set"], json!(false));
    assert!(targets.iter().any(|row| row["id"] == "bot_chat:tester"));
    assert!(targets.iter().any(|row| row["id"] == "bot_chat:worker"));
    assert_eq!(
        client
            .get(format!("{base}/api/cron/delivery-targets?profile=ghost"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Blueprint catalog + instantiate validation.
    assert_eq!(
        client
            .get(format!("{base}/api/cron/blueprints?profile=ghost"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let blueprints: Value = client
        .get(format!("{base}/api/cron/blueprints"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let morning = blueprints["blueprints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key"] == "morning-brief")
        .unwrap();
    assert!(
        morning["fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| field["name"] == "time")
    );
    assert_eq!(morning["prefill"]["schedule"], json!("0 8 * * *"));
    let instantiated = client
        .post(format!("{base}/api/cron/blueprints/instantiate"))
        .json(&json!({
            "blueprint": "morning-brief",
            "values": {"time": "07:30", "deliver": "local"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(instantiated.status(), StatusCode::OK);
    let instantiated: Value = instantiated.json().await.unwrap();
    assert_eq!(instantiated["name"], json!("Morning briefing"));
    assert_eq!(instantiated["schedule_display"], json!("30 7 * * *"));
    assert_eq!(instantiated["deliver"], json!("local"));
    assert!(!instantiated["prompt"].as_str().unwrap().contains('{'));
    let unknown_bp = client
        .post(format!("{base}/api/cron/blueprints/instantiate"))
        .json(&json!({"blueprint": "nope", "values": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_bp.status(), StatusCode::NOT_FOUND);
    let bad_time = client
        .post(format!("{base}/api/cron/blueprints/instantiate"))
        .json(&json!({"blueprint": "morning-brief", "values": {"time": "25:00"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_time.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bad_slot = client
        .post(format!("{base}/api/cron/blueprints/instantiate"))
        .json(&json!({"blueprint": "morning-brief", "values": {"tiem": "07:00"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_slot.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let deleted: Value = client
        .delete(format!("{base}/api/cron/jobs/{job_id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(deleted["ok"], json!(true));
    assert_eq!(
        client
            .get(format!("{base}/api/cron/jobs/{job_id}"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn dashboard_git_mutations_and_profile_boundary_guards() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = repo_dir.path().join("repo");
    init_repo(&repo);
    std::fs::write(repo.join("a.txt"), "one\ntwo\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    let initial_branch = git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
    std::fs::write(repo.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    std::fs::write(repo.join("new.py"), "print(1)\n").unwrap();

    let worker = create_sibling_profile(&state_root, "worker", "model:\n  default: worker-model\n");
    let worker_repo = worker.join("repo");
    init_repo(&worker_repo);
    std::fs::write(worker_repo.join("w.txt"), "worker\n").unwrap();

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();
    let repo_str = repo.to_string_lossy().into_owned();
    let unauthorized = anonymous
        .post(format!("{base}/api/git/review/stage"))
        .json(&json!({"path": repo_str, "file": "a.txt"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    let staged = client
        .post(format!("{base}/api/git/review/stage"))
        .json(&json!({"path": repo_str, "file": "a.txt"}))
        .send()
        .await
        .unwrap();
    assert_eq!(staged.status(), StatusCode::OK);
    let status: Value = client
        .get(format!("{base}/api/git/status"))
        .query(&[("path", repo_str.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status["staged"].as_u64().unwrap() >= 1);
    let unstage = client
        .post(format!("{base}/api/git/review/unstage"))
        .json(&json!({"path": repo_str, "file": "a.txt"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unstage.status(), StatusCode::OK);
    let status: Value = client
        .get(format!("{base}/api/git/status"))
        .query(&[("path", repo_str.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["staged"], json!(0));

    let revert_tracked = client
        .post(format!("{base}/api/git/review/revert"))
        .json(&json!({"path": repo_str, "file": "a.txt"}))
        .send()
        .await
        .unwrap();
    assert_eq!(revert_tracked.status(), StatusCode::OK);
    assert_eq!(
        std::fs::read_to_string(repo.join("a.txt")).unwrap(),
        "one\ntwo\n"
    );
    let revert_untracked = client
        .post(format!("{base}/api/git/review/revert"))
        .json(&json!({"path": repo_str, "file": "new.py"}))
        .send()
        .await
        .unwrap();
    assert_eq!(revert_untracked.status(), StatusCode::OK);
    assert!(!repo.join("new.py").exists());

    std::fs::write(repo.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    std::fs::write(repo.join("new.py"), "print(2)\n").unwrap();
    let stage = client
        .post(format!("{base}/api/git/review/stage"))
        .json(&json!({"path": repo_str, "file": "a.txt"}))
        .send()
        .await
        .unwrap();
    assert_eq!(stage.status(), StatusCode::OK);
    let commit = client
        .post(format!("{base}/api/git/review/commit"))
        .json(&json!({"path": repo_str, "message": "tracked change", "push": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(commit.status(), StatusCode::OK);
    assert_eq!(git(&repo, &["log", "-1", "--pretty=%s"]), "tracked change");
    let status: Value = client
        .get(format!("{base}/api/git/status"))
        .query(&[("path", repo_str.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["changed"], json!(1));
    assert_eq!(status["untracked"], json!(1));

    git(&repo, &["branch", "feature"]);
    let switched = client
        .post(format!("{base}/api/git/branch/switch"))
        .json(&json!({"path": repo_str, "branch": "feature"}))
        .send()
        .await
        .unwrap();
    assert_eq!(switched.status(), StatusCode::OK);
    assert_eq!(
        git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "feature"
    );
    let back = client
        .post(format!("{base}/api/git/branch/switch"))
        .json(&json!({"path": repo_str, "branch": initial_branch}))
        .send()
        .await
        .unwrap();
    assert_eq!(back.status(), StatusCode::OK);
    let missing_branch = client
        .post(format!("{base}/api/git/branch/switch"))
        .json(&json!({"path": repo_str, "branch": "does-not-exist"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_branch.status(), StatusCode::BAD_REQUEST);

    let added = client
        .post(format!("{base}/api/git/worktree/add"))
        .json(&json!({"path": repo_str, "name": "plain", "branch": "topic/plain"}))
        .send()
        .await
        .unwrap();
    let added_status = added.status();
    let added_body = added.text().await.unwrap();
    assert_eq!(added_status, StatusCode::OK, "{added_body}");
    let added: Value = serde_json::from_str(&added_body).unwrap();
    let added_path = added["path"].as_str().unwrap().to_owned();
    assert_eq!(added["branch"], json!("topic/plain"));
    assert!(Path::new(&added_path).is_dir());
    assert_eq!(
        git(
            Path::new(&added_path),
            &["rev-parse", "--abbrev-ref", "HEAD"]
        ),
        "topic/plain"
    );
    let removed = client
        .post(format!("{base}/api/git/worktree/remove"))
        .json(&json!({"path": repo_str, "worktreePath": added_path}))
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), StatusCode::OK);
    assert!(!Path::new(&added_path).exists());

    let plain_dir = tempfile::tempdir().unwrap();
    let plain = plain_dir.path().join("plain-project");
    std::fs::create_dir_all(&plain).unwrap();
    std::fs::write(plain.join("notes.txt"), "not committed\n").unwrap();
    let plain_str = plain.to_string_lossy().into_owned();
    let added_plain = client
        .post(format!("{base}/api/git/worktree/add"))
        .json(&json!({"path": plain_str, "branch": "topic/plain2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(added_plain.status(), StatusCode::OK);
    let added_plain: Value = added_plain.json().await.unwrap();
    assert!(plain.join(".git").exists());
    assert!(Path::new(added_plain["path"].as_str().unwrap()).is_dir());
    let status: Value = client
        .get(format!("{base}/api/git/status"))
        .query(&[("path", plain_str.as_str())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["branch"], status["defaultBranch"]);
    assert!(
        status["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "notes.txt" && file["untracked"] == true)
    );

    // A repo inside another profile's directory requires that profile scope.
    let worker_repo_str = worker_repo.to_string_lossy().into_owned();
    let refused = client
        .post(format!("{base}/api/git/review/stage"))
        .json(&json!({"path": worker_repo_str, "file": "w.txt"}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let allowed = client
        .post(format!("{base}/api/git/review/stage?profile=worker"))
        .json(&json!({"path": worker_repo_str, "file": "w.txt"}))
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);
}

#[tokio::test]
async fn dashboard_profile_scope_logs_ops_analytics_and_session_fanout() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(
        &state_root,
        "worker",
        "model:\n  default: worker-model\n  provider: openai\n",
    );
    std::fs::write(root.join("config.yaml"), "model:\n  default: test-model\n").unwrap();
    std::fs::create_dir_all(worker.join("logs")).unwrap();
    std::fs::write(
        worker.join("logs/agent.log"),
        "2026-01-01 10:00:00,000 INFO agent: worker log line sk-worker-secret-value-1234567890\n",
    )
    .unwrap();
    std::fs::create_dir_all(worker.join("checkpoints/cp-1")).unwrap();
    std::fs::write(worker.join("checkpoints/cp-1/state.json"), "{}").unwrap();

    let now = now_secs();
    let session_id: SessionId = "worker-sess-1".parse().unwrap();
    {
        let mut session = SqliteSession::open(worker.clone(), session_id.clone(), false)
            .await
            .unwrap();
        session
            .append(&[Message::User {
                content: "worker hello".to_owned(),
            }])
            .await
            .unwrap();
    }
    {
        let connection = rusqlite::Connection::open(worker.join("sessions.sqlite3")).unwrap();
        connection
            .execute(
                "UPDATE session_metadata SET source = 'cli', model = 'worker-model', \
                 billing_provider = 'openai-api', title = 'Worker Session', \
                 started_at = ?1, ended_at = ?1 + 60, cwd = '/work/worker-project', \
                 input_tokens = 120, output_tokens = 30, api_call_count = 1, \
                 estimated_cost_usd = 0.1, cost_status = 'estimated', \
                 cost_source = 'official_docs_snapshot' WHERE session_id = 'worker-sess-1'",
                params![now - 100.0],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO session_model_usage(session_id, model, billing_provider, task, \
                 input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, \
                 reasoning_tokens, estimated_cost_usd, actual_cost_usd, api_call_count, \
                 cost_status, cost_source, last_seen) \
                 VALUES('worker-sess-1', 'worker-model', 'openai-api', '', 120, 30, 0, 0, \
                 0, 0.1, 0, 1, 'estimated', 'official_docs_snapshot', ?1)",
                params![now],
            )
            .unwrap();
    }

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // Logs viewer profile scope + redaction.
    let logs: Value = client
        .get(format!("{base}/api/logs?file=agent&profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let lines = logs["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].as_str().unwrap().contains("worker log line"));
    assert!(
        !logs
            .to_string()
            .contains("sk-worker-secret-value-1234567890")
    );
    let files: Value = client
        .get(format!("{base}/api/logs/files?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        files["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "agent" && row["path"].as_str().unwrap().contains("worker"))
    );
    let unknown_logs = client
        .get(format!("{base}/api/logs?profile=ghost"))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_logs.status(), StatusCode::NOT_FOUND);
    assert!(
        unknown_logs.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("ghost")
    );

    // Saved insights/usage/models report reads the sibling profile store.
    let insights: Value = client
        .get(format!("{base}/api/insights?days=30&profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        insights["overview"]["total_sessions"],
        json!(1),
        "{insights}"
    );
    let usage: Value = client
        .get(format!("{base}/api/analytics/usage?days=30&profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(usage["totals"]["total_sessions"], json!(1), "{usage}");
    let models: Value = client
        .get(format!(
            "{base}/api/analytics/models?days=30&profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        models["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["model"] == "worker-model"),
        "{models}"
    );
    for path in [
        "/api/insights?profile=ghost",
        "/api/analytics/models?profile=ghost",
    ] {
        assert_eq!(
            client
                .get(format!("{base}{path}"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }

    // Ops diagnostics and action execution follow the selected profile.
    let health: Value = client
        .get(format!("{base}/api/ops/health?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["profile"], json!("worker"));
    assert_eq!(health["config_parse_ok"], json!(true));
    let checkpoints: Value = client
        .get(format!("{base}/api/ops/checkpoints?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(checkpoints["sessions"][0]["session"], json!("cp-1"));
    for path in [
        "/api/security/status?profile=worker",
        "/api/egress/status?profile=worker",
    ] {
        assert_eq!(
            client
                .get(format!("{base}{path}"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK,
            "{path}"
        );
    }
    let doctor = client
        .post(format!("{base}/api/ops/doctor?profile=worker"))
        .send()
        .await
        .unwrap();
    assert_eq!(doctor.status(), StatusCode::OK);
    assert_eq!(
        client
            .get(format!("{base}/api/ops/health?profile=ghost"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Theme switch on the sibling profile does not touch the served profile.
    let worker_theme = client
        .put(format!("{base}/api/dashboard/theme?profile=worker"))
        .json(&json!({"name": "midnight"}))
        .send()
        .await
        .unwrap();
    assert_eq!(worker_theme.status(), StatusCode::OK);
    assert!(
        std::fs::read_to_string(worker.join("config.yaml"))
            .unwrap()
            .contains("theme: midnight")
    );
    assert!(
        !std::fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("midnight")
    );

    // Profile session fan-out and project previews.
    let sessions: Value = client
        .get(format!("{base}/api/profiles/sessions?profile=all&limit=10"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = sessions["sessions"].as_array().unwrap();
    let worker_row = rows
        .iter()
        .find(|row| row["id"] == "worker-sess-1")
        .unwrap();
    assert_eq!(worker_row["profile"], json!("worker"));
    assert_eq!(worker_row["is_default_profile"], json!(false));
    assert_eq!(sessions["profile_totals"]["worker"], json!(1));
    let scoped: Value = client
        .get(format!(
            "{base}/api/profiles/sessions?profile=worker&limit=10"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(scoped["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(
        client
            .get(format!("{base}/api/profiles/sessions?profile=ghost"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .get(format!("{base}/api/profiles/sessions?archived=bogus"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let tree: Value = client
        .get(format!(
            "{base}/api/profiles/projects/tree?profile=worker&preview_limit=2"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let projects = tree["projects"].as_array().unwrap();
    let project = projects
        .iter()
        .find(|project| project["path"] == "/work/worker-project")
        .unwrap();
    assert_eq!(project["sessionCount"], json!(1));
    assert_eq!(project["previewSessions"][0]["id"], json!("worker-sess-1"));
    assert!(
        tree["scoped_session_ids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|id| id == "worker-sess-1")
    );
}
