#![forbid(unsafe_code)]

//! Supervisor hardening: per-server connect retry cooldown (restart-storm isolation),
//! reconnect-all/snapshot/remove seams, and the parked self-probe config-disable gate.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hermes_tools::mcp::{
    MaintenanceAction, McpSupervisor, ServerConfig, SupervisorPolicy, SupervisorState,
    SupervisorTimers,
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

fn config_for(python: &str, script: &Path, home: &Path) -> ServerConfig {
    let mut config = ServerConfig::for_command(python);
    config.args = vec![script.display().to_string()];
    config.hermes_home = Some(home.to_path_buf());
    config.connect_timeout = Duration::from_secs(5);
    config.tool_timeout = Duration::from_secs(5);
    config.lifecycle.max_initial_connect_retries = 0;
    config.lifecycle.reconnect_backoff_base = Duration::from_millis(1);
    config.lifecycle.reconnect_backoff_max = Duration::from_millis(2);
    config
}

#[derive(Default)]
struct FakeTimers {
    now_ms: AtomicU64,
}

impl FakeTimers {
    fn set(&self, duration: Duration) {
        self.now_ms
            .store(duration.as_millis() as u64, Ordering::SeqCst);
    }
}

impl SupervisorTimers for FakeTimers {
    fn now(&self) -> Duration {
        Duration::from_millis(self.now_ms.load(Ordering::SeqCst))
    }

    fn sleep(
        &self,
        _duration: Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn connect_retry_cooldown_isolates_failed_spawns_and_resets_on_success() {
    let Some(python) = python() else { return };
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("flaky.py");
    let log = home.path().join("attempts.log");
    std::fs::write(
        &script,
        "import os, sys\nopen(os.environ['FAIL_LOG'], 'a').write('attempt\\n')\nsys.exit(1)\n",
    )
    .unwrap();
    let mut config = config_for(&python, &script, home.path());
    config
        .env
        .insert("FAIL_LOG".to_owned(), log.display().to_string());
    let timers = Arc::new(FakeTimers::default());
    let supervisor = McpSupervisor::with_timers(timers.clone());
    supervisor.set_policy(SupervisorPolicy {
        connect_retry_base: Duration::from_secs(30),
        connect_retry_max: Duration::from_secs(600),
        ..Default::default()
    });
    supervisor.add_server("flaky", config.clone());
    let attempts = || {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .count()
    };

    let first = supervisor.connect("flaky").await.unwrap_err();
    assert!(!first.is_empty());
    assert_eq!(supervisor.connect_failures("flaky"), 1);
    assert_eq!(attempts(), 1);
    let remaining = supervisor
        .connect_cooldown_remaining("flaky")
        .expect("cooldown armed");
    assert!(
        remaining > Duration::from_secs(29) && remaining <= Duration::from_secs(30),
        "{remaining:?}"
    );

    // Within the cooldown neither connect nor connect_all spawns again.
    let blocked = supervisor.connect("flaky").await.unwrap_err();
    assert!(blocked.contains("cooldown"), "{blocked}");
    let batched = supervisor.connect_all(2).await;
    assert_eq!(batched.len(), 1);
    assert!(
        batched[0].1.as_ref().unwrap_err().contains("cooldown"),
        "{batched:?}"
    );
    assert_eq!(attempts(), 1);

    // Past the cooldown the next failure doubles the wait (30s -> 60s).
    timers.set(Duration::from_secs(31));
    assert!(supervisor.connect_cooldown_remaining("flaky").is_none());
    let second = supervisor.connect("flaky").await.unwrap_err();
    assert!(!second.is_empty());
    assert_eq!(supervisor.connect_failures("flaky"), 2);
    assert_eq!(attempts(), 2);
    let remaining = supervisor
        .connect_cooldown_remaining("flaky")
        .expect("doubled cooldown");
    assert!(
        remaining > Duration::from_secs(59) && remaining <= Duration::from_secs(60),
        "{remaining:?}"
    );

    // Explicit reset + a now-working server connects and clears failure state.
    supervisor.reset_connect_cooldown("flaky");
    assert!(supervisor.connect_cooldown_remaining("flaky").is_none());
    std::fs::copy(fake_script(), &script).unwrap();
    let server = supervisor.connect("flaky").await.unwrap();
    assert!(server.is_connected());
    assert_eq!(supervisor.connect_failures("flaky"), 0);
    assert!(supervisor.connect_cooldown_remaining("flaky").is_none());

    // Snapshot registry, reconnect_all and remove_server.
    let mut second_config = config.clone();
    second_config.env.clear();
    second_config.args = vec![fake_script().display().to_string()];
    supervisor.add_server("second", second_config);
    supervisor.connect("second").await.unwrap();
    let snapshots = supervisor.snapshots();
    assert_eq!(snapshots.len(), 2);
    assert!(snapshots.keys().any(|name| name == "flaky"));
    assert!(snapshots.keys().any(|name| name == "second"));

    let reconnected = supervisor.reconnect_all(1).await;
    assert_eq!(reconnected.len(), 2);
    assert!(
        reconnected.iter().all(|(_, result)| result.is_ok()),
        "{reconnected:?}"
    );
    assert!(supervisor.server("flaky").unwrap().generation() >= 2);
    assert!(supervisor.server("second").unwrap().generation() >= 2);

    assert!(supervisor.remove_server("flaky").await);
    assert!(supervisor.server("flaky").is_none());
    assert!(!supervisor.snapshots().contains_key("flaky"));
    assert!(!supervisor.remove_server("missing").await);
    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn parked_self_probe_is_gated_when_config_disables_the_server() {
    let Some(python) = python() else { return };
    let home = tempfile::tempdir().unwrap();
    let script_copy = home.path().join("fake_mcp_server.py");
    std::fs::copy(fake_script(), &script_copy).unwrap();
    let config_path = home.path().join("config.yaml");
    let write_config = |enabled: bool| {
        let body = format!(
            "mcp_servers:\n  parked:\n    command: {}\n    args: [{}]\n    env:\n      FAKE_MCP_DELETE_ON_CRASH: {}\n    enabled: {enabled}\n",
            json!(python),
            json!(script_copy.display().to_string()),
            json!(script_copy.display().to_string())
        );
        std::fs::write(&config_path, body).unwrap();
    };
    write_config(true);
    let mut config = config_for(&python, &script_copy, home.path());
    config.env.insert(
        "FAKE_MCP_DELETE_ON_CRASH".to_owned(),
        script_copy.display().to_string(),
    );
    config.lifecycle.max_reconnect_retries = 0;
    config.lifecycle.parked_retry_interval = Duration::from_secs(2);
    let timers = Arc::new(FakeTimers::default());
    let supervisor = McpSupervisor::with_timers(timers.clone());
    supervisor.add_server("parked", config);
    supervisor.connect("parked").await.unwrap();
    let server = supervisor.server("parked").unwrap();
    assert!(
        supervisor
            .call_tool("parked", "crash", json!({}))
            .await
            .is_err()
    );
    assert_eq!(server.snapshot().state, SupervisorState::Parked);

    // Disabled in config: the due self-probe is skipped without attempting a reconnect.
    write_config(false);
    timers.set(Duration::from_secs(10));
    let action = server.run_maintenance(timers.now()).await;
    assert_eq!(action, MaintenanceAction::ConfigDisabled);
    assert_eq!(server.snapshot().state, SupervisorState::Parked);

    // Re-enabled + restored helper: the next due probe revives normally.
    std::fs::copy(fake_script(), &script_copy).unwrap();
    write_config(true);
    timers.set(Duration::from_secs(200));
    let action = server.run_maintenance(timers.now()).await;
    assert_eq!(action, MaintenanceAction::Revived);
    assert_eq!(server.snapshot().state, SupervisorState::Connected);
    let value = supervisor
        .call_tool("parked", "echo", json!({"text": "back"}))
        .await
        .unwrap();
    assert_eq!(value["result"], json!("echo:back"));
    supervisor.shutdown_all().await;
}
