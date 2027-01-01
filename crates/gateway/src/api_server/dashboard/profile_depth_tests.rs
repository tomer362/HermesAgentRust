//! Depth-slice tests for dashboard profile lifecycle seams: wrapper alias updates on
//! create/rename/import/delete, injectable hub-skill installs, and `profiles_run_elsewhere`
//! refusals on profile-work routes.

use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use serde_json::{Value, json};

use super::profiles_admin::{
    ProfileAliasManager, ProfileAliasOutcome, ProfileHubSkillInstaller, ProfileHubSkillOutcome,
};
use super::tests::{ScriptedRunner, TOKEN, dashboard, spawn_gateway, test_root, test_state};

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

#[derive(Default)]
struct RecordingAliasManager {
    calls: Mutex<Vec<String>>,
}

impl RecordingAliasManager {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl ProfileAliasManager for RecordingAliasManager {
    fn create_for(&self, profile_name: &str) -> ProfileAliasOutcome {
        self.calls
            .lock()
            .unwrap()
            .push(format!("create:{profile_name}"));
        ProfileAliasOutcome::Created
    }

    fn remove_for(&self, profile_name: &str) -> bool {
        self.calls
            .lock()
            .unwrap()
            .push(format!("remove:{profile_name}"));
        true
    }
}

struct RecordingHubInstaller {
    calls: Mutex<Vec<(String, String)>>,
}

impl RecordingHubInstaller {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap().clone()
    }
}

impl ProfileHubSkillInstaller for RecordingHubInstaller {
    fn install(&self, profile_name: &str, identifier: &str) -> ProfileHubSkillOutcome {
        self.calls
            .lock()
            .unwrap()
            .push((profile_name.to_owned(), identifier.to_owned()));
        if identifier.starts_with("broken/") {
            ProfileHubSkillOutcome::Failed("boom".to_owned())
        } else {
            ProfileHubSkillOutcome::Started(Some(777))
        }
    }
}

#[tokio::test]
async fn dashboard_profile_lifecycle_updates_wrapper_aliases_via_seam() {
    let (dir, root) = test_root();
    std::fs::write(root.join("config.yaml"), "model:\n  default: tester\n").unwrap();
    let dash = dashboard(None);
    let aliases = Arc::new(RecordingAliasManager::default());
    dash.set_profile_alias_manager(aliases.clone());
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // A simulated create touches neither disk nor aliases.
    let preview = client
        .post(format!("{base}/api/profiles"))
        .json(&json!({"name": "preview", "dry_run": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(preview.status(), StatusCode::OK);
    assert!(aliases.calls().is_empty());

    let created = client
        .post(format!("{base}/api/profiles"))
        .json(&json!({"name": "alpha"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    assert_eq!(aliases.calls(), vec!["create:alpha"]);

    let renamed = client
        .patch(format!("{base}/api/profiles/alpha"))
        .json(&json!({"new_name": "beta"}))
        .send()
        .await
        .unwrap();
    assert_eq!(renamed.status(), StatusCode::OK);
    assert_eq!(
        aliases.calls(),
        vec!["create:alpha", "remove:alpha", "create:beta"]
    );

    let archive = dir.path().join("beta.tar.gz");
    let exported = client
        .post(format!("{base}/api/profiles/beta/export"))
        .json(&json!({"output": archive.display().to_string()}))
        .send()
        .await
        .unwrap();
    assert_eq!(exported.status(), StatusCode::OK);
    let imported = client
        .post(format!("{base}/api/profiles/import"))
        .json(&json!({"archive": archive.display().to_string(), "name": "gamma"}))
        .send()
        .await
        .unwrap();
    assert_eq!(imported.status(), StatusCode::OK);
    assert_eq!(
        aliases.calls(),
        vec![
            "create:alpha",
            "remove:alpha",
            "create:beta",
            "create:gamma"
        ]
    );

    let dry_delete = client
        .delete(format!("{base}/api/profiles/beta?dry_run=1"))
        .send()
        .await
        .unwrap();
    assert_eq!(dry_delete.status(), StatusCode::OK);
    assert_eq!(
        aliases.calls().len(),
        4,
        "dry-run delete leaves aliases alone"
    );

    let deleted = client
        .delete(format!("{base}/api/profiles/beta"))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let deleted_gamma = client
        .delete(format!("{base}/api/profiles/gamma"))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted_gamma.status(), StatusCode::OK);
    assert_eq!(
        aliases.calls(),
        vec![
            "create:alpha",
            "remove:alpha",
            "create:beta",
            "create:gamma",
            "remove:beta",
            "remove:gamma"
        ]
    );
}

#[tokio::test]
async fn dashboard_profile_create_spawns_hub_skills_through_injected_installer() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    std::fs::write(root.join("config.yaml"), "model:\n  default: tester\n").unwrap();
    let dash = dashboard(None);
    let installer = Arc::new(RecordingHubInstaller::new());
    dash.set_profile_hub_skill_installer(installer.clone());
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let created = client
        .post(format!("{base}/api/profiles"))
        .json(&json!({
            "name": "hubby",
            "hub_skills": ["demo/skill", "broken/skill"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let body: Value = created.json().await.unwrap();
    assert_eq!(
        body["hub_installs"],
        json!([
            {"identifier": "demo/skill", "pid": 777},
            {"identifier": "broken/skill", "pid": null}
        ])
    );
    assert!(
        body["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning.as_str().is_some_and(|text| text.contains(
                "Spawning hub-skill install broken/skill for new profile hubby failed: boom"
            ))),
        "{body}"
    );
    assert_eq!(
        installer.calls(),
        vec![
            ("hubby".to_owned(), "demo/skill".to_owned()),
            ("hubby".to_owned(), "broken/skill".to_owned())
        ]
    );
    assert!(state_root.join("profiles/hubby/config.yaml").is_file());
}

#[tokio::test]
async fn dashboard_refuses_profiles_run_elsewhere_on_cron_and_migration_routes() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    std::fs::write(root.join("config.yaml"), "model:\n  default: tester\n").unwrap();
    let marked_dir = state_root.join("profiles/marked");
    std::fs::create_dir_all(&marked_dir).unwrap();
    std::fs::write(
        marked_dir.join("config.yaml"),
        "model:\n  default: marked\n",
    )
    .unwrap();
    hermes_config::profiles_run_elsewhere::mark_profile_run_elsewhere(
        &state_root,
        "marked",
        "sandbox-plugin",
    )
    .unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // Cron routes resolve profiles through the upstream `_cron_profile_home` gate: 409 detail.
    let cron = client
        .get(format!("{base}/api/cron/jobs?profile=marked"))
        .send()
        .await
        .unwrap();
    assert_eq!(cron.status(), StatusCode::CONFLICT);
    let body: Value = cron.json().await.unwrap();
    let detail = body["detail"].as_str().unwrap();
    assert!(detail.contains("runs elsewhere"), "{detail}");
    assert!(detail.contains("'sandbox-plugin'"), "{detail}");

    // Backend migration resolves the target, then its unfinished/blocked preflight returns the
    // upstream structured 409 (ok:false, error:blocked, blockers).
    let restore = client
        .post(format!(
            "{base}/api/gateway/migrate/backends/restore?profile=marked"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(restore.status(), StatusCode::CONFLICT);
    let body: Value = restore.json().await.unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"], "blocked");
    assert_eq!(body["message"], "Nothing was started.");
    let blocker = body["blockers"][0].as_str().unwrap();
    assert!(blocker.contains("runs elsewhere"), "{blocker}");
    assert!(blocker.ends_with("Nothing changed."), "{blocker}");

    // Marking the dashboard's own profile gates an omitted-profile cron work request too.
    hermes_config::profiles_run_elsewhere::mark_profile_run_elsewhere(
        &state_root,
        "tester",
        "sandbox-plugin",
    )
    .unwrap();
    let own_cron = client
        .get(format!("{base}/api/cron/delivery-targets"))
        .send()
        .await
        .unwrap();
    assert_eq!(own_cron.status(), StatusCode::CONFLICT);
    let body: Value = own_cron.json().await.unwrap();
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("'tester'") && detail.contains("runs elsewhere")),
        "{body}"
    );
}
