#![forbid(unsafe_code)]

//! Supervisor snapshot push registry + per-profile ownership/adoption ledger integration:
//! deterministic mpsc-backed push events for connect, list_changed refresh, removal, and
//! ownership ledger owner/adoption/eviction behavior.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hermes_tools::mcp::{
    McpSupervisor, OwnershipError, ServerConfig, SnapshotChange, SnapshotEvent, SnapshotHub,
    SupervisorState,
};
use serde_json::json;

fn python() -> Option<String> {
    ["python3", "python"].into_iter().find_map(|name| {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
            .map(|path| path.display().to_string())
    })
}

fn fake_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake_mcp_server.py")
}

fn config_for(python: &str, home: &Path, mode: &str) -> ServerConfig {
    let mut config = ServerConfig::for_command(python);
    config.args = vec![fake_script().display().to_string()];
    config
        .env
        .insert("FAKE_MCP_MODE".to_owned(), mode.to_owned());
    config.hermes_home = Some(home.to_path_buf());
    config.connect_timeout = Duration::from_secs(5);
    config.tool_timeout = Duration::from_secs(5);
    config.lifecycle.max_initial_connect_retries = 0;
    config
}

async fn next_change(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<SnapshotEvent>,
    wanted: SnapshotChange,
) -> SnapshotEvent {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for {wanted:?}");
        let event = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for snapshot event")
            .expect("snapshot subscription closed");
        if event.change == wanted {
            return event;
        }
    }
}

#[tokio::test]
async fn snapshot_hub_pushes_connect_list_changed_refresh_and_removal() {
    let Some(python) = python() else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let hub = Arc::new(SnapshotHub::new());
    let supervisor = McpSupervisor::with_hub(hub.clone());
    supervisor.set_owner_profile(Some(home.path().to_path_buf()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SnapshotEvent>();
    let subscription = supervisor.subscribe_snapshots(Arc::new(move |event| {
        let _ = tx.send(event.clone());
    }));
    assert_eq!(hub.subscriber_count(), 1);

    supervisor.add_server("dynamic", config_for(&python, home.path(), "dynamic"));
    let server = supervisor.connect("dynamic").await.unwrap();
    let connected = next_change(&mut rx, SnapshotChange::Connected).await;
    assert_eq!(
        connected
            .profile
            .as_deref()
            .and_then(|path| path.canonicalize().ok()),
        Some(home.path().canonicalize().unwrap())
    );
    assert_eq!(connected.snapshot.name, "dynamic");
    assert_eq!(connected.snapshot.state, SupervisorState::Connected);
    assert_eq!(connected.server_name, "dynamic");
    assert_eq!(
        hub.latest(Some(home.path()), "dynamic").unwrap().change,
        SnapshotChange::Connected
    );

    // list_changed watcher refreshes and pushes Updated without polling.
    supervisor
        .call_tool("dynamic", "trigger", json!({}))
        .await
        .unwrap();
    let refreshed = next_change(&mut rx, SnapshotChange::Updated).await;
    assert!(refreshed.snapshot.generation >= 2, "{refreshed:?}");
    assert!(
        refreshed
            .snapshot
            .tools
            .iter()
            .any(|tool| tool.name == "dynamic_tool"),
        "{refreshed:?}"
    );

    // Explicit refresh_resources/prompts also publish events (empty discovery still updates).
    server.refresh_tools().await;
    let explicit = next_change(&mut rx, SnapshotChange::Updated).await;
    assert!(explicit.snapshot.generation >= 3, "{explicit:?}");

    // Ownership ledger records the owner (stdio identity is not adoptable).
    let adopter = tempfile::tempdir().unwrap();
    let ownership = supervisor.ownership_ledger();
    let owner = ownership.owner_of(home.path(), "dynamic").unwrap();
    assert_eq!(owner.identity, None);
    assert_eq!(
        supervisor
            .adopt_connection(adopter.path(), "dynamic", "any")
            .unwrap_err(),
        OwnershipError::NotAdoptable
    );
    // Manual HTTP-style identity supports adoption and identity-change eviction.
    ownership.register_owner(home.path(), "http", Some("digest-a".to_owned()));
    assert_eq!(
        supervisor
            .adopt_connection(adopter.path(), "http", "digest-a")
            .unwrap()
            .adopted_by
            .len(),
        1
    );
    let changed = ownership.register_owner(home.path(), "http", Some("digest-b".to_owned()));
    assert_eq!(
        changed.evicted,
        vec![adopter.path().canonicalize().unwrap()]
    );

    // Removing the server cascades a Removed event and clears its ownership record.
    assert!(supervisor.remove_server("dynamic").await);
    let removed = next_change(&mut rx, SnapshotChange::Removed).await;
    assert_eq!(removed.change, SnapshotChange::Removed);
    assert_eq!(removed.snapshot.name, "dynamic");
    assert!(ownership.owner_of(home.path(), "dynamic").is_none());
    drop(subscription);
    assert_eq!(hub.subscriber_count(), 0);
    supervisor.shutdown_all().await;
}
