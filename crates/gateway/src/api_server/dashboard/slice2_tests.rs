//! Deterministic loopback tests for dashboard remaining-routers slice 2: pairing, Skills Hub
//! REST, profile extras/sidebar, Portal/Cloud/learning, gateway connections/OAuth, messaging
//! platforms/onboarding/relay, uploads, audio/voice, backup/transfer/checkpoint prune and Web
//! Access. All network seams are fakes or loopback servers; tempdir fixtures only.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use rusqlite::params;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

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

async fn seed_session(
    root: &Path,
    session_id: &str,
    source: &str,
    cwd: Option<&str>,
    tokens: Option<(i64, i64, f64)>,
) {
    let id: SessionId = session_id.parse().unwrap();
    {
        let mut session = SqliteSession::open(root.to_path_buf(), id, false)
            .await
            .unwrap();
        session
            .append(&[Message::User {
                content: "hi".to_owned(),
            }])
            .await
            .unwrap();
    }
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    let now = now_secs();
    let (input, output, cost) = tokens.unwrap_or((10, 5, 0.25));
    connection
        .execute(
            "UPDATE session_metadata SET source = ?1, cwd = ?2, started_at = ?3, \
             ended_at = ?3 + 10, input_tokens = ?4, output_tokens = ?5, \
             estimated_cost_usd = ?6, model = 'test-model', message_count = 1 \
             WHERE session_id = ?7",
            params![source, cwd, now - 60.0, input, output, cost, session_id],
        )
        .unwrap();
    drop(connection);
}

// ---- Pairing -------------------------------------------------------------

#[tokio::test]
async fn dashboard_pairing_routes_approve_revoke_clear_and_scope_profiles() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(&state_root, "worker", "{}\n");
    let store = crate::pairing::PairingStore::open(&root, Some("tester")).unwrap();
    let code = store
        .generate_code("telegram", "user1", "Alice")
        .unwrap()
        .unwrap();
    let worker_store = crate::pairing::PairingStore::open(&worker, Some("worker")).unwrap();
    worker_store
        .generate_code("telegram", "work-1", "WorkGal")
        .unwrap()
        .unwrap();

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();
    assert_eq!(
        anonymous
            .get(format!("{base}/api/pairing"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let listed: Value = client
        .get(format!("{base}/api/pairing"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pending = listed["pending"].as_array().unwrap();
    assert_eq!(pending.len(), 1);
    let request_id = pending[0]["request_id"].as_str().unwrap().to_owned();
    assert_ne!(request_id, code);

    let approved = client
        .post(format!("{base}/api/pairing/approve"))
        .json(&json!({"platform": "Telegram", "request_id": request_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(approved.status(), StatusCode::OK);
    let approved: Value = approved.json().await.unwrap();
    assert_eq!(approved["user"]["user_id"], json!("user1"));
    assert_eq!(approved["user"]["user_name"], json!("Alice"));

    let scoped: Value = client
        .get(format!("{base}/api/pairing?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(scoped["pending"][0]["user_id"], json!("work-1"));
    let approved_worker = client
        .post(format!("{base}/api/pairing/approve"))
        .json(&json!({
            "platform": "telegram",
            "request_id": scoped["pending"][0]["request_id"],
            "profile": "worker"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(approved_worker.status(), StatusCode::OK);
    assert!(worker_store.is_approved("telegram", "work-1"));
    assert!(!store.is_approved("telegram", "work-1"));

    // Approve by one-time code, then revoke.
    let code2 = store
        .generate_code("discord", "user2", "Bob")
        .unwrap()
        .unwrap();
    let by_code = client
        .post(format!("{base}/api/pairing/approve"))
        .json(&json!({"platform": "discord", "code": code2.to_lowercase()}))
        .send()
        .await
        .unwrap();
    assert_eq!(by_code.status(), StatusCode::OK);
    let revoked = client
        .post(format!("{base}/api/pairing/revoke"))
        .json(&json!({"platform": "discord", "user_id": "user2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), StatusCode::OK);
    assert!(!store.is_approved("discord", "user2"));

    // Clear pending + lockout on repeated bad codes + unknown profile 404.
    store.generate_code("slack", "u3", "Cara").unwrap().unwrap();
    let cleared: Value = client
        .post(format!("{base}/api/pairing/clear-pending"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cleared["cleared"], json!(1));
    let mut last_status = StatusCode::OK;
    for _ in 0..6 {
        last_status = client
            .post(format!("{base}/api/pairing/approve"))
            .json(&json!({"platform": "slack", "code": "WRONG123"}))
            .send()
            .await
            .unwrap()
            .status();
        if last_status == StatusCode::TOO_MANY_REQUESTS {
            break;
        }
    }
    assert_eq!(last_status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        client
            .get(format!("{base}/api/pairing?profile=ghost"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

// ---- Skills Hub REST -----------------------------------------------------

struct FakeSkillSource {
    id: &'static str,
    metas: Vec<hermes_tools::skills_hub::SkillMeta>,
    bundle: Option<hermes_tools::skills_hub::SkillBundle>,
}

impl FakeSkillSource {
    fn matches(&self, query: &str) -> bool {
        let query = query.trim().to_ascii_lowercase();
        query.is_empty()
    }
}

impl hermes_tools::skills_hub::SkillSource for FakeSkillSource {
    fn source_id(&self) -> &str {
        self.id
    }

    fn search(&self, query: &str, limit: usize) -> Vec<hermes_tools::skills_hub::SkillMeta> {
        if !self.matches(query) {
            let q = query.trim().to_ascii_lowercase();
            return self
                .metas
                .iter()
                .filter(|meta| {
                    meta.name.to_ascii_lowercase().contains(&q)
                        || meta.description.to_ascii_lowercase().contains(&q)
                        || meta.identifier.to_ascii_lowercase().contains(&q)
                })
                .take(limit.max(1))
                .cloned()
                .collect();
        }
        self.metas.iter().take(limit.max(1)).cloned().collect()
    }

    fn inspect(&self, identifier: &str) -> Option<hermes_tools::skills_hub::SkillMeta> {
        self.metas
            .iter()
            .find(|meta| meta.identifier == identifier)
            .cloned()
    }

    fn fetch(&self, identifier: &str) -> Option<hermes_tools::skills_hub::SkillBundle> {
        let bundle = self.bundle.as_ref()?;
        (bundle.identifier == identifier).then(|| bundle.clone())
    }

    fn current_revision(&self, _identifier: &str) -> String {
        "rev-2".to_owned()
    }
}

fn fake_hub_router(_: &Path) -> Option<hermes_tools::skills_hub::remote::HubRouter> {
    use hermes_tools::skills_hub::SkillSource;
    let official_meta = hermes_tools::skills_hub::SkillMeta {
        name: "gif-search".to_owned(),
        description: "Search gifs when asked.".to_owned(),
        source: "official".to_owned(),
        identifier: "official/gifs/gif-search".to_owned(),
        trust_level: "builtin".to_owned(),
        repo: Some("NousResearch/hermes-agent".to_owned()),
        path: None,
        tags: vec!["gifs".to_owned()],
        extra: Map::new(),
    };
    let github_meta = hermes_tools::skills_hub::SkillMeta {
        name: "hello-skill".to_owned(),
        description: "A friendly hello skill.".to_owned(),
        source: "github".to_owned(),
        identifier: "github/owner/repo/hello-skill".to_owned(),
        trust_level: "community".to_owned(),
        repo: Some("owner/repo".to_owned()),
        path: None,
        tags: vec!["hello".to_owned()],
        extra: Map::new(),
    };
    let mut files = BTreeMap::new();
    files.insert(
        "SKILL.md".to_owned(),
        b"---\nname: gif-search\ndescription: Search gifs when asked.\n---\n# Gif Search\nUse this skill to search gifs.\n".to_vec(),
    );
    files.insert("notes.txt".to_owned(), b"notes body\n".to_vec());
    files.insert("icon.png".to_owned(), vec![0_u8, 255, 1]);
    let bundle = hermes_tools::skills_hub::SkillBundle {
        name: "gif-search".to_owned(),
        files,
        source: "official".to_owned(),
        identifier: "official/gifs/gif-search".to_owned(),
        trust_level: "builtin".to_owned(),
        metadata: json!({"source_url": "https://example.test/gif-search"}),
    };
    let official: Box<dyn SkillSource> = Box::new(FakeSkillSource {
        id: "official",
        metas: vec![official_meta],
        bundle: Some(bundle),
    });
    let github: Box<dyn SkillSource> = Box::new(FakeSkillSource {
        id: "github",
        metas: vec![github_meta],
        bundle: None,
    });
    Some(hermes_tools::skills_hub::remote::HubRouter::new(vec![
        official, github,
    ]))
}

#[tokio::test]
async fn dashboard_skills_hub_sources_search_preview_scan_install_and_uninstall() {
    let (_dir, root) = test_root();
    let dash = dashboard(None);
    dash.set_skills_hub_override(Arc::new(fake_hub_router));
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();
    assert_eq!(
        anonymous
            .get(format!("{base}/api/skills/hub/sources"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let sources: Value = client
        .get(format!("{base}/api/skills/hub/sources"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<&str> = sources["sources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["official", "github"]);
    assert_eq!(sources["sources"][0]["label"], json!("Official catalog"));
    assert_eq!(sources["index_available"], json!(false));

    let official: Value = client
        .get(format!("{base}/api/skills/hub/official"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        official["skills"][0]["identifier"],
        json!("official/gifs/gif-search")
    );
    assert_eq!(official["skills"][0]["category"], json!("gifs"));
    assert_eq!(official["skills"][0]["installed"], json!(false));

    let search: Value = client
        .get(format!("{base}/api/skills/hub/search?q=hello&limit=5"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(search["results"][0]["name"], json!("hello-skill"));
    assert_eq!(search["source_counts"]["github"], json!(1));
    let empty_search: Value = client
        .get(format!("{base}/api/skills/hub/search?q="))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty_search["results"], json!([]));

    let preview: Value = client
        .get(format!(
            "{base}/api/skills/hub/preview?identifier=official/gifs/gif-search"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(preview["skill_md"].as_str().unwrap().contains("Gif Search"));
    assert_eq!(
        preview["files"],
        json!(["SKILL.md", "icon.png", "notes.txt"])
    );
    assert_eq!(
        client
            .get(format!("{base}/api/skills/hub/preview?identifier=nope/x"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    let scan: Value = client
        .get(format!(
            "{base}/api/skills/hub/scan?identifier=official/gifs/gif-search"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(scan["trust_level"], json!("builtin"));
    assert_eq!(scan["policy"], json!("allow"));
    assert!(scan["verdict"].as_str().is_some());

    let installed = client
        .post(format!("{base}/api/skills/hub/install"))
        .json(&json!({"identifier": "official/gifs/gif-search"}))
        .send()
        .await
        .unwrap();
    assert_eq!(installed.status(), StatusCode::OK);
    let installed: Value = installed.json().await.unwrap();
    assert_eq!(installed["ok"], json!(true));
    assert_eq!(installed["name"], json!("gif-search"));
    assert!(root.join("skills/gif-search/SKILL.md").is_file());
    assert!(root.join("skills/.hub/lock.json").is_file());

    let official: Value = client
        .get(format!("{base}/api/skills/hub/official"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(official["skills"][0]["installed"], json!(true));
    let sources: Value = client
        .get(format!("{base}/api/skills/hub/sources"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        sources["installed"]["official/gifs/gif-search"]["name"],
        json!("gif-search")
    );

    let updates: Value = client
        .get(format!("{base}/api/skills/hub/updates"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(updates["updates"].is_array());
    let update = client
        .post(format!("{base}/api/skills/hub/update"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(update.status(), StatusCode::OK);

    let uninstall = client
        .post(format!("{base}/api/skills/hub/uninstall"))
        .json(&json!({"name": "gif-search"}))
        .send()
        .await
        .unwrap();
    assert_eq!(uninstall.status(), StatusCode::OK);
    assert!(!root.join("skills/gif-search").exists());
    let missing = client
        .post(format!("{base}/api/skills/hub/uninstall"))
        .json(&json!({"name": "gif-search"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

// ---- Profile extras + sidebar -------------------------------------------

#[tokio::test]
async fn dashboard_profile_extras_setup_command_model_and_sidebar_slices() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(
        &state_root,
        "worker",
        "# keep comment\ncustom_providers:\n  - name: acme\n    base_url: https://api.acme.test/v1\n    key_env: ACME_RELAY_KEY\n    models: [acme/mini]\nmodel:\n  default: worker-model\n  provider: openai\n",
    );
    std::fs::write(root.join("config.yaml"), "model:\n  default: test-model\n").unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let worker_cmd: Value = client
        .get(format!("{base}/api/profiles/worker/setup-command"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(worker_cmd["command"], json!("worker setup"));
    let default_cmd: Value = client
        .get(format!("{base}/api/profiles/default/setup-command"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(default_cmd["command"], json!("hermes setup"));
    assert_eq!(
        client
            .get(format!("{base}/api/profiles/ghost/setup-command"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    let updated = client
        .put(format!("{base}/api/profiles/worker/model"))
        .json(&json!({"provider": "acme", "model": "acme/mini"}))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), StatusCode::OK);
    let updated: Value = updated.json().await.unwrap();
    assert_eq!(updated["provider"], json!("acme"));
    let worker_config = std::fs::read_to_string(worker.join("config.yaml")).unwrap();
    assert!(worker_config.contains("# keep comment"), "{worker_config}");
    assert!(
        worker_config.contains("default: acme/mini"),
        "{worker_config}"
    );
    assert!(worker_config.contains("provider: acme"), "{worker_config}");
    assert!(
        std::fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("test-model")
    );
    let unknown = client
        .put(format!("{base}/api/profiles/worker/model"))
        .json(&json!({"provider": "nope", "model": "m"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
    let unknown: Value = unknown.json().await.unwrap();
    assert_eq!(unknown["detail"], json!("Unknown provider 'nope'."));
    assert_eq!(
        client
            .put(format!("{base}/api/profiles/worker/model"))
            .json(&json!({"provider": "acme"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    let described: Value = client
        .post(format!("{base}/api/profiles/worker/describe-auto"))
        .json(&json!({"overwrite": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(described["ok"], json!(false));
    assert!(described["reason"].as_str().is_some());
    assert_eq!(
        client
            .post(format!("{base}/api/profiles/ghost/describe-auto"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Seed sidebar sessions across profiles/sources.
    seed_session(&root, "tester-chat", "cli", Some("/work/a"), None).await;
    seed_session(&root, "tester-cron", "cron", None, None).await;
    seed_session(&worker, "worker-chat", "cli", None, None).await;
    seed_session(&worker, "worker-cron", "cron", None, None).await;
    seed_session(
        &worker,
        "worker-telegram",
        "telegram",
        None,
        Some((10, 5, 1.5)),
    )
    .await;

    let sidebar: Value = client
        .get(format!(
            "{base}/api/profiles/sessions/sidebar?recents_profile=worker&recents_exclude=cron,telegram&messaging_exclude=cli,cron"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sidebar["errors"], json!([]));
    let ids = |slice: &str| -> Vec<String> {
        sidebar[slice]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["id"].as_str().map(str::to_owned))
            .collect()
    };
    assert_eq!(ids("recents"), vec!["worker-chat".to_owned()]);
    assert_eq!(ids("cron"), vec!["worker-cron".to_owned()]);
    assert_eq!(ids("messaging"), vec!["worker-telegram".to_owned()]);
    assert_eq!(
        sidebar["recents"]["profiles_usage"]["worker"]["sessions"],
        json!(1)
    );
    let all: Value = client
        .get(format!(
            "{base}/api/profiles/sessions/sidebar?recents_profile=all&messaging_exclude=cli,cron"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let messaging_ids: Vec<String> = all["messaging"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(messaging_ids, vec!["worker-telegram".to_owned()]);
    assert_eq!(
        client
            .get(format!(
                "{base}/api/profiles/sessions/sidebar?recents_profile=ghost"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

// ---- Portal / cloud / learning graph / system ----------------------------

struct FakeCloudAgents {
    seen_org: Arc<Mutex<Option<String>>>,
}

impl super::portal_admin::CloudAgentsClient for FakeCloudAgents {
    fn discover(
        &self,
        _profile_root: &Path,
        org: Option<&str>,
    ) -> Result<Value, super::portal_admin::CloudAgentsError> {
        *self.seen_org.lock().unwrap() = org.map(str::to_owned);
        Ok(json!({
            "agents": [{
                "id": "ag1",
                "name": "work",
                "status": "RUNNING",
                "dashboardUrl": "https://work.example.test",
                "dashboardGatewayState": "active",
            }],
            "org": {"id": "o1", "slug": "a", "name": "A", "isPersonal": false, "role": "MEMBER"},
        }))
    }
}

#[tokio::test]
async fn dashboard_portal_cloud_and_learning_graph_routes() {
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: test-model\n  provider: openai\ntts:\n  provider: elevenlabs\n",
    )
    .unwrap();
    let dash = dashboard(None);
    let state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // Signed-out cloud agents → 409 portal_signin_required (not dashboard 401).
    let signed_out = client
        .get(format!("{base}/api/cloud/agents"))
        .send()
        .await
        .unwrap();
    assert_eq!(signed_out.status(), StatusCode::CONFLICT);
    let signed_out: Value = signed_out.json().await.unwrap();
    assert_eq!(
        signed_out["detail"]["code"],
        json!("portal_signin_required")
    );
    assert!(
        signed_out["detail"]["message"]
            .as_str()
            .unwrap()
            .contains("Sign in to Nous Portal")
    );

    std::fs::write(
        root.join("auth.json"),
        r#"{"version":1,"active_provider":"nous","providers":{"nous":{"access_token":"tok-123456","portal_base_url":"https://portal.example.test","inference_base_url":"https://infer.example.test","account_tier":"pro"}}}"#,
    )
    .unwrap();
    let portal: Value = client
        .get(format!("{base}/api/portal"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(portal["logged_in"], json!(true));
    assert_eq!(portal["provider"], json!("openai"));
    assert_eq!(portal["portal_url"], json!("https://portal.example.test"));
    assert_eq!(portal["inference_url"], json!("https://infer.example.test"));
    assert_eq!(portal["free_tier"], json!(false));
    assert_eq!(portal["features"].as_array().unwrap().len(), 7);

    let seen_org = Arc::new(Mutex::new(None));
    dash.set_cloud_agents_client(Arc::new(FakeCloudAgents {
        seen_org: Arc::clone(&seen_org),
    }));
    let agents: Value = client
        .get(format!("{base}/api/cloud/agents?org=a"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(agents["agents"][0]["id"], json!("ag1"));
    assert_eq!(agents["org"]["slug"], json!("a"));
    assert_eq!(*seen_org.lock().unwrap(), Some("a".to_owned()));

    // Learning graph: learned skills + memory cards + related/memory edges.
    std::fs::create_dir_all(root.join("skills/learned")).unwrap();
    std::fs::create_dir_all(root.join("skills/other")).unwrap();
    std::fs::write(
        root.join("skills/learned/SKILL.md"),
        "---\nname: learned\ndescription: Learned skill.\nmetadata:\n  hermes:\n    category: demo\n    related_skills: [other]\n---\n# Learned\nUse this learned skill.\n",
    )
    .unwrap();
    std::fs::write(
        root.join("skills/other/SKILL.md"),
        "---\nname: other\ndescription: Other skill.\n---\n# Other\n",
    )
    .unwrap();
    std::fs::write(
        root.join("skills/.usage.json"),
        r#"{"learned":{"use_count":2,"created_by":"agent","state":"active","pinned":false},"other":{"use_count":1,"created_by":"learn"},"unused":{"use_count":0}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("memories")).unwrap();
    std::fs::write(
        root.join("memories/MEMORY.md"),
        "Rust memory about learned\n§\nSecond memory",
    )
    .unwrap();
    std::fs::write(root.join("memories/USER.md"), "User profile fact").unwrap();

    let graph: Value = client
        .get(format!("{base}/api/learning/graph"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let nodes = graph["nodes"].as_array().unwrap();
    let learned = nodes.iter().find(|node| node["id"] == "learned").unwrap();
    assert_eq!(learned["kind"], json!("skill"));
    assert_eq!(learned["category"], json!("demo"));
    assert_eq!(learned["useCount"], json!(2));
    assert!(nodes.iter().any(|node| node["id"] == "other"));
    assert!(!nodes.iter().any(|node| node["id"] == "unused"));
    let memory_nodes: Vec<&Value> = nodes
        .iter()
        .filter(|node| node["kind"] == "memory")
        .collect();
    assert_eq!(memory_nodes.len(), 3);
    assert_eq!(graph["stats"]["learned_skills"], json!(2));
    assert_eq!(graph["stats"]["memory_nodes"], json!(3));
    assert!(
        graph["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["source"] == "learned" && edge["target"] == "other")
    );
    let memory_id = memory_nodes[0]["id"].as_str().unwrap().to_owned();
    assert!(memory_id.starts_with("memory:memory:0:"));

    let detail: Value = client
        .get(format!("{base}/api/learning/node?id={memory_id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["kind"], json!("memory"));
    assert_eq!(detail["content"], json!("Rust memory about learned"));
    let skill_detail: Value = client
        .get(format!("{base}/api/learning/node?id=learned"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(skill_detail["kind"], json!("skill"));
    assert!(
        skill_detail["content"]
            .as_str()
            .unwrap()
            .contains("Use this learned skill")
    );

    let edit_memory = client
        .put(format!("{base}/api/learning/node"))
        .json(&json!({"id": memory_id, "content": "Updated memory"}))
        .send()
        .await
        .unwrap();
    assert_eq!(edit_memory.status(), StatusCode::OK);
    let memory_text = std::fs::read_to_string(root.join("memories/MEMORY.md")).unwrap();
    assert!(memory_text.contains("Updated memory"), "{memory_text}");
    assert!(!memory_text.contains("Rust memory about learned"));
    assert!(memory_text.contains("Second memory"));

    let graph2: Value = client
        .get(format!("{base}/api/learning/graph"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let updated_memory_id = graph2["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["kind"] == "memory" && node["memorySource"] == "memory")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let empty_edit = client
        .put(format!("{base}/api/learning/node"))
        .json(&json!({"id": updated_memory_id, "content": "   "}))
        .send()
        .await
        .unwrap();
    assert_eq!(empty_edit.status(), StatusCode::BAD_REQUEST);
    let empty_edit: Value = empty_edit.json().await.unwrap();
    assert_eq!(
        empty_edit["detail"],
        json!("empty memory — use delete to remove it")
    );

    let edit_skill = client
        .put(format!("{base}/api/learning/node"))
        .json(&json!({
            "id": "learned",
            "content": "---\nname: learned\ndescription: Learned skill edited.\n---\n# Learned\nEdited body.\n"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(edit_skill.status(), StatusCode::OK);
    assert!(
        std::fs::read_to_string(root.join("skills/learned/SKILL.md"))
            .unwrap()
            .contains("Edited body")
    );
    let delete_skill = client
        .delete(format!("{base}/api/learning/node"))
        .json(&json!({"id": "other"}))
        .send()
        .await
        .unwrap();
    assert_eq!(delete_skill.status(), StatusCode::OK);
    assert!(!root.join("skills/other").exists());
    assert!(root.join("skills/.archive/other/SKILL.md").is_file());

    let stats: Value = client
        .get(format!("{base}/api/system/stats"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stats["ok"], json!(true));
    assert!(stats["cpu_count"].as_u64().unwrap() >= 1);
    let ssh = client
        .get(format!("{base}/api/ssh/ownership"))
        .send()
        .await
        .unwrap();
    assert!(matches!(
        ssh.status(),
        StatusCode::NOT_FOUND | StatusCode::OK
    ));
}

// ---- Gateway connections + OAuth + probe + SSH refusal -------------------

#[tokio::test]
async fn dashboard_gateway_connections_crud_probe_oauth_and_ssh() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let dash = dashboard(None);
    let state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();
    assert_eq!(
        anonymous
            .get(format!("{base}/api/gateway-connections"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let listed: Value = client
        .get(format!("{base}/api/gateway-connections"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed["secureTokenStorage"], json!(true));
    assert_eq!(listed["primary"], json!("local"));
    assert_eq!(listed["connections"][0]["id"], json!("local"));

    let tokenless = client
        .post(format!("{base}/api/gateway-connections"))
        .json(&json!({"kind": "remote", "label": "Tokenless", "url": "http://c:1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(tokenless.status(), StatusCode::BAD_REQUEST);
    assert!(
        tokenless.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("session token is required")
    );

    let saved = client
        .post(format!("{base}/api/gateway-connections"))
        .json(&json!({
            "kind": "remote",
            "label": "Homelab",
            "url": "10.0.0.5:9119/",
            "token": " tok-1234567890 ",
            "headers": {"CF-Access-Client-Id": "cf-secret-id", "Cookie": "dropped"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    let saved_text = saved.text().await.unwrap();
    assert!(!saved_text.contains("tok-1234567890"), "{saved_text}");
    assert!(!saved_text.contains("cf-secret-id"), "{saved_text}");
    let saved: Value = serde_json::from_str(&saved_text).unwrap();
    assert_eq!(saved["connection"]["id"], json!("homelab"));
    assert_eq!(saved["connection"]["url"], json!("http://10.0.0.5:9119"));
    assert_eq!(saved["connection"]["authMode"], json!("token"));
    assert_eq!(saved["connection"]["tokenSet"], json!(true));
    assert_eq!(saved["connection"]["tokenPreview"], json!("...567890"));
    assert_eq!(
        saved["connection"]["headerNames"],
        json!(["CF-Access-Client-Id"])
    );
    let on_disk: Value = serde_json::from_str(
        &std::fs::read_to_string(state_root.join("gateway-connections.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        on_disk["connections"][1]["token"],
        json!({"encoding": "plain", "value": "tok-1234567890"})
    );
    assert!(
        on_disk["connections"][1]
            .get("headers")
            .unwrap()
            .get("Cookie")
            .is_none()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(state_root.join("gateway-connections.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let dup_label = client
        .post(format!("{base}/api/gateway-connections"))
        .json(&json!({"kind": "remote", "label": "homelab", "url": "http://x:1", "token": "t"}))
        .send()
        .await
        .unwrap();
    assert_eq!(dup_label.status(), StatusCode::BAD_REQUEST);
    assert!(
        dup_label.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("Homelab")
    );
    let dup_url = client
        .post(format!("{base}/api/gateway-connections"))
        .json(&json!({"kind": "cloud", "label": "Other", "url": "HTTP://10.0.0.5:9119/"}))
        .send()
        .await
        .unwrap();
    assert_eq!(dup_url.status(), StatusCode::BAD_REQUEST);

    // Edit inherits omitted token/headers.
    let edit = client
        .post(format!("{base}/api/gateway-connections"))
        .json(&json!({"id": "homelab", "kind": "remote", "label": "Renamed"}))
        .send()
        .await
        .unwrap();
    assert_eq!(edit.status(), StatusCode::OK);
    let edit: Value = edit.json().await.unwrap();
    assert_eq!(edit["connection"]["tokenSet"], json!(true));
    assert_eq!(
        edit["connection"]["headerNames"],
        json!(["CF-Access-Client-Id"])
    );

    assert_eq!(
        client
            .post(format!("{base}/api/gateway-connections/homelab/primary"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["registry"]["primary"],
        json!("homelab")
    );
    assert_eq!(
        client
            .post(format!("{base}/api/gateway-connections/launch-mode"))
            .json(&json!({"mode": "last-used"}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["registry"]["launchMode"],
        json!("last-used")
    );
    assert_eq!(
        client
            .post(format!("{base}/api/gateway-connections/last-used"))
            .json(&json!({"id": "homelab"}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["registry"]["lastUsed"],
        json!("homelab")
    );
    assert_eq!(
        client
            .post(format!("{base}/api/gateway-connections/nope/primary"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(format!("{base}/api/gateway-connections/launch-mode"))
            .json(&json!({"mode": "sometimes"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .delete(format!("{base}/api/gateway-connections/local"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    // Probe local + loopback remote.
    let local_probe: Value = client
        .post(format!("{base}/api/gateway-connections/local/test"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(local_probe["ok"], json!(true));
    assert_eq!(local_probe["baseUrl"], Value::Null);
    let loopback_save = client
        .post(format!("{base}/api/gateway-connections"))
        .json(&json!({"kind": "remote", "label": "Loopback", "url": base, "token": TOKEN}))
        .send()
        .await
        .unwrap();
    assert_eq!(loopback_save.status(), StatusCode::OK);
    let loopback_id = loopback_save.json::<Value>().await.unwrap()["connection"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let probe: Value = client
        .post(format!("{base}/api/gateway-connections/{loopback_id}/test"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(probe["ok"], json!(true));
    assert_eq!(probe["baseUrl"], json!(base));
    assert!(probe["version"].is_string());

    // OAuth PKCE native flow against a loopback fake remote.
    #[derive(Clone)]
    struct RemoteState {
        challenge: Arc<Mutex<Option<String>>>,
    }
    async fn remote_status() -> Json<Value> {
        Json(json!({"auth_flows": ["native_pkce"]}))
    }
    async fn remote_token(
        axum::extract::State(state): axum::extract::State<RemoteState>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        let verifier = body
            .get("code_verifier")
            .and_then(Value::as_str)
            .unwrap_or("");
        let digest = Sha256::digest(verifier.as_bytes());
        let computed = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        let expected = state.challenge.lock().unwrap().clone();
        if expected.as_deref() != Some(computed.as_str())
            || body.get("code").and_then(Value::as_str) != Some("code-1")
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": "Invalid or expired authorization code."})),
            );
        }
        (
            StatusCode::OK,
            Json(json!({
                "access_token": "at-1",
                "refresh_token": "rt-1",
                "token_type": "Bearer",
                "expires_at": now_secs() as i64 + 3600,
                "provider": "basic",
                "user_id": "u1",
            })),
        )
    }
    let remote_state = RemoteState {
        challenge: Arc::new(Mutex::new(None)),
    };
    let remote_app = Router::new()
        .route("/api/status", get(remote_status))
        .route("/auth/native/token", post(remote_token))
        .with_state(remote_state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote_addr = listener.local_addr().unwrap();
    let remote_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, remote_app.into_make_service()).await;
    });
    let remote_base = format!("http://{remote_addr}");
    let oauth_save = client
        .post(format!("{base}/api/gateway-connections"))
        .json(&json!({
            "kind": "remote",
            "label": "OAuth Remote",
            "url": remote_base,
            "authMode": "oauth",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(oauth_save.status(), StatusCode::OK);
    let oauth_id = oauth_save.json::<Value>().await.unwrap()["connection"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let started: Value = client
        .post(format!(
            "{base}/api/gateway-connections/{oauth_id}/oauth/start"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(started["ok"], json!(true));
    let authorize = reqwest::Url::parse(started["authorizeUrl"].as_str().unwrap()).unwrap();
    let params: HashMap<String, String> = authorize.query_pairs().into_owned().collect();
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(
        params["redirect_uri"],
        format!(
            "http://127.0.0.1:{}/webapp/gateway-connections/oauth/callback",
            base.rsplit(':').next().unwrap()
        )
    );
    *remote_state.challenge.lock().unwrap() = Some(params["code_challenge"].clone());
    let callback = format!(
        "{}?code=code-1&state={}",
        params["redirect_uri"], params["state"]
    );
    let forged = client
        .post(format!("{base}/api/gateway-connections/{oauth_id}/oauth/complete"))
        .json(&json!({"url": "http://127.0.0.1:9/webapp/gateway-connections/oauth/callback?code=x&state=forged"}))
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), StatusCode::BAD_REQUEST);
    let completed = client
        .post(format!(
            "{base}/api/gateway-connections/{oauth_id}/oauth/complete"
        ))
        .json(&json!({"url": callback}))
        .send()
        .await
        .unwrap();
    assert_eq!(completed.status(), StatusCode::OK);
    let completed: Value = completed.json().await.unwrap();
    assert_eq!(completed["connectionId"], json!(oauth_id));
    assert_eq!(completed["provider"], json!("basic"));
    let status: Value = client
        .get(format!("{base}/api/gateway-connections/{oauth_id}/oauth"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["signedIn"], json!(true));
    assert_eq!(status["userId"], json!("u1"));
    let tokens_text =
        std::fs::read_to_string(state_root.join("gateway-connection-tokens.json")).unwrap();
    assert!(tokens_text.contains("at-1"));
    let signed_out = client
        .delete(format!("{base}/api/gateway-connections/{oauth_id}/oauth"))
        .send()
        .await
        .unwrap();
    assert_eq!(signed_out.status(), StatusCode::OK);
    let status: Value = client
        .get(format!("{base}/api/gateway-connections/{oauth_id}/oauth"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["signedIn"], json!(false));

    // SSH entry CRUD + bounded reach refusal.
    let ssh_save = client
        .post(format!("{base}/api/gateway-connections"))
        .json(&json!({
            "kind": "ssh",
            "label": "Box",
            "host": "ssh me@box.example:2222",
            "remoteProfile": "research",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ssh_save.status(), StatusCode::OK);
    let ssh_conn = ssh_save.json::<Value>().await.unwrap()["connection"].clone();
    let ssh_id = ssh_conn["id"].as_str().unwrap().to_owned();
    assert_eq!(ssh_conn["host"], json!("box.example"));
    assert_eq!(ssh_conn["user"], json!("me"));
    assert_eq!(ssh_conn["port"], json!(2222));
    assert_eq!(ssh_conn["remoteProfile"], json!("research"));
    assert_eq!(
        client
            .post(format!("{base}/api/gateway-connections"))
            .json(&json!({"kind": "ssh", "label": "Dup", "host": "me@box.example:2222", "remoteProfile": "research"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let ssh_status: Value = client
        .get(format!("{base}/api/gateway-connections/{ssh_id}/ssh"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ssh_status["ok"], json!(true));
    assert_eq!(ssh_status["connected"], json!(false));
    let ssh_connect = client
        .post(format!("{base}/api/gateway-connections/{ssh_id}/ssh"))
        .send()
        .await
        .unwrap();
    assert_eq!(ssh_connect.status(), StatusCode::BAD_GATEWAY);
    let ssh_connect: Value = ssh_connect.json().await.unwrap();
    assert_eq!(ssh_connect["detail"]["kind"], json!("not_supported"));
    let ssh_delete: Value = client
        .delete(format!("{base}/api/gateway-connections/{ssh_id}/ssh"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ssh_delete["disconnected"], json!(false));

    // Corrupt store is backed up aside and normalized on the next mutation.
    std::fs::write(state_root.join("gateway-connections.json"), "{not json").unwrap();
    let repaired = client
        .post(format!("{base}/api/gateway-connections/launch-mode"))
        .json(&json!({"mode": "last-used"}))
        .send()
        .await
        .unwrap();
    assert_eq!(repaired.status(), StatusCode::OK);
    let repaired: Value = repaired.json().await.unwrap();
    assert_eq!(repaired["registry"]["launchMode"], json!("last-used"));
    let has_backup = std::fs::read_dir(&state_root)
        .unwrap()
        .flatten()
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("gateway-connections.json.corrupt-")
        });
    assert!(has_backup);
    remote_handle.abort();
}

// ---- Messaging relay + platforms + onboarding ----------------------------

struct FakeRelay {
    fail: Mutex<Option<String>>,
}

impl super::messaging_relay_admin::RelayControl for FakeRelay {
    fn call(
        &self,
        _profile_root: &Path,
        params: Value,
    ) -> Result<Value, super::messaging_relay_admin::RelayControlError> {
        if let Some(code) = self.fail.lock().unwrap().clone() {
            return Err(super::messaging_relay_admin::RelayControlError {
                message: format!("failure: {code}"),
                code,
            });
        }
        Ok(json!({"ok": true, "echo": params}))
    }
}

struct FakeOnboardingDriver {
    telegram_ready: AtomicBool,
}

impl super::messaging_admin::MessagingOnboardingDriver for FakeOnboardingDriver {
    fn telegram_create(&self, bot_name: &str) -> Result<Value, String> {
        Ok(json!({
            "pairing_id": "pair-1",
            "poll_token": "poll-token",
            "expires_at": "2099-01-01T00:00:00Z",
            "deep_link": format!("https://t.me/bot?start={}", bot_name.replace(' ', "_")),
            "suggested_username": "hermes_bot",
            "qr_payload": "qr-data",
        }))
    }

    fn telegram_poll(
        &self,
        _pairing_id: &str,
        _poll_token: &str,
    ) -> Result<Value, super::messaging_admin::TelegramPollError> {
        if self.telegram_ready.load(Ordering::Relaxed) {
            Ok(json!({
                "status": "ready",
                "token": "token-1",
                "bot_username": "hermes_bot",
                "owner_user_id": "123",
            }))
        } else {
            Ok(json!({"status": "waiting"}))
        }
    }

    fn whatsapp_launch(
        &self,
        _profile: &Path,
        _mode: &str,
        _allowed_users: &str,
        _reset_session: bool,
        _session_path: &Path,
    ) -> Result<Value, String> {
        Ok(json!({
            "status": "connected",
            "qr_payload": "qr-whatsapp",
            "account_id": "acct-1",
            "account_name": "Phone",
            "account_phone": "+15550001111",
        }))
    }
}

#[tokio::test]
async fn dashboard_messaging_relay_platforms_and_onboarding_routes() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(
        &state_root,
        "worker",
        "platforms:\n  telegram:\n    enabled: true\n",
    );
    std::fs::write(worker.join(".env"), "TELEGRAM_BOT_TOKEN=worker-token\n").unwrap();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: test-model\nplatforms:\n  telegram:\n    enabled: true\n  whatsapp:\n    enabled: true\n  webhook:\n    enabled: true\n  msgraph_webhook:\n    enabled: true\n    extra:\n      client_state: state\n  api_server:\n    enabled: true\n    key: kkkkkkkkkkkkkkkkkkkkkkkk\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".env"),
        "TELEGRAM_BOT_TOKEN=root-secret-token\nWHATSAPP_ENABLED=true\n",
    )
    .unwrap();
    let dash = dashboard(None);
    let state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // Relay seam: default 503 gateway_not_answering, then injected fake outcomes.
    let default_relay = client
        .get(format!("{base}/api/messaging/relay"))
        .send()
        .await
        .unwrap();
    assert_eq!(default_relay.status(), StatusCode::SERVICE_UNAVAILABLE);
    let default_relay: Value = default_relay.json().await.unwrap();
    assert_eq!(
        default_relay["detail"]["code"],
        json!("gateway_not_answering")
    );
    let relay = Arc::new(FakeRelay {
        fail: Mutex::new(None),
    });
    dash.set_relay_control(relay.clone());
    let status: Value = client
        .get(format!("{base}/api/messaging/relay"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["echo"]["action"], json!("status"));
    let requested: Value = client
        .post(format!("{base}/api/messaging/relay/telegram/link"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(requested["echo"]["platform"], json!("telegram"));
    assert_eq!(requested["echo"]["action"], json!("request"));
    let link_state: Value = client
        .get(format!("{base}/api/messaging/relay/link/code-1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(link_state["echo"]["code"], json!("code-1"));
    let unlinked: Value = client
        .delete(format!("{base}/api/messaging/relay/telegram/accounts/u1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unlinked["echo"]["action"], json!("unlink"));
    assert_eq!(unlinked["echo"]["platform_user_id"], json!("u1"));
    *relay.fail.lock().unwrap() = Some("relay_not_provisioned".to_owned());
    assert_eq!(
        client
            .get(format!("{base}/api/messaging/relay"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    *relay.fail.lock().unwrap() = Some("connector_refused".to_owned());
    assert_eq!(
        client
            .get(format!("{base}/api/messaging/relay"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );

    // Platforms status (profile-scoped, token-free + credential platforms).
    let tester_platforms: Value = client
        .get(format!("{base}/api/messaging/platforms"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let by_id = |payload: &Value, id: &str| -> Value {
        payload["platforms"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap()
            .clone()
    };
    let telegram = by_id(&tester_platforms, "telegram");
    assert_eq!(telegram["enabled"], json!(true));
    assert_eq!(telegram["configured"], json!(true));
    let token_field = telegram["env_vars"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["key"] == "TELEGRAM_BOT_TOKEN")
        .unwrap()
        .clone();
    assert_eq!(token_field["is_set"], json!(true));
    assert_ne!(token_field["redacted_value"], json!("root-secret-token"));
    let whatsapp = by_id(&tester_platforms, "whatsapp");
    assert_eq!(
        (
            whatsapp["enabled"].as_bool(),
            whatsapp["configured"].as_bool()
        ),
        (Some(true), Some(true))
    );
    assert_eq!(
        by_id(&tester_platforms, "webhook")["configured"],
        json!(true)
    );
    assert_eq!(
        by_id(&tester_platforms, "msgraph_webhook")["configured"],
        json!(true)
    );
    assert_eq!(
        by_id(&tester_platforms, "api_server")["configured"],
        json!(true)
    );
    assert!(tester_platforms["signature"].as_str().unwrap().len() == 16);
    let signature: Value = client
        .get(format!("{base}/api/messaging/platforms/signature"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(signature["signature"], tester_platforms["signature"]);

    std::fs::write(root.join(".env"), "TELEGRAM_BOT_TOKEN=root-secret-token\n").unwrap();
    let whatsapp = by_id(
        &client
            .get(format!("{base}/api/messaging/platforms"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap(),
        "whatsapp",
    );
    assert_eq!(whatsapp["enabled"], json!(true));
    assert_eq!(whatsapp["configured"], json!(false));
    std::fs::write(
        root.join(".env"),
        "TELEGRAM_BOT_TOKEN=root-secret-token\nWHATSAPP_ENABLED=false\n",
    )
    .unwrap();
    let whatsapp = by_id(
        &client
            .get(format!("{base}/api/messaging/platforms"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap(),
        "whatsapp",
    );
    assert_eq!(whatsapp["enabled"], json!(false));
    assert_eq!(whatsapp["configured"], json!(false));

    // Worker profile isolation + update validation/writes.
    let worker_platforms: Value = client
        .get(format!("{base}/api/messaging/platforms?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let worker_telegram = by_id(&worker_platforms, "telegram");
    assert_eq!(worker_telegram["configured"], json!(true));
    assert_eq!(worker_telegram["enabled"], json!(true));
    let updated = client
        .put(format!(
            "{base}/api/messaging/platforms/telegram?profile=worker"
        ))
        .json(&json!({
            "env": {"TELEGRAM_BOT_TOKEN": "new-worker-token"},
            "clear_env": ["TELEGRAM_ALLOWED_USERS"],
            "enabled": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), StatusCode::OK);
    let updated: Value = updated.json().await.unwrap();
    assert_eq!(updated["ok"], json!(true));
    assert_eq!(updated["hot_served"], json!(false));
    let worker_env = std::fs::read_to_string(worker.join(".env")).unwrap();
    assert!(worker_env.contains("TELEGRAM_BOT_TOKEN=new-worker-token"));
    assert!(
        std::fs::read_to_string(worker.join("config.yaml"))
            .unwrap()
            .contains("enabled: true")
    );
    assert!(
        std::fs::read_to_string(root.join(".env"))
            .unwrap()
            .contains("root-secret-token")
    );
    let disallowed = client
        .put(format!(
            "{base}/api/messaging/platforms/telegram?profile=worker"
        ))
        .json(&json!({"env": {"NOT_ALLOWED_KEY": "x"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(disallowed.status(), StatusCode::BAD_REQUEST);
    let disallowed: Value = disallowed.json().await.unwrap();
    assert!(
        disallowed["detail"]
            .as_str()
            .unwrap()
            .contains("is not configurable for Telegram")
    );
    let redacted = client
        .put(format!(
            "{base}/api/messaging/platforms/telegram?profile=worker"
        ))
        .json(&json!({"env": {"TELEGRAM_BOT_TOKEN": "«redacted-secret»"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(redacted.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        client
            .put(format!("{base}/api/messaging/platforms/nope"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let test_disabled = client
        .post(format!(
            "{base}/api/messaging/platforms/telegram/test?profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(test_disabled["ok"], json!(false));
    assert!(
        test_disabled["message"]
            .as_str()
            .unwrap()
            .contains("Gateway is not running")
    );
    let install = client
        .post(format!(
            "{base}/api/messaging/catalog/demo/install?profile=worker"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(install["ok"], json!(false));

    // Onboarding drivers.
    let driver = Arc::new(FakeOnboardingDriver {
        telegram_ready: AtomicBool::new(false),
    });
    dash.set_messaging_onboarding_driver(driver.clone());
    let started: Value = client
        .post(format!("{base}/api/messaging/telegram/onboarding/start"))
        .json(&json!({"bot_name": "My Bot"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(started["pairing_id"], json!("pair-1"));
    assert_eq!(started["suggested_username"], json!("hermes_bot"));
    assert_eq!(started["deep_link"], json!("https://t.me/bot?start=My_Bot"));
    let waiting: Value = client
        .get(format!("{base}/api/messaging/telegram/onboarding/pair-1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(waiting["status"], json!("waiting"));
    driver.telegram_ready.store(true, Ordering::Relaxed);
    let ready: Value = client
        .get(format!("{base}/api/messaging/telegram/onboarding/pair-1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ready["status"], json!("ready"));
    assert_eq!(ready["bot_username"], json!("hermes_bot"));
    let bad_ids = client
        .post(format!(
            "{base}/api/messaging/telegram/onboarding/pair-1/apply?profile=worker"
        ))
        .json(&json!({"allowed_user_ids": ["abc"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_ids.status(), StatusCode::BAD_REQUEST);
    let applied = client
        .post(format!(
            "{base}/api/messaging/telegram/onboarding/pair-1/apply?profile=worker"
        ))
        .json(&json!({"allowed_user_ids": ["123", "456", "123"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(applied.status(), StatusCode::OK);
    let applied: Value = applied.json().await.unwrap();
    assert_eq!(applied["platform"], json!("telegram"));
    assert_eq!(applied["needs_restart"], json!(true));
    let worker_env = std::fs::read_to_string(worker.join(".env")).unwrap();
    assert!(
        worker_env.contains("TELEGRAM_BOT_TOKEN=token-1"),
        "{worker_env}"
    );
    assert!(
        worker_env.contains("TELEGRAM_ALLOWED_USERS=123,456"),
        "{worker_env}"
    );
    assert!(
        std::fs::read_to_string(worker.join("config.yaml"))
            .unwrap()
            .contains("telegram:")
    );
    assert_eq!(
        client
            .get(format!("{base}/api/messaging/telegram/onboarding/pair-1"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(format!(
                "{base}/api/messaging/telegram/onboarding/missing/apply"
            ))
            .json(&json!({"allowed_user_ids": ["123"]}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    let bad_mode = client
        .post(format!("{base}/api/messaging/whatsapp/onboarding/start"))
        .json(&json!({"mode": "weird"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_mode.status(), StatusCode::BAD_REQUEST);
    let whatsapp: Value = client
        .post(format!("{base}/api/messaging/whatsapp/onboarding/start"))
        .json(&json!({"mode": "bot"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(whatsapp["status"], json!("connected"));
    assert_eq!(whatsapp["qr_payload"], json!("qr-whatsapp"));
    let pairing_id = whatsapp["pairing_id"].as_str().unwrap().to_owned();
    let status: Value = client
        .get(format!(
            "{base}/api/messaging/whatsapp/onboarding/{pairing_id}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["account_phone"], json!("+15550001111"));
    let applied = client
        .post(format!(
            "{base}/api/messaging/whatsapp/onboarding/{pairing_id}/apply"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(applied.status(), StatusCode::OK);
    let applied: Value = applied.json().await.unwrap();
    assert_eq!(applied["platform"], json!("whatsapp"));
    let root_env = std::fs::read_to_string(root.join(".env")).unwrap();
    assert!(root_env.contains("WHATSAPP_MODE=bot"), "{root_env}");
    assert!(
        root_env.contains("WHATSAPP_DM_POLICY=pairing"),
        "{root_env}"
    );
    assert!(root_env.contains("WHATSAPP_ENABLED=true"), "{root_env}");
    assert!(
        std::fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("whatsapp:")
    );
    assert_eq!(
        client
            .get(format!(
                "{base}/api/messaging/whatsapp/onboarding/{pairing_id}"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let cancelled = client
        .delete(format!("{base}/api/messaging/whatsapp/onboarding/unknown"))
        .send()
        .await
        .unwrap();
    assert_eq!(cancelled.status(), StatusCode::OK);
}

// ---- Uploads -------------------------------------------------------------

fn file_modified_old(path: &Path, age: Duration) {
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - age).unwrap();
    drop(file);
}

#[tokio::test]
async fn dashboard_chat_file_upload_stages_safely_and_bounds_size() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(&state_root, "worker", "{}\n");
    std::fs::write(
        root.join("config.yaml"),
        "monitoring:\n  install_id: inst-1\n",
    )
    .unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let anonymous = no_redirect_client();
    let form = reqwest::multipart::Form::new().part(
        "file",
        reqwest::multipart::Part::bytes(b"nope".to_vec()).file_name("x.txt"),
    );
    assert_eq!(
        anonymous
            .post(format!("{base}/api/chat/file-upload"))
            .multipart(form)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let upload_root = root.join("uploads");
    std::fs::create_dir_all(&upload_root).unwrap();
    let abandoned = upload_root.join("web-abandoned-old.txt");
    let unrelated = upload_root.join("keep-me.txt");
    std::fs::write(&abandoned, "old").unwrap();
    std::fs::write(&unrelated, "keep").unwrap();
    file_modified_old(&abandoned, Duration::from_secs(8 * 24 * 60 * 60));

    let form = reqwest::multipart::Form::new().part(
        "file",
        reqwest::multipart::Part::bytes(b"browser bytes".to_vec())
            .file_name("../notes from browser.txt"),
    );
    let response = client
        .post(format!("{base}/api/chat/file-upload"))
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let payload: Value = response.json().await.unwrap();
    assert_eq!(payload["ok"], json!(true));
    assert_eq!(payload["size"], json!(13));
    let staged = PathBuf::from(payload["path"].as_str().unwrap());
    assert_eq!(staged.parent(), Some(upload_root.as_path()));
    assert!(
        staged
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("notes-from-browser.txt")
    );
    assert_eq!(std::fs::read(&staged).unwrap(), b"browser bytes");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&staged).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert!(!abandoned.exists());
    assert!(unrelated.exists());
    assert_eq!(payload["staged_upload"]["install_id"], json!("inst-1"));
    assert_eq!(
        payload["staged_upload"]["profile_home"],
        json!(root.display().to_string())
    );

    // Filename normalization: unicode stem, compound suffix, overlong suffix.
    for (filename, suffix) in [
        ("отчёт.docx", ".docx"),
        ("report.tar.gz", ".gz"),
        ("!!!.PDF", ".PDF"),
    ] {
        let form = reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(b"x".to_vec()).file_name(filename),
        );
        let response = client
            .post(format!("{base}/api/chat/file-upload"))
            .multipart(form)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{filename}");
        let payload: Value = response.json().await.unwrap();
        let name = PathBuf::from(payload["path"].as_str().unwrap())
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(name.ends_with(suffix), "{filename} -> {name}");
        assert!(
            name.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')),
            "{filename} -> {name}"
        );
        assert!(name.len() <= 120, "{}", name.len());
    }
    let long_name = format!("x.{}", "a".repeat(200));
    let form = reqwest::multipart::Form::new().part(
        "file",
        reqwest::multipart::Part::bytes(b"x".to_vec()).file_name(long_name),
    );
    let response: Value = client
        .post(format!("{base}/api/chat/file-upload"))
        .multipart(form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let name = PathBuf::from(response["path"].as_str().unwrap())
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let safe_name = name.strip_prefix("web-").unwrap();
    let safe_name = safe_name.get(17..).unwrap();
    assert!(safe_name.len() <= 120, "{safe_name}");
    assert!(safe_name.starts_with('x'));
    assert!(safe_name.contains('.'));

    // Sibling profile scope.
    let form = reqwest::multipart::Form::new().part(
        "file",
        reqwest::multipart::Part::bytes(b"worker bytes".to_vec()).file_name("worker.txt"),
    );
    let response: Value = client
        .post(format!("{base}/api/chat/file-upload?profile=worker"))
        .multipart(form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let staged = PathBuf::from(response["path"].as_str().unwrap());
    assert_eq!(
        staged.parent().unwrap().canonicalize().unwrap(),
        worker.join("uploads").canonicalize().unwrap()
    );
    assert_eq!(
        client
            .post(format!("{base}/api/chat/file-upload?profile=ghost"))
            .multipart(reqwest::multipart::Form::new().part(
                "file",
                reqwest::multipart::Part::bytes(b"x".to_vec()).file_name("x.txt"),
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Missing file part + oversize refusal leave no partial file behind.
    let form = reqwest::multipart::Form::new().text("other", "value");
    let missing = client
        .post(format!("{base}/api/chat/file-upload"))
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    let before = std::fs::read_dir(root.join("uploads")).unwrap().count();
    let form = reqwest::multipart::Form::new().part(
        "file",
        reqwest::multipart::Part::bytes(vec![b'x'; 16 * 1024 * 1024 + 1]).file_name("large.bin"),
    );
    let oversize = client
        .post(format!("{base}/api/chat/file-upload"))
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(oversize.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let after = std::fs::read_dir(root.join("uploads")).unwrap().count();
    assert_eq!(before, after);
}

// ---- Audio / voice -------------------------------------------------------

const AUDIO_LEAK: &str = "provider rejected key sk-proj-A1b2C3d4E5f6G7h8I9j0K1l2M3n4 (Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123)";

#[derive(Default)]
struct FakeAudio {
    fail: AtomicBool,
    unauthorized_voices: AtomicBool,
    upstream_voices: AtomicBool,
    live_fail: AtomicBool,
}

#[async_trait]
impl super::audio_admin::AudioRuntime for FakeAudio {
    async fn speak(
        &self,
        _profile: &Path,
        _text: &str,
    ) -> Result<super::audio_admin::SpeakOutput, super::audio_admin::SpeakError> {
        if self.fail.load(Ordering::Relaxed) {
            return Err(super::audio_admin::SpeakError::BadRequest(
                AUDIO_LEAK.to_owned(),
            ));
        }
        Ok(super::audio_admin::SpeakOutput {
            bytes: b"ID3".to_vec(),
            mime_type: "audio/mpeg".to_owned(),
            provider: Some("fake-tts".to_owned()),
        })
    }

    async fn transcribe(
        &self,
        _profile: &Path,
        _audio: &[u8],
        _mime_type: &str,
    ) -> Result<super::audio_admin::TranscribeOutput, super::audio_admin::TranscribeError> {
        if self.fail.load(Ordering::Relaxed) {
            return Err(super::audio_admin::TranscribeError::BadRequest(
                AUDIO_LEAK.to_owned(),
            ));
        }
        Ok(super::audio_admin::TranscribeOutput {
            transcript: " hello world ".to_owned(),
            provider: Some("fake-stt".to_owned()),
        })
    }

    async fn elevenlabs_voices(
        &self,
        _profile: &Path,
        _api_key: &str,
    ) -> Result<Value, super::audio_admin::VoicesError> {
        if self.unauthorized_voices.load(Ordering::Relaxed) {
            return Err(super::audio_admin::VoicesError::Unauthorized);
        }
        if self.upstream_voices.load(Ordering::Relaxed) {
            return Err(super::audio_admin::VoicesError::Upstream(
                AUDIO_LEAK.to_owned(),
            ));
        }
        Ok(json!({
            "available": true,
            "voices": [{"voice_id": "v1", "name": "Voice", "label": "Voice (calm)"}],
        }))
    }

    async fn voice_live_session(
        &self,
        _profile: &Path,
        _sdp: &str,
        _history: Option<&Value>,
    ) -> Result<Value, super::audio_admin::LiveError> {
        if self.live_fail.load(Ordering::Relaxed) {
            return Err(super::audio_admin::LiveError::Upstream(
                AUDIO_LEAK.to_owned(),
            ));
        }
        Ok(json!({
            "session": {"id": "sess-1"},
            "transport": {"type": "webrtc", "sdp": "answer"},
        }))
    }

    async fn warm_tts(&self, _profile: &Path, _lease: &str) -> Result<Value, String> {
        if self.fail.load(Ordering::Relaxed) {
            return Err(AUDIO_LEAK.to_owned());
        }
        Ok(json!({"action": "loaded", "warmed": true, "provider": "fake"}))
    }

    async fn warm_stt(&self, _profile: &Path, _lease: &str) -> Result<Value, String> {
        if self.fail.load(Ordering::Relaxed) {
            return Err(AUDIO_LEAK.to_owned());
        }
        Ok(json!({"action": "loaded", "warmed": true}))
    }
}

fn assert_redacted_audio(text: &str) {
    assert!(
        !text.contains("sk-proj-A1b2C3d4E5f6G7h8I9j0K1l2M3n4"),
        "{text}"
    );
    assert!(!text.contains("abcdefghijklmnopqrstuvwxyz0123"), "{text}");
}

#[tokio::test]
async fn dashboard_audio_routes_config_speak_transcribe_voices_live_and_leases() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let _worker = create_sibling_profile(&state_root, "worker", "{}\n");
    let dash = dashboard(None);
    let runtime = Arc::new(FakeAudio::default());
    dash.set_audio_runtime(runtime.clone());
    let state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();
    assert_eq!(
        anonymous
            .post(format!("{base}/api/audio/speak"))
            .json(&json!({"text": "hi"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let speak = client
        .post(format!("{base}/api/audio/speak"))
        .json(&json!({"text": "hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(speak.status(), StatusCode::OK);
    let speak: Value = speak.json().await.unwrap();
    assert_eq!(
        speak["data_url"],
        json!(format!(
            "data:audio/mpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(b"ID3")
        ))
    );
    assert_eq!(speak["provider"], json!("fake-tts"));
    assert_eq!(
        client
            .post(format!("{base}/api/audio/speak"))
            .json(&json!({"text": "   "}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    for bad in [
        json!({"data_url": "nope"}),
        json!({"data_url": "data:audio/webm;base64,@@@"}),
        json!({"data_url": "data:text/plain;base64,aGk="}),
        json!({"data_url": "data:audio/webm,notbase64"}),
        json!({"data_url": "data:audio/webm;base64,"}),
    ] {
        assert_eq!(
            client
                .post(format!("{base}/api/audio/transcribe"))
                .json(&bad)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
    let audio_b64 = base64::engine::general_purpose::STANDARD.encode(b"audio-bytes");
    let transcribe = client
        .post(format!("{base}/api/audio/transcribe"))
        .json(&json!({"data_url": format!("data:audio/webm;base64,{audio_b64}")}))
        .send()
        .await
        .unwrap();
    assert_eq!(transcribe.status(), StatusCode::OK);
    let transcribe: Value = transcribe.json().await.unwrap();
    assert_eq!(transcribe["transcript"], json!("hello world"));
    assert_eq!(transcribe["provider"], json!("fake-stt"));

    // Client voice config: relay when disabled, direct credentials when configured.
    std::fs::write(root.join("config.yaml"), "voice:\n  client_direct: false\n").unwrap();
    let config: Value = client
        .get(format!("{base}/api/audio/voice-config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(config["ok"], json!(true));
    assert_eq!(config["stt"]["mode"], json!("relay"));
    assert_eq!(
        config["stt"]["reason"],
        json!("voice.client_direct disabled")
    );
    assert_eq!(config["tts"]["mode"], json!("relay"));
    assert_eq!(config["stt"]["streaming"], json!(false));
    std::fs::write(
        root.join("config.yaml"),
        "voice:\n  client_direct: true\nstt:\n  provider: groq\ntts:\n  provider: elevenlabs\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".env"),
        "GROQ_API_KEY=groq-key\nELEVENLABS_API_KEY=eleven-key\n",
    )
    .unwrap();
    let config: Value = client
        .get(format!("{base}/api/audio/voice-config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(config["stt"]["mode"], json!("direct"));
    assert_eq!(config["stt"]["wire"], json!("openai-multipart"));
    assert_eq!(config["stt"]["provider"], json!("groq"));
    assert_eq!(config["stt"]["api_key"], json!("groq-key"));
    assert_eq!(config["stt"]["streaming"], json!(false));
    assert_eq!(config["tts"]["mode"], json!("direct"));
    assert_eq!(config["tts"]["wire"], json!("elevenlabs-tts"));
    assert_eq!(config["tts"]["provider"], json!("elevenlabs"));
    assert_eq!(config["tts"]["api_key"], json!("eleven-key"));
    assert_eq!(
        client
            .get(format!("{base}/api/audio/voice-config?profile=ghost"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Live STT capability reflects stt.streaming + provider wire/credentials.
    std::fs::write(
        root.join("config.yaml"),
        "voice:\n  client_direct: true\nstt:\n  provider: openai\n  streaming: true\n  openai:\n    base_url: http://127.0.0.1:9/v1\n",
    )
    .unwrap();
    std::fs::write(root.join(".env"), "OPENAI_API_KEY=openai-key\n").unwrap();
    let config: Value = client
        .get(format!("{base}/api/audio/voice-config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(config["stt"]["mode"], json!("direct"));
    assert_eq!(config["stt"]["streaming"], json!(true));
    assert_eq!(config["tts"]["mode"], json!("relay"));
    std::fs::write(
        root.join(".env"),
        "GROQ_API_KEY=groq-key\nELEVENLABS_API_KEY=eleven-key\n",
    )
    .unwrap();

    // GPT-Live status + session.
    std::fs::write(
        root.join("config.yaml"),
        "voice:\n  voice_chat_mode: gpt-live\n  gpt_live:\n    model: gpt-live-1\n    voice: cedar\n    api_key: live-key\n",
    )
    .unwrap();
    let live_status: Value = client
        .get(format!("{base}/api/audio/voice-live/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(live_status["mode"], json!("gpt-live"));
    assert_eq!(live_status["available"], json!(true));
    assert_eq!(live_status["voice"], json!("cedar"));
    std::fs::write(
        root.join("config.yaml"),
        "voice:\n  voice_chat_mode: chained\n",
    )
    .unwrap();
    let live_status: Value = client
        .get(format!("{base}/api/audio/voice-live/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(live_status["available"], json!(false));
    assert_eq!(
        client
            .post(format!("{base}/api/audio/voice-live/session"))
            .json(&json!({"sdp": "   "}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let live = client
        .post(format!("{base}/api/audio/voice-live/session"))
        .json(&json!({"sdp": "v=0\r\n"}))
        .send()
        .await
        .unwrap();
    assert_eq!(live.status(), StatusCode::OK);
    let live: Value = live.json().await.unwrap();
    assert_eq!(live["ok"], json!(true));
    assert_eq!(live["session"]["id"], json!("sess-1"));

    // ElevenLabs voices.
    let no_key: Value = client
        .get(format!("{base}/api/audio/elevenlabs/voices?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(no_key["available"], json!(false));
    assert_eq!(no_key["voices"], json!([]));
    let voices: Value = client
        .get(format!("{base}/api/audio/elevenlabs/voices"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(voices["available"], json!(true));
    assert_eq!(voices["voices"][0]["voice_id"], json!("v1"));
    runtime.unauthorized_voices.store(true, Ordering::Relaxed);
    let unauthorized: Value = client
        .get(format!("{base}/api/audio/elevenlabs/voices"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unauthorized["available"], json!(false));
    assert_eq!(unauthorized["error"], json!("unauthorized"));
    runtime.unauthorized_voices.store(false, Ordering::Relaxed);
    runtime.upstream_voices.store(true, Ordering::Relaxed);
    assert_eq!(
        client
            .get(format!("{base}/api/audio/elevenlabs/voices"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_GATEWAY
    );
    runtime.upstream_voices.store(false, Ordering::Relaxed);

    // Leases + error redaction.
    let lease: Value = client
        .post(format!("{base}/api/audio/tts-lease"))
        .json(&json!({"lease": "desk:1"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(lease["ok"], json!(true));
    assert_eq!(lease["active"], json!(true));
    assert_eq!(lease["leases"], json!(1));
    assert_eq!(lease["action"], json!("loaded"));
    let lease2: Value = client
        .post(format!("{base}/api/audio/tts-lease"))
        .json(&json!({"lease": "desk:2", "active": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(lease2["leases"], json!(2));
    let release1: Value = client
        .post(format!("{base}/api/audio/tts-lease"))
        .json(&json!({"lease": "desk:1", "active": false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(release1["leases"], json!(1));
    assert_eq!(release1["released"], json!(0));
    let release2: Value = client
        .post(format!("{base}/api/audio/tts-lease"))
        .json(&json!({"lease": "desk:2", "active": false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(release2["leases"], json!(0));
    assert_eq!(release2["released"], json!(1));
    assert_eq!(
        client
            .post(format!("{base}/api/audio/tts-lease"))
            .json(&json!({"lease": "  "}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(format!("{base}/api/audio/tts-lease?profile=ghost"))
            .json(&json!({"lease": "desk:x", "active": true}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let released_ghost = client
        .post(format!("{base}/api/audio/tts-lease?profile=ghost"))
        .json(&json!({"lease": "desk:x", "active": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(released_ghost.status(), StatusCode::OK);
    let stt: Value = client
        .post(format!("{base}/api/audio/stt-lease"))
        .json(&json!({"lease": "mic:1"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stt["ok"], json!(true));
    assert_eq!(stt["action"], json!("loaded"));

    runtime.fail.store(true, Ordering::Relaxed);
    let speak_err = client
        .post(format!("{base}/api/audio/speak"))
        .json(&json!({"text": "hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(speak_err.status(), StatusCode::BAD_REQUEST);
    let speak_text = speak_err.text().await.unwrap();
    assert_redacted_audio(&speak_text);
    assert!(speak_text.contains("provider rejected key"));
    let transcribe_err = client
        .post(format!("{base}/api/audio/transcribe"))
        .json(&json!({"data_url": format!("data:audio/webm;base64,{audio_b64}")}))
        .send()
        .await
        .unwrap();
    assert_eq!(transcribe_err.status(), StatusCode::BAD_REQUEST);
    assert_redacted_audio(&transcribe_err.text().await.unwrap());
    runtime.live_fail.store(true, Ordering::Relaxed);
    let live_err = client
        .post(format!("{base}/api/audio/voice-live/session"))
        .json(&json!({"sdp": "v=0\r\n"}))
        .send()
        .await
        .unwrap();
    assert_eq!(live_err.status(), StatusCode::BAD_GATEWAY);
    assert_redacted_audio(&live_err.text().await.unwrap());
    let tts_err: Value = client
        .post(format!("{base}/api/audio/tts-lease"))
        .json(&json!({"lease": "desk:err"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tts_err["ok"], json!(true));
    assert_eq!(tts_err["action"], json!("error"));
    assert_redacted_audio(tts_err["error"].as_str().unwrap());
    let stt_err: Value = client
        .post(format!("{base}/api/audio/stt-lease"))
        .json(&json!({"lease": "mic:err"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stt_err["action"], json!("error"));
    assert_redacted_audio(stt_err["error"].as_str().unwrap());
}

// ---- Backup / transfer / checkpoint prune -------------------------------

type RestoreCapture = Arc<Mutex<Option<(PathBuf, PathBuf, bool, bool)>>>;

#[derive(Clone)]
struct FakeRestore {
    captured: RestoreCapture,
}

impl super::transfer_admin::TransferRestore for FakeRestore {
    fn restore(
        &self,
        profile_root: &Path,
        archive: &Path,
        keep_host: bool,
        messaging_off: bool,
    ) -> Result<Value, String> {
        *self.captured.lock().unwrap() = Some((
            profile_root.to_path_buf(),
            archive.to_path_buf(),
            keep_host,
            messaging_off,
        ));
        Ok(json!({"ok": true, "pid": 4242, "name": "import"}))
    }
}

#[tokio::test]
async fn dashboard_backup_transfer_restore_and_checkpoint_prune_routes() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: test-model\ncheckpoints:\n  retention_days: 7\n",
    )
    .unwrap();
    std::fs::write(root.join("sample.txt"), "hello backup world").unwrap();
    let outside = state_root.join("outside.zip");
    std::fs::write(&outside, b"PK\x05\x06not-really").unwrap();

    let dash = dashboard(None);
    let captured = Arc::new(Mutex::new(None));
    dash.set_transfer_restore(Arc::new(FakeRestore {
        captured: Arc::clone(&captured),
    }));
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();
    assert_eq!(
        anonymous
            .post(format!("{base}/api/ops/backup"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let backup = client
        .post(format!("{base}/api/ops/backup"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(backup.status(), StatusCode::OK);
    let backup: Value = backup.json().await.unwrap();
    assert_eq!(backup["ok"], json!(true));
    assert_eq!(backup["completed"], json!(true));
    let archive_path = PathBuf::from(backup["archive"].as_str().unwrap());
    assert!(archive_path.starts_with(root.join("backups")));
    assert!(archive_path.is_file());
    let archive_bytes = std::fs::read(&archive_path).unwrap();
    assert!(archive_bytes.starts_with(b"PK\x03\x04"));
    assert_eq!(backup["bytes"], json!(archive_bytes.len()));

    let download = client
        .get(format!(
            "{base}/api/ops/backup/download?archive={}",
            archive_path.display()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(
        download.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/zip"
    );
    let downloaded = download.bytes().await.unwrap();
    assert_eq!(downloaded.as_ref(), archive_bytes.as_slice());

    let first_chunk: Value = client
        .get(format!(
            "{base}/api/ops/backup/chunk?archive={}&offset=0&length=10",
            archive_path.display()
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(first_chunk["data"].as_str().unwrap())
            .unwrap(),
        &archive_bytes[..10]
    );
    assert_eq!(first_chunk["offset"], json!(0));
    assert_eq!(first_chunk["size"], json!(archive_bytes.len()));
    assert_eq!(first_chunk["done"], json!(false));
    let last_offset = archive_bytes.len() - 3;
    let last_chunk: Value = client
        .get(format!(
            "{base}/api/ops/backup/chunk?archive={}&offset={last_offset}&length=10",
            archive_path.display()
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(last_chunk["done"], json!(true));
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(last_chunk["data"].as_str().unwrap())
            .unwrap(),
        &archive_bytes[last_offset..]
    );
    assert_eq!(
        client
            .get(format!(
                "{base}/api/ops/backup/chunk?archive={}&offset=-1",
                archive_path.display()
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .get(format!(
                "{base}/api/ops/backup/chunk?archive={}&length=0",
                archive_path.display()
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .get(format!(
                "{base}/api/ops/backup/download?archive={}",
                outside.display()
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .get(format!(
                "{base}/api/ops/backup/download?archive={}",
                state_root.join("missing.zip").display()
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Transfer chunk upload: idempotent retries, gap and differing-byte refusals.
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let first = client
        .post(format!("{base}/api/ops/transfer/chunk"))
        .json(&json!({"offset": 0, "data": b64(&archive_bytes[..10])}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let upload_id = first["upload_id"].as_str().unwrap().to_owned();
    assert_eq!(upload_id.len(), 24);
    assert_eq!(first["received"], json!(10));
    let second: Value = client
        .post(format!("{base}/api/ops/transfer/chunk"))
        .json(&json!({
            "upload_id": upload_id,
            "offset": 10,
            "data": b64(&archive_bytes[10..])
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(second["received"], json!(archive_bytes.len()));
    let retry: Value = client
        .post(format!("{base}/api/ops/transfer/chunk"))
        .json(&json!({
            "upload_id": upload_id,
            "offset": 10,
            "data": b64(&archive_bytes[10..])
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(retry["received"], json!(archive_bytes.len()));
    let gap = client
        .post(format!("{base}/api/ops/transfer/chunk"))
        .json(&json!({
            "upload_id": upload_id,
            "offset": archive_bytes.len() + 5,
            "data": b64(b"x")
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(gap.status(), StatusCode::CONFLICT);
    let gap: Value = gap.json().await.unwrap();
    assert_eq!(gap["detail"]["code"], json!("offset_gap"));
    assert_eq!(gap["detail"]["received"], json!(archive_bytes.len()));
    let differing = client
        .post(format!("{base}/api/ops/transfer/chunk"))
        .json(&json!({
            "upload_id": upload_id,
            "offset": 10,
            "data": b64(&vec![b'Z'; archive_bytes.len() - 10])
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(differing.status(), StatusCode::CONFLICT);
    assert_eq!(
        client
            .post(format!("{base}/api/ops/transfer/chunk"))
            .json(&json!({"offset": 5, "data": b64(b"x")}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(format!("{base}/api/ops/transfer/chunk"))
            .json(&json!({"offset": 0, "data": "!!!"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    // Restore: size mismatch, invalid zip, then real seam.
    let mismatch = client
        .post(format!("{base}/api/ops/transfer/restore"))
        .json(&json!({"upload_id": upload_id, "size": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch.status(), StatusCode::CONFLICT);
    let restored = client
        .post(format!("{base}/api/ops/transfer/restore"))
        .json(&json!({"upload_id": upload_id, "size": archive_bytes.len()}))
        .send()
        .await
        .unwrap();
    assert_eq!(restored.status(), StatusCode::OK);
    let restored: Value = restored.json().await.unwrap();
    assert_eq!(restored["name"], json!("import"));
    assert_eq!(restored["keep_host"], json!(true));
    assert_eq!(restored["pid"], json!(4242));
    let captured = captured.lock().unwrap().clone().unwrap();
    assert_eq!(captured.0, root);
    assert!(captured.2);
    assert!(captured.3);

    let not_zip = b"this is not a zip archive at all";
    let bad = client
        .post(format!("{base}/api/ops/transfer/chunk"))
        .json(&json!({"offset": 0, "data": b64(not_zip)}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let bad_id = bad["upload_id"].as_str().unwrap().to_owned();
    let bad_restore = client
        .post(format!("{base}/api/ops/transfer/restore"))
        .json(&json!({"upload_id": bad_id, "size": not_zip.len()}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_restore.status(), StatusCode::BAD_REQUEST);
    assert!(
        !root
            .join(format!("backups/transfer-upload-{bad_id}.zip"))
            .exists()
    );

    // Stale uploads are pruned when a new one starts; live uploads stay.
    let stale = root
        .join("backups")
        .join(format!("transfer-upload-{}.zip", "a".repeat(24)));
    let live = root
        .join("backups")
        .join(format!("transfer-upload-{}.zip", "b".repeat(24)));
    std::fs::create_dir_all(root.join("backups")).unwrap();
    std::fs::write(&stale, b"partial").unwrap();
    std::fs::write(&live, b"in progress").unwrap();
    file_modified_old(&stale, Duration::from_secs(7200));
    let new_upload = client
        .post(format!("{base}/api/ops/transfer/chunk"))
        .json(&json!({"offset": 0, "data": b64(b"PK")}))
        .send()
        .await
        .unwrap();
    assert_eq!(new_upload.status(), StatusCode::OK);
    assert!(!stale.exists());
    assert!(live.exists());

    // Bounded checkpoint legacy-archive retention prune.
    std::fs::create_dir_all(root.join("checkpoints")).unwrap();
    let legacy_old = root.join("checkpoints/legacy-old.zip");
    let legacy_new = root.join("checkpoints/legacy-new.zip");
    std::fs::write(&legacy_old, b"old archive bytes").unwrap();
    std::fs::write(&legacy_new, b"new archive bytes").unwrap();
    file_modified_old(&legacy_old, Duration::from_secs(10 * 24 * 60 * 60));
    let prune = client
        .post(format!("{base}/api/ops/checkpoints/prune"))
        .send()
        .await
        .unwrap();
    assert_eq!(prune.status(), StatusCode::OK);
    let prune: Value = prune.json().await.unwrap();
    assert_eq!(prune["ok"], json!(true));
    assert_eq!(prune["name"], json!("checkpoints-prune"));
    assert!(!legacy_old.exists());
    assert!(legacy_new.exists());
    assert_eq!(prune["deleted"], json!(1));
    assert!(prune["bytes_freed"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn dashboard_transfer_restore_default_refuses_without_seam() {
    let (_dir, root) = test_root();
    std::fs::write(root.join("config.yaml"), "{}\n").unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let archive = client
        .post(format!("{base}/api/ops/backup"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let path = PathBuf::from(archive["archive"].as_str().unwrap());
    let bytes = std::fs::read(&path).unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let upload = client
        .post(format!("{base}/api/ops/transfer/chunk"))
        .json(&json!({"offset": 0, "data": encoded}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let restore = client
        .post(format!("{base}/api/ops/transfer/restore"))
        .json(&json!({"upload_id": upload["upload_id"], "size": bytes.len()}))
        .send()
        .await
        .unwrap();
    assert_eq!(restore.status(), StatusCode::NOT_IMPLEMENTED);
    let restore: Value = restore.json().await.unwrap();
    assert!(
        restore["detail"]
            .as_str()
            .unwrap()
            .contains("CLI import pipeline")
    );
}

// ---- Web Access ----------------------------------------------------------

struct FakeRestart {
    calls: Arc<Mutex<Vec<Option<String>>>>,
}

impl super::webhooks::GatewayRestartLauncher for FakeRestart {
    fn restart(&self, profile: Option<&str>) -> super::webhooks::GatewayRestartOutcome {
        self.calls.lock().unwrap().push(profile.map(str::to_owned));
        super::webhooks::GatewayRestartOutcome {
            started: true,
            pid: Some(4242),
            action: "gateway-restart".to_owned(),
            error: None,
            busy: false,
        }
    }
}

#[tokio::test]
async fn dashboard_webapp_access_status_plan_start_stop_restart() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(&state_root, "worker", "{}\n");
    std::fs::write(
        root.join("config.yaml"),
        "dashboard:\n  public_url: https://dash.example.test\nwebapp:\n  enabled: false\n  port: 9333\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".env"),
        "HERMES_DASHBOARD_PUBLIC_URL=https://dash.example.test\n",
    )
    .unwrap();
    std::fs::write(
        root.join("auth.json"),
        r#"{"version":1,"active_provider":"nous","providers":{"nous":{"access_token":"tok-123456","account_tier":"pro"}}}"#,
    )
    .unwrap();
    let dash = dashboard(None);
    let calls = Arc::new(Mutex::new(Vec::new()));
    dash.set_gateway_restart_launcher(Arc::new(FakeRestart {
        calls: Arc::clone(&calls),
    }));
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();
    assert_eq!(
        anonymous
            .get(format!("{base}/api/webapp-access/status"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Cookie-authenticated browser is refused even though its session is valid elsewhere.
    let login = no_redirect_client()
        .post(format!("{base}/auth/password-login"))
        .json(&json!({"provider": "session-token", "password": TOKEN}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let set_cookie = login
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let cookie = set_cookie.split(';').next().unwrap().to_owned();
    let browser = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let denied = browser
        .get(format!("{base}/api/webapp-access/status"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let status: Value = client
        .get(format!("{base}/api/webapp-access/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["enabled"], json!(false));
    assert_eq!(status["mode"], Value::Null);
    assert_eq!(status["port"], json!(9333));
    assert_eq!(status["public_url"], json!(""));
    assert_eq!(status["nous_signed_in"], json!(true));

    for (webapp_yaml, expected_mode, expected_public) in [
        (
            "  enabled: true\n  host: 0.0.0.0\n  port: 9333\n",
            "lan",
            "",
        ),
        (
            "  enabled: true\n  host: 192.168.1.50\n  port: 9333\n",
            "lan",
            "",
        ),
        (
            "  enabled: true\n  host: \"::1\"\n  port: 9333\n",
            "local",
            "",
        ),
        (
            "  enabled: true\n  host: 127.0.0.1\n  port: 9333\n  public_url: https://hermes.example.test\n",
            "public",
            "https://hermes.example.test",
        ),
        (
            "  enabled: true\n  host: 127.0.0.1\n  port: 9333\n  public_url: https://user:secret@hermes.example.test\n",
            "local",
            "",
        ),
    ] {
        std::fs::write(root.join("config.yaml"), format!("webapp:\n{webapp_yaml}")).unwrap();
        let status: Value = client
            .get(format!("{base}/api/webapp-access/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["mode"], json!(expected_mode), "{webapp_yaml}");
        assert_eq!(
            status["public_url"],
            json!(expected_public),
            "{webapp_yaml}"
        );
    }

    // Start without a Nous account writes nothing.
    let no_account = client
        .post(format!("{base}/api/webapp-access/start?profile=worker"))
        .json(&json!({"mode": "public", "public_url": "https://hermes.example.test"}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_account.status(), StatusCode::BAD_REQUEST);
    assert!(
        std::fs::read_to_string(worker.join("config.yaml"))
            .unwrap()
            .trim()
            == "{}"
    );

    std::fs::write(
        root.join("config.yaml"),
        "dashboard:\n  public_url: https://dash.example.test\nwebapp:\n  enabled: false\n  port: 9333\n",
    )
    .unwrap();
    for bad_url in [
        "http://hermes.example.test",
        "https://user:secret@hermes.example.test",
        "https://hermes.example.test:99999",
        "https://hermes.example.test/?next=x",
    ] {
        let response = client
            .post(format!("{base}/api/webapp-access/start"))
            .json(&json!({"mode": "public", "public_url": bad_url}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad_url}");
    }
    assert!(
        std::fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("enabled: false")
    );
    assert!(calls.lock().unwrap().is_empty());

    let started = client
        .post(format!("{base}/api/webapp-access/start"))
        .json(&json!({"mode": "public", "public_url": "  https://hermes.example.test/ "}))
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), StatusCode::OK);
    let started: Value = started.json().await.unwrap();
    assert_eq!(started["enabled"], json!(true));
    assert_eq!(started["mode"], json!("public"));
    assert_eq!(started["public_url"], json!("https://hermes.example.test"));
    assert_eq!(started["port"], json!(9333));
    assert_eq!(started["restart_started"], json!(true));
    assert_eq!(started["restart_pid"], json!(4242));
    assert_eq!(started["needs_restart"], json!(false));
    let config_text = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config_text.contains("enabled: true"), "{config_text}");
    assert!(config_text.contains("host: 127.0.0.1"), "{config_text}");
    assert!(
        config_text.contains("public_url: https://hermes.example.test"),
        "{config_text}"
    );
    assert!(
        config_text.contains("public_url: https://dash.example.test"),
        "{config_text}"
    );
    assert!(
        std::fs::read_to_string(root.join(".env"))
            .unwrap()
            .contains("HERMES_DASHBOARD_PUBLIC_URL=https://dash.example.test")
    );
    assert_eq!(
        *calls.lock().unwrap().last().unwrap(),
        Some("tester".to_owned())
    );

    let stopped = client
        .post(format!("{base}/api/webapp-access/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(stopped.status(), StatusCode::OK);
    let stopped: Value = stopped.json().await.unwrap();
    assert_eq!(stopped["enabled"], json!(false));
    assert!(
        std::fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("enabled: false")
    );
    std::fs::write(
        root.join("config.yaml"),
        "dashboard:\n  public_url: https://dash.example.test\nwebapp:\n  enabled: false\n  host: 192.168.1.50\n  port: 9333\n",
    )
    .unwrap();
    let lan = client
        .post(format!("{base}/api/webapp-access/start"))
        .json(&json!({"mode": "lan"}))
        .send()
        .await
        .unwrap();
    assert_eq!(lan.status(), StatusCode::OK);
    let lan: Value = lan.json().await.unwrap();
    assert_eq!(lan["mode"], json!("lan"));
    let config_text = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config_text.contains("host: 192.168.1.50"), "{config_text}");
    assert!(!config_text.contains("public_url: https://hermes.example.test"));
    let restarted = client
        .post(format!("{base}/api/webapp-access/restart"))
        .send()
        .await
        .unwrap();
    assert_eq!(restarted.status(), StatusCode::OK);
    let restarted: Value = restarted.json().await.unwrap();
    assert_eq!(restarted["restart_started"], json!(true));
    assert_eq!(calls.lock().unwrap().len(), 4);
    assert_eq!(
        client
            .post(format!("{base}/api/webapp-access/start"))
            .json(&json!({"mode": "bogus"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
}
