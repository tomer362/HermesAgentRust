#![forbid(unsafe_code)]

//! Cross-process OAuth flow lease tests: exclusive active flows across registry instances,
//! file-store stale/corrupt reclaim, release on cancel/completion, and lease inspection.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hermes_tools::mcp::{
    FileOAuthFlowLeaseStore, FlowLeaseError, MemoryOAuthFlowLeaseStore, MemoryOAuthFlowStore,
    OAuthConfig, OAuthFlowLeaseStore, OAuthFlowRegistry, validate_client_redirect_uri,
};
use serde_json::json;

fn offline_oauth() -> OAuthConfig {
    OAuthConfig {
        client_id: Some("lease-client".to_owned()),
        authorization_endpoint: Some("https://idp.example.test/authorize".to_owned()),
        token_endpoint: Some("https://idp.example.test/token".to_owned()),
        ..Default::default()
    }
}

async fn wait_for_status(
    registry: &OAuthFlowRegistry,
    home: &Path,
    name: &str,
    session_id: &str,
    wanted: &str,
) -> serde_json::Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let poll = registry.poll_flow(home, name, session_id);
        let status = poll["status"].as_str().unwrap_or("");
        if status == wanted {
            return poll;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {wanted}, last poll: {poll}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn cross_registry_flow_leases_block_duplicates_and_release_on_cancel_and_completion() {
    let home = tempfile::tempdir().unwrap();
    let flow_store = Arc::new(MemoryOAuthFlowStore::new());
    let lease_store = Arc::new(MemoryOAuthFlowLeaseStore::new());
    let registry_a = OAuthFlowRegistry::with_limits_store_and_leases(
        900.0,
        12,
        flow_store.clone(),
        lease_store.clone(),
    );
    let registry_b =
        OAuthFlowRegistry::with_limits_store_and_leases(900.0, 12, flow_store, lease_store.clone());
    let oauth = offline_oauth();
    let redirect = validate_client_redirect_uri("http://127.0.0.1:43310/callback").unwrap();

    let started = registry_a
        .start_flow(
            home.path(),
            "remote",
            "https://mcp.example.test/mcp",
            &oauth,
            Some(&redirect),
        )
        .await
        .unwrap();
    let lease = registry_a
        .active_flow_lease(home.path(), "remote")
        .expect("active lease");
    assert_eq!(lease.server_name, "remote");
    assert!(lease.owner.starts_with(&std::process::id().to_string()));
    assert!(lease_store.record(home.path(), "remote").is_some());

    // A second registry instance over the same profile/server sees the shared lease and fails.
    let duplicate = registry_b
        .start_flow(
            home.path(),
            "remote",
            "https://mcp.example.test/mcp",
            &oauth,
            Some(&redirect),
        )
        .await
        .unwrap_err();
    assert!(duplicate.contains("already in progress"), "{duplicate}");
    // Another server on the same profile is independent.
    let other = registry_b
        .start_flow(
            home.path(),
            "other",
            "https://mcp.example.test/mcp",
            &oauth,
            Some(&redirect),
        )
        .await
        .unwrap();
    assert_eq!(
        registry_b.cancel_flow(home.path(), "other", &other.session_id)["ok"],
        json!(true)
    );
    assert!(lease_store.record(home.path(), "other").is_none());

    // Cancelling in the owning registry frees the lease immediately for other registries.
    let cancelled = registry_a.cancel_flow(home.path(), "remote", &started.session_id);
    assert_eq!(cancelled["ok"], json!(true));
    assert!(
        registry_a
            .active_flow_lease(home.path(), "remote")
            .is_none()
    );
    assert!(lease_store.record(home.path(), "remote").is_none());

    // Restart, then complete with an invalid state callback: the task fails and still releases.
    let restarted = registry_b
        .start_flow(
            home.path(),
            "remote",
            "https://mcp.example.test/mcp",
            &oauth,
            Some(&redirect),
        )
        .await
        .unwrap();
    let delivery = registry_b.deliver_callback_flow(
        home.path(),
        "remote",
        &restarted.session_id,
        Some("code"),
        Some("wrong-state"),
        None,
        None,
    );
    assert_eq!(delivery["ok"], json!(true));
    let errored = wait_for_status(
        &registry_b,
        home.path(),
        "remote",
        &restarted.session_id,
        "error",
    )
    .await;
    assert!(
        errored["error_message"]
            .as_str()
            .is_some_and(|message| message.contains("state mismatch")),
        "{errored}"
    );
    // Give the task's release call a bounded moment (it runs right after persist).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while lease_store.record(home.path(), "remote").is_some() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "lease was not released after flow completion"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let fresh = registry_a
        .start_flow(
            home.path(),
            "remote",
            "https://mcp.example.test/mcp",
            &oauth,
            Some(&redirect),
        )
        .await
        .unwrap();
    assert_eq!(
        registry_a.cancel_flow(home.path(), "remote", &fresh.session_id)["ok"],
        json!(true)
    );
}

#[tokio::test]
async fn file_leases_block_other_registries_reclaim_corrupt_or_expired_and_stay_private() {
    let home = tempfile::tempdir().unwrap();
    let flow_store = Arc::new(MemoryOAuthFlowStore::new());
    let leases = Arc::new(FileOAuthFlowLeaseStore::new());
    let registry = OAuthFlowRegistry::with_limits_store_and_leases(
        900.0,
        12,
        flow_store.clone(),
        leases.clone(),
    );
    let oauth = offline_oauth();
    let redirect = validate_client_redirect_uri("http://127.0.0.1:43311/callback").unwrap();
    let lease_path = FileOAuthFlowLeaseStore::path(home.path(), "filed");

    // A live lease written by another process blocks flow start.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    leases
        .acquire(home.path(), "filed", "other-process", now, 600.0)
        .unwrap();
    assert!(lease_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&lease_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let blocked = registry
        .start_flow(
            home.path(),
            "filed",
            "https://mcp.example.test/mcp",
            &oauth,
            Some(&redirect),
        )
        .await
        .unwrap_err();
    assert!(blocked.contains("already in progress"), "{blocked}");
    // Releasing under the wrong owner keeps the lease.
    leases
        .release(home.path(), "filed", "someone-else")
        .unwrap();
    assert!(lease_path.is_file());
    leases
        .release(home.path(), "filed", "other-process")
        .unwrap();
    assert!(!lease_path.is_file());
    assert!(leases.load(home.path(), "filed").unwrap().is_none());

    // Corrupt lease text is treated as stale and reclaimed by registry start.
    std::fs::write(&lease_path, b"not-a-lease").unwrap();
    let started = registry
        .start_flow(
            home.path(),
            "filed",
            "https://mcp.example.test/mcp",
            &oauth,
            Some(&redirect),
        )
        .await
        .unwrap();
    assert!(registry.active_flow_lease(home.path(), "filed").is_some());
    assert_eq!(
        registry.cancel_flow(home.path(), "filed", &started.session_id)["ok"],
        json!(true)
    );
    assert!(!lease_path.is_file());

    // Expired lease text is also reclaimed.
    std::fs::write(
        &lease_path,
        serde_json::to_vec(&json!({
            "owner": "stale",
            "server_name": "filed",
            "pid": 1,
            "created_at": 1.0,
            "expires_at": 2.0
        }))
        .unwrap(),
    )
    .unwrap();
    let restarted = registry
        .start_flow(
            home.path(),
            "filed",
            "https://mcp.example.test/mcp",
            &oauth,
            Some(&redirect),
        )
        .await
        .unwrap();
    assert_eq!(
        registry.cancel_flow(home.path(), "filed", &restarted.session_id)["ok"],
        json!(true)
    );
    assert!(matches!(
        leases.acquire(home.path(), "filed", "x", now, 0.0),
        Err(FlowLeaseError::Storage(_))
    ));

    // Lease GC sweep removes expired and corrupt lease files while keeping active ones.
    let sweep_dir = FileOAuthFlowLeaseStore::dir(home.path());
    std::fs::create_dir_all(&sweep_dir).unwrap();
    let expired_path = FileOAuthFlowLeaseStore::path(home.path(), "expired");
    std::fs::write(
        &expired_path,
        serde_json::to_vec(&json!({
            "owner": "old",
            "server_name": "expired",
            "pid": 1,
            "created_at": 1.0,
            "expires_at": 2.0
        }))
        .unwrap(),
    )
    .unwrap();
    let corrupt_path = FileOAuthFlowLeaseStore::path(home.path(), "corrupt");
    std::fs::write(&corrupt_path, b"not-json").unwrap();
    let active_now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    leases
        .acquire(home.path(), "active", "live", active_now, 600.0)
        .unwrap();
    assert_eq!(leases.sweep(home.path(), active_now).unwrap(), 2);
    assert!(!expired_path.exists());
    assert!(!corrupt_path.exists());
    assert!(FileOAuthFlowLeaseStore::path(home.path(), "active").exists());
    leases.release(home.path(), "active", "live").unwrap();
}
