use hermes_rpc::RpcServer;
use serde_json::{Value, json};

fn temp_root() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profiles").join("tester");
    std::fs::create_dir_all(&root).unwrap();
    (dir, root)
}

async fn call(server: &RpcServer, method: &str, params: Value) -> Value {
    let response = server
        .dispatch(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .await
        .expect("response frame");
    assert!(
        response.get("error").is_none(),
        "{method} failed: {response}"
    );
    response["result"].clone()
}

async fn acquire_reclaimed(server: &RpcServer, params: Value) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let response = server
            .dispatch(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "groups.driver",
                "params": params,
            }))
            .await
            .expect("response frame");
        if let Some(lease) = response.pointer("/result/lease") {
            return lease.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "short lease never expired: {response}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

async fn call_error(server: &RpcServer, method: &str, params: Value) -> Value {
    let response = server
        .dispatch(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .await
        .expect("response frame");
    response["error"].clone()
}

#[tokio::test]
async fn groups_room_log_rename_disband_and_idempotent_send() {
    let (_dir, root) = temp_root();
    let server = RpcServer::with_profile_backend(root.clone());
    let capabilities = call(&server, "groups.capabilities", json!({})).await;
    assert_eq!(capabilities["protocol_version"], 2);
    assert_eq!(capabilities["driver"], true);
    let methods = capabilities["methods"].as_array().unwrap();
    for method in [
        "groups.create",
        "groups.list",
        "groups.send",
        "groups.log",
        "groups.rename",
        "groups.disband",
    ] {
        assert!(
            methods.iter().any(|value| value == method),
            "missing {method}: {capabilities}"
        );
    }
    let gateway_id = capabilities["authority_gateway_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(gateway_id.starts_with("install:"));
    assert_eq!(gateway_id.len(), "install:".len() + 32);

    let created = call(
        &server,
        "groups.create",
        json!({
            "room_id": "room-1",
            "name": "Ops",
            "members": [{"member_id": "m1", "profile": "tester", "handle": "tester"}],
            "authority_gateway_id": "spoofed"
        }),
    )
    .await;
    assert_eq!(created["room"]["room_id"], "room-1");
    assert_eq!(created["room"]["authority_gateway_id"], gateway_id);
    assert_eq!(created["room"]["idempotent"], false);
    let replay = call(
        &server,
        "groups.create",
        json!({
            "room_id": "room-1",
            "name": "Ops",
            "members": [{"member_id": "m1", "profile": "tester", "handle": "tester"}]
        }),
    )
    .await;
    assert_eq!(replay["room"]["idempotent"], true);
    let conflict = call_error(
        &server,
        "groups.create",
        json!({"room_id": "room-1", "name": "Other", "members": []}),
    )
    .await;
    assert_eq!(conflict["code"], 4000);

    let sent = call(
        &server,
        "groups.send",
        json!({
            "room_id": "room-1",
            "event_id": "client-1",
            "payload": {"text": "hello", "thread_id": "thread-1"}
        }),
    )
    .await;
    assert_eq!(sent["accepted"], true);
    assert_eq!(sent["driver_started"], false);
    assert_eq!(sent["event"]["kind"], "message.user");
    assert_eq!(
        sent["event"]["actor"],
        json!({"kind": "user", "id": "desktop", "display_name": "Desktop"})
    );
    assert_eq!(sent["event"]["payload"]["thread_id"], "thread-1");
    let sent_replay = call(
        &server,
        "groups.send",
        json!({
            "room_id": "room-1",
            "event_id": "client-1",
            "payload": {"text": "hello", "thread_id": "thread-1"}
        }),
    )
    .await;
    assert_eq!(sent_replay["event"]["seq"], sent["event"]["seq"]);
    let bad_payload = call_error(
        &server,
        "groups.send",
        json!({
            "room_id": "room-1",
            "event_id": "client-2",
            "payload": {"text": "x", "actor": "spoof"}
        }),
    )
    .await;
    assert_eq!(bad_payload["code"], -32602);
    let empty = call_error(
        &server,
        "groups.send",
        json!({"room_id": "room-1", "event_id": "client-3", "payload": {"text": "  ", "thread_id": "t"}}),
    )
    .await;
    assert_eq!(empty["code"], -32602);

    let log = call(&server, "groups.log", json!({"room_id": "room-1"})).await;
    assert_eq!(log["events"].as_array().unwrap().len(), 1);
    assert_eq!(log["cursor"], 1);
    assert_eq!(log["latest_seq"], 1);
    assert_eq!(log["has_more"], false);
    assert_eq!(log["authority"]["gateway_id"], gateway_id);
    assert_eq!(log["authority"]["epoch"], 1);
    let ahead = call_error(
        &server,
        "groups.log",
        json!({"room_id": "room-1", "since_seq": 5}),
    )
    .await;
    assert_eq!(ahead["code"], -32602);

    let renamed = call(
        &server,
        "groups.rename",
        json!({"room_id": "room-1", "event_id": "rename-1", "name": "Operations"}),
    )
    .await;
    assert_eq!(renamed["room"]["name"], "Operations");
    assert_eq!(renamed["room"]["latest_seq"], 2);
    let rename_conflict = call_error(
        &server,
        "groups.rename",
        json!({"room_id": "room-1", "event_id": "rename-1", "name": "Different"}),
    )
    .await;
    assert_eq!(rename_conflict["code"], 4000);

    let state = call(&server, "groups.state", json!({"room_id": "room-1"})).await;
    assert_eq!(state["room"]["room_id"], "room-1");
    assert_eq!(state["change_events"], true);
    assert_eq!(state["context"]["routing"], "everyone");
    assert!(state["driver_status"]["counts"].is_object());

    let listed = call(&server, "groups.list", json!({})).await;
    assert_eq!(listed["rooms"].as_array().unwrap().len(), 1);
    assert_eq!(listed["next_offset"], Value::Null);
    let disbanded = call(
        &server,
        "groups.disband",
        json!({"room_id": "room-1", "expected_epoch": 1}),
    )
    .await;
    assert_eq!(disbanded["tombstone"]["room_id"], "room-1");
    assert!(disbanded["tombstone"]["disbanded_at"].is_number());
    let missing = call_error(&server, "groups.state", json!({"room_id": "room-1"})).await;
    assert_eq!(missing["code"], 4000);
    let listed_disbanded = call(&server, "groups.list", json!({"include_disbanded": true})).await;
    assert_eq!(listed_disbanded["rooms"].as_array().unwrap().len(), 1);
    let create_disbanded = call_error(
        &server,
        "groups.create",
        json!({"room_id": "room-1", "name": "Reuse", "members": []}),
    )
    .await;
    assert_eq!(create_disbanded["code"], 4000);
}

#[tokio::test]
async fn groups_driver_lease_task_cancel_resolve_defer_and_authority_claim() {
    let (_dir, root) = temp_root();
    let server = RpcServer::with_profile_backend(root.clone());
    let capabilities = call(&server, "groups.capabilities", json!({})).await;
    let gateway_id = capabilities["authority_gateway_id"]
        .as_str()
        .unwrap()
        .to_owned();
    call(
        &server,
        "groups.create",
        json!({
            "room_id": "room-driver",
            "name": "Driver",
            "members": [{"member_id": "m1", "profile": "tester"}]
        }),
    )
    .await;
    let lease = call(
        &server,
        "groups.driver",
        json!({
            "action": "lease.acquire",
            "room_id": "room-driver",
            "authority_epoch": 1,
            "process_generation": "proc-a",
            "ttl_seconds": 60.0
        }),
    )
    .await["lease"]
        .clone();
    assert_eq!(lease["gateway_id"], gateway_id);
    assert_eq!(lease["lease_generation"], 1);
    let admitted = call(
        &server,
        "groups.driver",
        json!({
            "action": "task.admit",
            "room_id": "room-driver",
            "task_id": "task-1",
            "thread_id": "thread-1",
            "turn_id": "turn-1",
            "target_profile": "tester",
            "prompt": "hello room",
            "source_event_seq": 1
        }),
    )
    .await;
    assert_eq!(admitted["task"]["status"], "queued");
    let started = call(
        &server,
        "groups.driver",
        json!({
            "action": "task.start",
            "lease": lease,
            "task_id": "task-1",
            "thread_id": "thread-1",
            "turn_id": "turn-1",
            "expected_cancel_generation": 0
        }),
    )
    .await;
    assert_eq!(started["attempt"]["execution_generation"], 1);
    let stopping = call(
        &server,
        "groups.driver",
        json!({
            "action": "task.cancel.begin",
            "room_id": "room-driver",
            "task_id": "task-1",
            "thread_id": "thread-1",
            "turn_id": "turn-1",
            "cancel_id": "cancel-1",
            "expected_cancel_generation": 0
        }),
    )
    .await;
    assert_eq!(stopping["task"]["status"], "stopping");
    assert_eq!(stopping["task"]["cancel_generation"], 1);
    let cancelled = call(
        &server,
        "groups.driver",
        json!({
            "action": "task.cancel.complete",
            "room_id": "room-driver",
            "task_id": "task-1",
            "thread_id": "thread-1",
            "turn_id": "turn-1",
            "cancel_id": "cancel-1",
            "expected_cancel_generation": 1
        }),
    )
    .await;
    assert_eq!(cancelled["task"]["status"], "cancelled");

    // Release the first lease, then take a short lease that expires; the successor reclaims it and
    // fences the running attempt indeterminate.
    let released = call(
        &server,
        "groups.driver",
        json!({"action": "lease.release", "lease": lease}),
    )
    .await;
    assert_eq!(released["released"], true);
    let short = call(
        &server,
        "groups.driver",
        json!({
            "action": "lease.acquire",
            "room_id": "room-driver",
            "authority_epoch": 1,
            "process_generation": "proc-a",
            "ttl_seconds": 0.2
        }),
    )
    .await["lease"]
        .clone();
    call(
        &server,
        "groups.driver",
        json!({
            "action": "task.admit",
            "room_id": "room-driver",
            "task_id": "task-2",
            "thread_id": "thread-2",
            "turn_id": "turn-2",
            "target_profile": "tester",
            "prompt": "resolve me",
            "source_event_seq": 2
        }),
    )
    .await;
    let attempt_two = call(
        &server,
        "groups.driver",
        json!({
            "action": "task.start",
            "lease": short,
            "task_id": "task-2",
            "thread_id": "thread-2",
            "turn_id": "turn-2",
            "expected_cancel_generation": 0
        }),
    )
    .await["attempt"]
        .clone();
    let successor = acquire_reclaimed(
        &server,
        json!({
            "action": "lease.acquire",
            "room_id": "room-driver",
            "authority_epoch": 1,
            "process_generation": "proc-b",
            "ttl_seconds": 60.0
        }),
    )
    .await;
    assert_eq!(successor["reclaimed"], true);
    let recovered = call(
        &server,
        "groups.driver",
        json!({"action": "lease.recover", "lease": successor}),
    )
    .await;
    assert_eq!(recovered["indeterminate"].as_array().unwrap().len(), 1);
    let resolved = call(
        &server,
        "groups.driver",
        json!({
            "action": "task.resolve",
            "lease": successor,
            "task_id": "task-2",
            "thread_id": "thread-2",
            "turn_id": "turn-2",
            "execution_generation": attempt_two["execution_generation"],
            "cancel_generation": attempt_two["cancel_generation"],
            "settlement_id": "settle-2",
            "status": "settled",
            "result": {"text": "done"}
        }),
    )
    .await;
    assert_eq!(resolved["task"]["status"], "settled");
    assert_eq!(resolved["task"]["result"]["text"], "done");

    // New work, second reclaim, then defer; listed state reflects the deferred attempt.
    let released = call(
        &server,
        "groups.driver",
        json!({"action": "lease.release", "lease": successor}),
    )
    .await;
    assert_eq!(released["released"], true);
    let short2 = call(
        &server,
        "groups.driver",
        json!({
            "action": "lease.acquire",
            "room_id": "room-driver",
            "authority_epoch": 1,
            "process_generation": "proc-b",
            "ttl_seconds": 0.2
        }),
    )
    .await["lease"]
        .clone();
    call(
        &server,
        "groups.driver",
        json!({
            "action": "task.admit",
            "room_id": "room-driver",
            "task_id": "task-3",
            "thread_id": "thread-3",
            "turn_id": "turn-3",
            "target_profile": "tester",
            "prompt": "defer me",
            "source_event_seq": 3
        }),
    )
    .await;
    let attempt_three = call(
        &server,
        "groups.driver",
        json!({
            "action": "task.start",
            "lease": short2,
            "task_id": "task-3",
            "thread_id": "thread-3",
            "turn_id": "turn-3",
            "expected_cancel_generation": 0
        }),
    )
    .await["attempt"]
        .clone();
    let successor2 = acquire_reclaimed(
        &server,
        json!({
            "action": "lease.acquire",
            "room_id": "room-driver",
            "authority_epoch": 1,
            "process_generation": "proc-c",
            "ttl_seconds": 60.0
        }),
    )
    .await;
    call(
        &server,
        "groups.driver",
        json!({"action": "lease.recover", "lease": successor2}),
    )
    .await;
    let deferred = call(
        &server,
        "groups.driver",
        json!({
            "action": "task.defer",
            "lease": successor2,
            "task_id": "task-3",
            "thread_id": "thread-3",
            "turn_id": "turn-3",
            "execution_generation": attempt_three["execution_generation"],
            "cancel_generation": attempt_three["cancel_generation"],
            "reason": "member_unavailable"
        }),
    )
    .await;
    assert_eq!(deferred["task"]["status"], "deferred");
    assert_eq!(deferred["task"]["result"]["retryable"], true);
    let listed = call(
        &server,
        "groups.driver",
        json!({"action": "task.list", "room_id": "room-driver"}),
    )
    .await;
    let statuses: Vec<&str> = listed["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, ["cancelled", "settled", "deferred"]);

    // Authority claim increments epoch and fences the old lease renewal.
    let claim = call(
        &server,
        "groups.authority.claim",
        json!({
            "room_id": "room-driver",
            "expected_gateway_id": gateway_id,
            "expected_epoch": 1,
            "event_id": "claim-1"
        }),
    )
    .await;
    assert_eq!(claim["room"]["authority_epoch"], 2);
    let stale_renew = call_error(
        &server,
        "groups.driver",
        json!({
            "action": "lease.renew",
            "lease": successor2,
            "ttl_seconds": 60.0
        }),
    )
    .await;
    assert_eq!(stale_renew["code"], 5000);
    // Release of a fenced lease fails closed rather than silently clearing the successor's lease.
    let stale_release = call_error(
        &server,
        "groups.driver",
        json!({"action": "lease.release", "lease": successor2}),
    )
    .await;
    assert_eq!(stale_release["code"], 5000);
}
