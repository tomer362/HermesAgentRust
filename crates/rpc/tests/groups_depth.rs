//! Integration coverage for hosted-room depth: live approval waiters, Stop withdrawal and
//! replica ingest/promote/demote wire methods.

use hermes_rpc::RpcServer;
use hermes_rpc::groups_approval::{HostedRoomApproval, shared_registry};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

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

async fn call_error(server: &RpcServer, method: &str, params: Value) -> Value {
    let response = server
        .dispatch(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .await
        .expect("response frame");
    response["error"].clone()
}

fn approval(request_id: &str) -> HostedRoomApproval {
    HostedRoomApproval {
        request_id: request_id.to_owned(),
        room_id: "room-approval".to_owned(),
        member_id: "tester".to_owned(),
        task_id: "task-approval".to_owned(),
        execution_generation: 1,
        command: "rm -rf /tmp/x".to_owned(),
        description: "dangerous".to_owned(),
        choices: vec!["once".to_owned(), "deny".to_owned()],
        created_at: Some(1.0),
    }
}

#[tokio::test]
async fn groups_approve_resolves_exact_live_waiter_and_stop_withdraws_it() {
    let (_dir, root) = temp_root();
    let server = RpcServer::with_profile_backend(root.clone());
    call(
        &server,
        "groups.create",
        json!({
            "room_id": "room-approval",
            "name": "Approval room",
            "members": [{"member_id": "tester", "profile": "tester", "handle": "tester"}]
        }),
    )
    .await;
    let lease = call(
        &server,
        "groups.driver",
        json!({
            "action": "lease.acquire",
            "room_id": "room-approval",
            "authority_epoch": 1,
            "process_generation": "proc-approval",
            "ttl_seconds": 60.0
        }),
    )
    .await["lease"]
        .clone();
    call(
        &server,
        "groups.driver",
        json!({
            "action": "task.admit",
            "room_id": "room-approval",
            "task_id": "task-approval",
            "thread_id": "thread-1",
            "turn_id": "turn-1",
            "target_profile": "tester",
            "prompt": "do work",
            "source_event_seq": 1
        }),
    )
    .await;
    call(
        &server,
        "groups.driver",
        json!({
            "action": "task.start",
            "lease": lease,
            "task_id": "task-approval",
            "thread_id": "thread-1",
            "turn_id": "turn-1",
            "expected_cancel_generation": 0
        }),
    )
    .await;

    shared_registry()
        .register(approval("req-approval-1"))
        .unwrap();
    let cancel = CancellationToken::new();
    let waiter = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            shared_registry()
                .wait_for_resolution("req-approval-1", Some(Duration::from_secs(5)), &cancel)
                .await
        })
    };
    tokio::task::yield_now().await;
    let state = call(&server, "groups.state", json!({"room_id": "room-approval"})).await;
    let actions = state["driver_status"]["pending_actions"]
        .as_array()
        .unwrap();
    let action = actions
        .iter()
        .find(|action| action["kind"] == "approval")
        .expect("approval pending action");
    assert_eq!(action["request_id"], "req-approval-1");
    assert_eq!(action["member_id"], "tester");
    assert_eq!(action["task_id"], "task-approval");
    assert_eq!(action["approval"]["choices"], json!(["once", "deny"]));

    // Wrong coordinates fail closed and leave the waiter pending.
    let wrong = call_error(
        &server,
        "groups.approve",
        json!({
            "room_id": "room-approval",
            "member_id": "tester",
            "task_id": "task-approval",
            "execution_generation": 2,
            "choice": "once",
            "request_id": "req-approval-1"
        }),
    )
    .await;
    assert_eq!(wrong["data"]["reason"], "room_approval_not_pending");
    let resolved = call(
        &server,
        "groups.approve",
        json!({
            "room_id": "room-approval",
            "member_id": "tester",
            "task_id": "task-approval",
            "execution_generation": 1,
            "choice": "once",
            "request_id": "req-approval-1"
        }),
    )
    .await;
    assert_eq!(resolved["resolved"], true);
    assert_eq!(resolved["task"]["status"], "running");
    assert_eq!(waiter.await.unwrap().as_deref(), Some("once"));
    let again = call_error(
        &server,
        "groups.approve",
        json!({
            "room_id": "room-approval",
            "member_id": "tester",
            "task_id": "task-approval",
            "execution_generation": 1,
            "choice": "once",
            "request_id": "req-approval-1"
        }),
    )
    .await;
    assert_eq!(again["data"]["reason"], "room_approval_not_pending");

    // Stop withdraws any live approval waiter for the room.
    shared_registry()
        .register(approval("req-approval-2"))
        .unwrap();
    let stopped_waiter = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            shared_registry()
                .wait_for_resolution("req-approval-2", Some(Duration::from_secs(5)), &cancel)
                .await
        })
    };
    tokio::task::yield_now().await;
    let stopped = call(&server, "groups.stop", json!({"room_id": "room-approval"})).await;
    assert!(stopped["approvals_withdrawn"].as_u64().unwrap() >= 1);
    assert_eq!(stopped_waiter.await.unwrap(), None);
    let after_stop = call_error(
        &server,
        "groups.approve",
        json!({
            "room_id": "room-approval",
            "member_id": "tester",
            "task_id": "task-approval",
            "execution_generation": 1,
            "choice": "deny",
            "request_id": "req-approval-2"
        }),
    )
    .await;
    assert_eq!(after_stop["data"]["reason"], "room_approval_not_pending");
}

#[tokio::test]
async fn groups_replicate_state_promote_and_demote_roundtrip() {
    let (_dir, root) = temp_root();
    let server = RpcServer::with_profile_backend(root.clone());
    let capabilities = call(&server, "groups.capabilities", json!({})).await;
    let local_gateway = capabilities["authority_gateway_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let page = json!({
        "authority": {"gateway_id": "peer-gw", "epoch": 1},
        "events": [
            {
                "seq": 1, "event_id": "u1", "kind": "message.user",
                "actor": {"kind": "user", "id": "desktop"},
                "payload": {"thread_id": "t1", "text": "hello replica"}
            }
        ],
        "latest_seq": 1
    });
    let replicated = call(
        &server,
        "groups.replicate",
        json!({
            "room_id": "replica-room",
            "room_name": "Replica room",
            "members": [{"member_id": "ada", "profile": "tester", "handle": "ada"}],
            "page": page
        }),
    )
    .await;
    assert_eq!(replicated["authority"]["gateway_id"], "peer-gw");
    assert_eq!(replicated["authority"]["epoch"], 1);
    assert_eq!(replicated["latest_seq"], 1);
    let state = call(
        &server,
        "groups.replica_state",
        json!({"room_id": "replica-room", "include_events": true}),
    )
    .await;
    assert_eq!(state["event_count"], 1);
    assert_eq!(state["events"][0]["event_id"], "u1");
    // Missing replica fails closed.
    let missing = call_error(
        &server,
        "groups.replica_state",
        json!({"room_id": "no-such-replica"}),
    )
    .await;
    assert_eq!(missing["code"], 4000);

    let promoted = call(
        &server,
        "groups.promote",
        json!({
            "room_id": "replica-room",
            "reason": "authority-unreachable",
            "event_id": "claim-replica-1"
        }),
    )
    .await;
    assert_eq!(promoted["room"]["authority_gateway_id"], local_gateway);
    assert_eq!(promoted["room"]["authority_epoch"], 2);
    assert_eq!(promoted["claim_event"]["kind"], "authority.claimed");
    assert_eq!(promoted["claim_event"]["seq"], 2);
    let log = call(&server, "groups.log", json!({"room_id": "replica-room"})).await;
    assert_eq!(log["events"].as_array().unwrap().len(), 2);
    assert_eq!(log["events"][0]["kind"], "message.user");

    // A returning stale authority observes a newer epoch and appends authority.lost.
    let demoted = call(
        &server,
        "groups.demote",
        json!({
            "room_id": "replica-room",
            "observed_gateway_id": "peer-gw",
            "observed_epoch": 5
        }),
    )
    .await;
    assert_eq!(demoted["room"]["authority_gateway_id"], "peer-gw");
    assert_eq!(demoted["room"]["authority_epoch"], 5);
    let log = call(&server, "groups.log", json!({"room_id": "replica-room"})).await;
    assert_eq!(log["events"].as_array().unwrap().len(), 3);
    assert_eq!(log["events"][2]["kind"], "authority.lost");
    assert_eq!(log["events"][2]["authority_epoch"], 5);
}
