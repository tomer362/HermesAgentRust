//! Dashboard session-delete routes end onboarding runs and close/restore the install flag.

use std::sync::Arc;

use axum::http::{StatusCode, header};
use serde_json::{Value, json};

use super::tests::{ScriptedRunner, TOKEN, dashboard, spawn_gateway, test_root, test_state};

fn client() -> reqwest::Client {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        axum::http::HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
    );
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()
        .unwrap()
}

async fn body(response: reqwest::Response) -> (StatusCode, Value) {
    let status = response.status();
    let value = response.json::<Value>().await.unwrap_or_else(|_| json!({}));
    (status, value)
}

fn facts() -> hermes_tools::setup_beat::Facts {
    hermes_tools::setup_beat::Facts {
        os: "macos".to_owned(),
        arch: "arm64".to_owned(),
        machine_kind: "Mac".to_owned(),
        ..Default::default()
    }
}

async fn create_session(client: &reqwest::Client, base: &str, id: &str) {
    let (status, created) = body(
        client
            .post(format!("{base}/api/sessions"))
            .json(&json!({"id": id, "source": "desktop", "title": id}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert!(status.is_success(), "{created}");
}

#[tokio::test]
async fn dashboard_delete_routes_end_onboarding_runs_and_restore_refused_flag() {
    let (_dir, root) = test_root();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = client();
    create_session(&client, &base, "onb-single").await;
    create_session(&client, &base, "onb-busy").await;
    create_session(&client, &base, "onb-bulk").await;
    create_session(&client, &base, "onb-empty").await;

    hermes_tools::setup_beat::start_onboarding(&root, "onb-single", facts()).unwrap();
    let (status, deleted) = body(
        client
            .delete(format!("{base}/api/sessions/onb-single"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["deleted"], true);
    assert!(hermes_tools::setup_beat::active_record(&root).is_none());
    let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config.contains("run: false"), "{config}");
    assert!(config.contains("profile_build_offered: true"), "{config}");

    // A refused delete (active lease) restores the install flag and keeps the run active.
    hermes_tools::setup_beat::start_onboarding(&root, "onb-busy", facts()).unwrap();
    assert!(
        std::fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("run: true")
    );
    let lease = hermes_sqlite::acquire_session_lease(&root, "onb-busy").unwrap();
    let (status, refused) = body(
        client
            .delete(format!("{base}/api/sessions/onb-busy"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(
        std::fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("run: true")
    );
    assert_eq!(
        hermes_tools::setup_beat::active_record(&root)
            .map(|(id, _)| id)
            .as_deref(),
        Some("onb-busy")
    );
    drop(lease);
    let (status, _) = body(
        client
            .delete(format!("{base}/api/sessions/onb-busy"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(hermes_tools::setup_beat::active_record(&root).is_none());

    // Bulk delete wraps the same delete hook.
    hermes_tools::setup_beat::start_onboarding(&root, "onb-bulk", facts()).unwrap();
    let (status, bulk) = body(
        client
            .post(format!("{base}/api/sessions/bulk-delete"))
            .json(&json!({"ids": ["onb-bulk"]}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bulk}");
    assert_eq!(bulk["deleted"], 1);
    assert!(hermes_tools::setup_beat::active_record(&root).is_none());
    let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config.contains("run: false"), "{config}");

    // Empty-session sweep completes legacy run records for swept ids.
    let legacy_record =
        hermes_tools::setup_beat::OnboardingRecord::new(facts(), 1_000.0, "run-empty".to_owned());
    std::fs::create_dir_all(root.join("onboarding")).unwrap();
    std::fs::write(
        root.join("onboarding/session-onb-empty.json"),
        serde_json::to_string(&legacy_record).unwrap(),
    )
    .unwrap();
    let (status, patched) = body(
        client
            .patch(format!("{base}/api/sessions/onb-empty"))
            .json(&json!({"end_reason": "complete"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    let (status, swept) = body(
        client
            .delete(format!("{base}/api/sessions/empty"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{swept}");
    assert_eq!(swept["deleted"], 1);
    assert!(hermes_tools::setup_beat::active_record(&root).is_none());
    assert!(
        !root.join("onboarding/session-onb-empty.json").exists(),
        "swept legacy run record is retired"
    );
}
