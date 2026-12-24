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
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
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
            "ttl_seconds": 2.0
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
            "ttl_seconds": 2.0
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

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

async fn read_duplex_frame(
    reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
) -> Value {
    let mut line = String::new();
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        reader.read_line(&mut line),
    )
    .await
    .expect("timed out waiting for rpc frame")
    .expect("read rpc frame");
    assert!(read > 0, "connection closed");
    serde_json::from_str::<Value>(line.trim()).unwrap()
}

async fn write_duplex_frame(
    writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    frame: Value,
) {
    writer
        .write_all(format!("{}\n", frame).as_bytes())
        .await
        .unwrap();
    writer.flush().await.unwrap();
}

fn decode_grant_claims(root: &std::path::Path, grant: &str, permission: &str) -> Value {
    let secret = hermes_rpc::roomlink::grant_secret(root).unwrap();
    let claims = hermes_rpc::roomlink::decode_room_grant(
        &secret,
        grant,
        permission,
        hermes_rpc::roomlink::now_secs(),
    )
    .unwrap();
    Value::Object(claims.payload)
}

fn issue_peer_grant(
    root: &std::path::Path,
    room_id: &str,
    home_gateway_id: &str,
    member_id: &str,
    grant_id: &str,
    target_profile: &str,
    policy_digest: &str,
) -> String {
    let secret = hermes_rpc::roomlink::grant_secret(root).unwrap();
    let identity = hermes_rpc::roomlink::RoomIdentity {
        room_id: room_id.into(),
        home_install_id: home_gateway_id.into(),
        authority_gateway_id: home_gateway_id.into(),
        authority_epoch: 1,
        member_id: member_id.into(),
    };
    let permissions = hermes_rpc::roomlink::GRANT_PERMISSIONS
        .iter()
        .map(|permission| (*permission).to_owned())
        .collect::<Vec<_>>();
    let now = hermes_rpc::roomlink::now_secs();
    hermes_rpc::roomlink::issue_room_grant(
        &secret,
        grant_id,
        &identity,
        "install-peer",
        target_profile,
        policy_digest,
        &permissions,
        now,
        3600.0,
        Some(now + 7200.0),
    )
    .unwrap()
    .0
}

#[tokio::test]
async fn groups_context_attachments_continue_stop_and_execution_controls() {
    let (_dir, root) = temp_root();
    let server = RpcServer::with_profile_backend(root.clone());
    let capabilities = call(&server, "groups.capabilities", json!({})).await;
    let methods = capabilities["methods"].as_array().unwrap();
    for method in [
        "groups.context",
        "groups.stop",
        "groups.continue",
        "groups.retry",
        "groups.approve",
        "groups.discard",
        "groups.peer.invite",
        "groups.peer.revoke",
        "groups.peer.register",
        "groups.attachment.upload",
        "groups.attachment.download",
    ] {
        assert!(
            methods.iter().any(|value| value == method),
            "missing {method}"
        );
    }
    assert_eq!(capabilities["room_link"]["enabled"], true);
    assert_eq!(capabilities["room_link"]["profile"], "tester");
    let gateway_id = capabilities["authority_gateway_id"]
        .as_str()
        .unwrap()
        .to_owned();

    call(
        &server,
        "groups.create",
        json!({
            "room_id": "room-actions",
            "name": "Actions room",
            "members": [
                {"member_id": "ada", "profile": "tester", "handle": "ada"},
                {"member_id": "linus", "profile": "tester", "handle": "linus"}
            ]
        }),
    )
    .await;

    // Context round-trip and validation.
    let context = call(
        &server,
        "groups.context",
        json!({
            "room_id": "room-actions",
            "event_id": "ctx-1",
            "purpose": "  Ship   releases ",
            "notes": "Keep notes short",
            "routing": "lead",
            "lead_member_id": "linus"
        }),
    )
    .await;
    assert_eq!(context["context"]["purpose"], "Ship releases");
    assert_eq!(context["context"]["routing"], "lead");
    assert_eq!(context["event"]["kind"], "room.context_set");
    let state = call(&server, "groups.state", json!({"room_id": "room-actions"})).await;
    assert_eq!(state["context"]["lead_member_id"], "linus");
    assert_eq!(state["driver_status"]["max_rounds"], 3);
    assert_eq!(state["driver_status"]["max_continues"], 5);
    assert_eq!(
        state["driver_status"]["routing_modes"],
        json!(["everyone", "lead", "auto"])
    );
    let bad_context = call_error(
        &server,
        "groups.context",
        json!({
            "room_id": "room-actions",
            "event_id": "ctx-bad",
            "purpose": "x",
            "notes": "",
            "routing": "lead",
            "lead_member_id": "nobody"
        }),
    )
    .await;
    assert_eq!(bad_context["code"], 4000);

    // Upload, send with the manifest, then viewer download.
    let bytes = b"exact composer bytes";
    let uploaded = call(
        &server,
        "groups.attachment.upload",
        json!({
            "room_id": "room-actions",
            "upload_id": "upload-1",
            "kind": "file",
            "name": "note.txt",
            "mime": "text/plain",
            "data_base64": BASE64.encode(bytes)
        }),
    )
    .await;
    assert_eq!(uploaded["state"], "uploading");
    assert_eq!(uploaded["name"], "note.txt");
    let manifest = json!([{
        "attachment_id": uploaded["attachment_id"],
        "kind": uploaded["kind"],
        "name": uploaded["name"],
        "size": uploaded["size"],
        "mime": uploaded["mime"],
    }]);
    let sent = call(
        &server,
        "groups.send",
        json!({
            "room_id": "room-actions",
            "event_id": "send-file",
            "payload": {"text": "read this", "thread_id": "thread-1", "attachments": manifest}
        }),
    )
    .await;
    let event_id = sent["event"]["event_id"].as_str().unwrap();
    let downloaded = call(
        &server,
        "groups.attachment.download",
        json!({
            "room_id": "room-actions",
            "event_id": event_id,
            "attachment_id": uploaded["attachment_id"]
        }),
    )
    .await;
    assert_eq!(
        BASE64
            .decode(downloaded["data_base64"].as_str().unwrap())
            .unwrap(),
        bytes
    );
    let wrong = call_error(
        &server,
        "groups.attachment.download",
        json!({
            "room_id": "room-actions",
            "event_id": "missing-event",
            "attachment_id": uploaded["attachment_id"]
        }),
    )
    .await;
    assert_eq!(wrong["code"], 5000);

    // A bounded discussion can Continue once (and not twice without another pause).
    call(
        &server,
        "groups.send",
        json!({
            "room_id": "room-actions",
            "event_id": "discussion-1",
            "payload": {"text": "Discuss the release", "thread_id": "thread-2"}
        }),
    )
    .await;
    let discussion_id =
        call(&server, "groups.log", json!({"room_id": "room-actions"})).await["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["payload"]["thread_id"] == "thread-2")
            .unwrap()["event_id"]
            .as_str()
            .unwrap()
            .to_owned();
    hermes_sqlite::append_hosted_room_event(
        &root,
        "room-actions",
        "activity-bounded-1",
        "room.activity",
        &json!({"kind": "gateway", "id": gateway_id}).to_string(),
        &json!({
            "status": "bounded",
            "reason_code": "max_rounds",
            "discussion_event_id": discussion_id,
            "thread_id": "thread-2"
        })
        .to_string(),
        &gateway_id,
        1,
        None,
        hermes_rpc::roomlink::now_secs(),
    )
    .unwrap();
    let continued = call(
        &server,
        "groups.continue",
        json!({"room_id": "room-actions", "discussion_event_id": discussion_id}),
    )
    .await;
    assert_eq!(continued["continued"], true);
    assert_eq!(continued["event"]["kind"], "room.continued");
    assert_eq!(continued["event"]["payload"]["grant"], 1);
    let not_paused = call_error(
        &server,
        "groups.continue",
        json!({"room_id": "room-actions", "discussion_event_id": discussion_id}),
    )
    .await;
    assert_eq!(not_paused["code"], 4000);

    // Stop cancels queued work fenced by the stop event; replay with the same cancel_id cancels nothing.
    let event_seq =
        call(&server, "groups.log", json!({"room_id": "room-actions"})).await["latest_seq"]
            .as_i64()
            .unwrap();
    call(
        &server,
        "groups.driver",
        json!({
            "action": "task.admit",
            "room_id": "room-actions",
            "task_id": "task-stop",
            "thread_id": "thread-2",
            "turn_id": "turn-stop",
            "target_profile": "tester",
            "prompt": "work to stop",
            "source_event_seq": event_seq
        }),
    )
    .await;
    let stopped = call(
        &server,
        "groups.stop",
        json!({"room_id": "room-actions", "cancel_id": "stop-1"}),
    )
    .await;
    assert_eq!(stopped["cancelled"], 1);
    let replayed_stop = call(
        &server,
        "groups.stop",
        json!({"room_id": "room-actions", "cancel_id": "stop-1"}),
    )
    .await;
    assert_eq!(replayed_stop["cancelled"], 0);
    let task = call(
        &server,
        "groups.driver",
        json!({
            "action": "task.get",
            "room_id": "room-actions",
            "task_id": "task-stop",
            "thread_id": "thread-2",
            "turn_id": "turn-stop"
        }),
    )
    .await;
    assert_eq!(task["task"]["status"], "cancelled");

    // Build deterministic indeterminate/deferred attempts with fixed-time driver calls.
    let lease = hermes_sqlite::acquire_driver_lease(
        &root,
        "room-actions",
        &gateway_id,
        1,
        "proc-a",
        5.0,
        100.0,
    )
    .unwrap();
    hermes_sqlite::admit_driver_task(
        &root,
        "room-actions",
        "task-discard",
        "thread-d",
        "turn-d",
        "tester",
        "discard me",
        event_seq,
        101.0,
    )
    .unwrap();
    hermes_sqlite::start_driver_task(
        &root,
        &lease,
        "room-actions",
        "task-discard",
        "thread-d",
        "turn-d",
        0,
        102.0,
    )
    .unwrap();
    let successor = hermes_sqlite::acquire_driver_lease(
        &root,
        "room-actions",
        &gateway_id,
        1,
        "proc-b",
        60.0,
        200.0,
    )
    .unwrap();
    hermes_sqlite::recover_driver_tasks(&root, &successor, 201.0).unwrap();
    let state = call(&server, "groups.state", json!({"room_id": "room-actions"})).await;
    let retry_action = state["driver_status"]["pending_actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["kind"] == "discard")
        .unwrap()
        .clone();
    assert_eq!(retry_action["member_id"], "tester");
    assert_eq!(retry_action["task_id"], "task-discard");
    let discarded = call(
        &server,
        "groups.discard",
        json!({
            "room_id": "room-actions",
            "member_id": "tester",
            "task_id": "task-discard",
            "execution_generation": 1
        }),
    )
    .await;
    assert_eq!(discarded["discarded"], true);
    assert_eq!(discarded["task"]["status"], "cancelled");
    assert_eq!(discarded["task"]["cancel_generation"], 1);
    let stale_discard = call_error(
        &server,
        "groups.discard",
        json!({
            "room_id": "room-actions",
            "member_id": "tester",
            "task_id": "task-discard",
            "execution_generation": 2
        }),
    )
    .await;
    assert_eq!(stale_discard["code"], 4000);

    let lease = hermes_sqlite::acquire_driver_lease(
        &root,
        "room-actions",
        &gateway_id,
        1,
        "proc-c",
        5.0,
        300.0,
    )
    .unwrap();
    hermes_sqlite::admit_driver_task(
        &root,
        "room-actions",
        "task-retry",
        "thread-r",
        "turn-r",
        "tester",
        "retry me",
        event_seq,
        301.0,
    )
    .unwrap();
    hermes_sqlite::start_driver_task(
        &root,
        &lease,
        "room-actions",
        "task-retry",
        "thread-r",
        "turn-r",
        0,
        302.0,
    )
    .unwrap();
    let successor = hermes_sqlite::acquire_driver_lease(
        &root,
        "room-actions",
        &gateway_id,
        1,
        "proc-d",
        60.0,
        400.0,
    )
    .unwrap();
    hermes_sqlite::recover_driver_tasks(&root, &successor, 401.0).unwrap();
    hermes_sqlite::defer_indeterminate_driver_task(
        &root,
        &successor,
        "room-actions",
        "task-retry",
        "thread-r",
        "turn-r",
        1,
        0,
        "member_unavailable",
        402.0,
    )
    .unwrap();
    let state = call(&server, "groups.state", json!({"room_id": "room-actions"})).await;
    let action = state["driver_status"]["pending_actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["kind"] == "retry")
        .unwrap()
        .clone();
    assert_eq!(action["member_id"], "tester");
    assert_eq!(action["task_id"], "task-retry");
    let retried = call(
        &server,
        "groups.retry",
        json!({
            "room_id": "room-actions",
            "member_id": action["member_id"],
            "task_id": action["task_id"],
            "execution_generation": action["execution_generation"]
        }),
    )
    .await;
    assert_eq!(retried["retried"], true);
    assert_eq!(retried["task"]["status"], "queued");
    // Approve keeps exact-coordinate validation and fails closed without a live approval waiter.
    let bad_approve = call_error(
        &server,
        "groups.approve",
        json!({
            "room_id": "room-actions",
            "member_id": "tester",
            "task_id": "task-retry",
            "execution_generation": 1,
            "choice": "always",
            "request_id": "approval-1"
        }),
    )
    .await;
    assert_eq!(bad_approve["code"], -32602);
    let approve = call_error(
        &server,
        "groups.approve",
        json!({
            "room_id": "room-actions",
            "member_id": "tester",
            "task_id": "task-retry",
            "execution_generation": 1,
            "choice": "once",
            "request_id": "approval-1"
        }),
    )
    .await;
    assert_eq!(approve["code"], 4000);
    assert_eq!(approve["data"]["reason"], "room_approval_not_pending");
}

#[tokio::test]
async fn groups_peer_invite_revoke_and_register_fake_peer_loopback() {
    let (_dir, root) = temp_root();
    std::fs::write(root.join("config.yaml"), "{}\n").unwrap();
    let server = RpcServer::with_profile_backend(root.clone());
    let capabilities = call(&server, "groups.capabilities", json!({})).await;
    assert_eq!(capabilities["room_link"]["enabled"], true);
    let home_gateway = capabilities["authority_gateway_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let catalog = capabilities["room_link"]["catalog"].clone();
    let policy_digest = catalog["execution_policy"]["policy_digest"]
        .as_str()
        .unwrap()
        .to_owned();

    let invited = call(
        &server,
        "groups.peer.invite",
        json!({
            "room_id": "room-peer",
            "home_install_id": "install-home",
            "authority_gateway_id": "gateway-home",
            "authority_epoch": 1,
            "member_id": "member-peer",
            "grant_id": "grant-peer-1",
            "ttl_seconds": 3600
        }),
    )
    .await;
    assert_eq!(invited["target_profile"], "tester");
    assert_eq!(invited["catalog"], catalog);
    assert_eq!(invited["endpoint"], catalog["endpoint"]);
    let grant = invited["grant"].as_str().unwrap().to_owned();
    let claims = decode_grant_claims(&root, &grant, "status");
    assert_eq!(claims["target_profile"], "tester");
    assert_eq!(claims["home_install_id"], "install-home");
    let secret = hermes_rpc::roomlink::grant_secret(&root).unwrap();
    let decoded = hermes_rpc::roomlink::decode_room_grant(
        &secret,
        &grant,
        "status",
        hermes_rpc::roomlink::now_secs(),
    )
    .unwrap();
    let scope = decoded.scope().unwrap();
    assert!(
        hermes_sqlite::peer_room_grant_is_current(&root, &scope, hermes_rpc::roomlink::now_secs())
            .unwrap()
    );

    let revoked = call(&server, "groups.peer.revoke", json!({"grant": grant})).await;
    assert_eq!(revoked["revoked"], true);
    assert!(
        !hermes_sqlite::peer_room_grant_is_current(&root, &scope, hermes_rpc::roomlink::now_secs())
            .unwrap()
    );
    let bad_revoke = call_error(
        &server,
        "groups.peer.revoke",
        json!({"grant": "not.a.grant"}),
    )
    .await;
    assert_eq!(bad_revoke["code"], 4000);

    // Register a loopback fake peer target.
    call(
        &server,
        "groups.create",
        json!({
            "room_id": "room-linked",
            "name": "Linked room",
            "members": [{"member_id": "member-peer", "profile": "tester", "handle": "peer"}]
        }),
    )
    .await;
    let peer_root = root.parent().unwrap().join("peer");
    std::fs::create_dir_all(&peer_root).unwrap();
    std::fs::write(peer_root.join("config.yaml"), "{}\n").unwrap();
    let (_, peer_catalog) =
        hermes_rpc::roomlink::local_room_catalog(&peer_root, "tester", "install-peer").unwrap();
    let linked_grant = issue_peer_grant(
        &root,
        "room-linked",
        &home_gateway,
        "member-peer",
        "grant-linked-1",
        "tester",
        &policy_digest,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let expected_grant = linked_grant.clone();
    let probe_body = json!({
        "object": "hermes.room_member.capabilities",
        "room_id": "room-linked",
        "home_install_id": home_gateway,
        "authority_gateway_id": home_gateway,
        "authority_epoch": 1,
        "member_id": "member-peer",
        "target_profile": "tester",
        "catalog": peer_catalog,
    })
    .to_string();
    let fake_peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = Vec::new();
        loop {
            let mut chunk = [0u8; 4096];
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "client closed before request headers");
            buffer.extend_from_slice(&chunk[..read]);
            if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let request = String::from_utf8_lossy(&buffer);
        assert!(
            request.starts_with("GET /v1/room-members/capabilities HTTP/1.1"),
            "{request}"
        );
        assert!(
            request.to_ascii_lowercase().contains(
                &format!("authorization: hermesroom {}", expected_grant).to_ascii_lowercase()
            ),
            "{request}"
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            probe_body.len(),
            probe_body
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
    });
    let registered = call(
        &server,
        "groups.peer.register",
        json!({
            "room_id": "room-linked",
            "member_id": "member-peer",
            "target_url": format!("http://{address}/"),
            "target_profile": "tester",
            "grant": linked_grant,
            "catalog": peer_catalog
        }),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), fake_peer)
        .await
        .expect("fake peer completed")
        .unwrap();
    assert_eq!(registered["registered"], true);
    assert_eq!(registered["mode"], "direct");
    assert_eq!(registered["transport_security"], "loopback");
    assert_eq!(registered["target_install_id"], "install-peer");
    assert_eq!(registered["target_profile"], "tester");
    let route = hermes_sqlite::existing_peer_route(&root, "room-linked", "member-peer")
        .unwrap()
        .unwrap();
    assert_eq!(route.status, "ready");
    let state = call(&server, "groups.state", json!({"room_id": "room-linked"})).await;
    assert_eq!(
        state["driver_status"]["peer_routes"],
        json!([{"room_id": "room-linked", "member_id": "member-peer", "status": "ready"}])
    );
    let cancellation = route.cancellation_scope_id.clone();
    let trace = route.trace_id.clone();

    // Non-loopback plaintext and an unsupported protocol catalog fail closed before probing.
    let bad_url = call_error(
        &server,
        "groups.peer.register",
        json!({
            "room_id": "room-linked",
            "member_id": "member-peer",
            "target_url": "http://peer.example.test:8377",
            "target_profile": "tester",
            "grant": route.grant,
            "catalog": peer_catalog
        }),
    )
    .await;
    assert_eq!(bad_url["code"], 5000);
    assert!(
        bad_url["message"]
            .as_str()
            .unwrap()
            .contains("https outside the local machine")
    );
    let mut v1_catalog = peer_catalog.clone();
    v1_catalog["protocol_versions"] = json!([1]);
    let unsigned = {
        let mut object = v1_catalog.as_object().unwrap().clone();
        object.remove("catalog_digest");
        hermes_rpc::roomlink::sha256_hex(
            hermes_rpc::roomlink::canonical_json(&Value::Object(object)).as_bytes(),
        )
    };
    v1_catalog["catalog_digest"] = json!(unsigned);
    let bad_protocol = call_error(
        &server,
        "groups.peer.register",
        json!({
            "room_id": "room-linked",
            "member_id": "member-peer",
            "target_url": "https://peer.example.test",
            "target_profile": "tester",
            "grant": route.grant,
            "catalog": v1_catalog
        }),
    )
    .await;
    assert!(
        bad_protocol["message"]
            .as_str()
            .unwrap()
            .contains("protocol v2")
    );

    // Re-registering preserves the route trace/cancellation identity.
    let second_grant = issue_peer_grant(
        &root,
        "room-linked",
        &home_gateway,
        "member-peer",
        "grant-linked-2",
        "tester",
        &policy_digest,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let probe_body = json!({
        "object": "hermes.room_member.capabilities",
        "room_id": "room-linked",
        "home_install_id": home_gateway,
        "authority_gateway_id": home_gateway,
        "authority_epoch": 1,
        "member_id": "member-peer",
        "target_profile": "tester",
        "catalog": peer_catalog,
    })
    .to_string();
    let fake_peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = Vec::new();
        loop {
            let mut chunk = [0u8; 4096];
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0);
            buffer.extend_from_slice(&chunk[..read]);
            if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            probe_body.len(),
            probe_body
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    });
    call(
        &server,
        "groups.peer.register",
        json!({
            "room_id": "room-linked",
            "member_id": "member-peer",
            "target_url": format!("http://{address}/"),
            "target_profile": "tester",
            "grant": second_grant,
            "catalog": peer_catalog
        }),
    )
    .await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), fake_peer).await;
    let renewed = hermes_sqlite::existing_peer_route(&root, "room-linked", "member-peer")
        .unwrap()
        .unwrap();
    assert_eq!(renewed.cancellation_scope_id, cancellation);
    assert_eq!(renewed.trace_id, trace);
    assert_eq!(renewed.grant, second_grant);

    // Disband removes peer routes along with the room.
    call(&server, "groups.disband", json!({"room_id": "room-linked"})).await;
    assert!(
        hermes_sqlite::existing_peer_route(&root, "room-linked", "member-peer")
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn groups_changed_push_seam_and_direct_state_snapshot() {
    let (_dir, root) = temp_root();
    let server = RpcServer::with_profile_backend(root.clone());
    let (client, server_io) = tokio::io::duplex(256 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let task = tokio::spawn(hermes_rpc::serve_stdio(server, server_read, server_write));
    let (client_read, mut client_write) = tokio::io::split(client);
    let mut reader = BufReader::new(client_read);
    let ready = read_duplex_frame(&mut reader).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    assert_eq!(ready["params"]["payload"]["change_events"], true);
    write_duplex_frame(
        &mut client_write,
        json!({"jsonrpc": "2.0", "id": 1, "method": "groups.create", "params": {
            "room_id": "push-room", "name": "Push room", "members": [{"member_id":"m1","profile":"tester","handle":"m1"}]
        }}),
    )
    .await;
    let mut frames = Vec::new();
    loop {
        let frame = read_duplex_frame(&mut reader).await;
        if frame.get("id") == Some(&json!(1)) {
            break;
        }
        frames.push(frame);
    }
    let changed = frames
        .iter()
        .find(|frame| {
            frame.pointer("/params/type").and_then(Value::as_str) == Some("groups.changed")
        })
        .expect("groups.changed push after create");
    assert_eq!(
        changed["params"]["payload"]["room_ids"],
        json!(["push-room"])
    );
    assert!(
        changed["params"]["payload"]["broadcast_id"]
            .as_str()
            .is_some_and(|id| id.ends_with(":1"))
    );
    // A read does not push.
    write_duplex_frame(
        &mut client_write,
        json!({"jsonrpc": "2.0", "id": 2, "method": "groups.state", "params": {"room_id": "push-room"}}),
    )
    .await;
    loop {
        let frame = read_duplex_frame(&mut reader).await;
        assert_ne!(
            frame.pointer("/params/type").and_then(Value::as_str),
            Some("groups.changed")
        );
        if frame.get("id") == Some(&json!(2)) {
            break;
        }
    }
    // Creating another room emits a fresh broadcast id naming the moved room.
    write_duplex_frame(
        &mut client_write,
        json!({"jsonrpc": "2.0", "id": 3, "method": "groups.create", "params": {
            "room_id": "push-room-2", "name": "Second", "members": [{"member_id":"m2","profile":"tester","handle":"m2"}]
        }}),
    )
    .await;
    let mut second = Vec::new();
    loop {
        let frame = read_duplex_frame(&mut reader).await;
        if frame.get("id") == Some(&json!(3)) {
            break;
        }
        second.push(frame);
    }
    let changed = second
        .iter()
        .find(|frame| {
            frame.pointer("/params/type").and_then(Value::as_str) == Some("groups.changed")
        })
        .expect("groups.changed push");
    assert_eq!(
        changed["params"]["payload"]["room_ids"],
        json!(["push-room-2"])
    );
    assert!(
        !changed["params"]["payload"]["broadcast_id"]
            .as_str()
            .unwrap()
            .ends_with(":1")
    );
    drop(client_write);
    task.abort();
    let _ = task.await;
}
