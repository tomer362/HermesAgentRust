#![forbid(unsafe_code)]

//! RPC/UI seam for host-answered server-initiated MCP requests:
//! `mcp.interactive.pending`, `mcp.interactive.respond`, `mcp.interactive.cancel`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hermes_rpc::RpcServer;
use hermes_tools::mcp::{
    ElicitationHandler, ElicitationRequest, HostElicitationHandler, HostSamplingHandler,
    SamplingHandler, SamplingRequest,
};
use serde_json::{Value, json};

async fn request(server: &RpcServer, id: u64, method: &str, params: Value) -> Value {
    server
        .dispatch(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await
        .expect("rpc response")
}

async fn result(server: &RpcServer, id: u64, method: &str, params: Value) -> Value {
    let response = request(server, id, method, params).await;
    assert!(
        response.get("error").is_none(),
        "{method} failed: {response}"
    );
    response["result"].clone()
}

async fn error(server: &RpcServer, id: u64, method: &str, params: Value) -> Value {
    let response = request(server, id, method, params).await;
    response
        .get("error")
        .cloned()
        .unwrap_or_else(|| panic!("{method} unexpectedly succeeded: {response}"))
}

fn fixture(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("fixture.json");
    std::fs::write(&path, r#"[{"reply": {"type": "text", "chunks": ["ok"]}}]"#).unwrap();
    path
}

#[tokio::test]
async fn mcp_interactive_rpc_pending_respond_cancel_and_unknown_params() {
    let dir = tempfile::tempdir().unwrap();
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture(&dir));
    let host = server.mcp_host();

    let pending = result(&server, 1, "mcp.interactive.pending", json!({})).await;
    assert_eq!(pending["count"], json!(0));
    assert!(pending["requests"].as_array().unwrap().is_empty());

    let handler = HostSamplingHandler::new("srv", Arc::clone(&host));
    let task = tokio::spawn(async move {
        handler
            .create_message(SamplingRequest::from_params(&json!({
                "messages": [{"role": "user", "content": {"type": "text", "text": "hi"}}],
                "maxTokens": 12,
                "systemPrompt": "be brief"
            })))
            .await
    });
    assert!(
        host.wait_for_pending(1, Duration::from_secs(2)).await,
        "host request never became pending"
    );
    let pending = result(
        &server,
        2,
        "mcp.interactive.pending",
        json!({"server": "srv"}),
    )
    .await;
    let requests = pending["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(pending["count"], json!(1));
    assert_eq!(requests[0]["server"], json!("srv"));
    assert_eq!(requests[0]["method"], json!("sampling/createMessage"));
    assert_eq!(requests[0]["params"]["maxTokens"], json!(12));
    assert_eq!(requests[0]["params"]["systemPrompt"], json!("be brief"));
    let id = requests[0]["id"].as_str().unwrap().to_owned();
    let other = result(
        &server,
        3,
        "mcp.interactive.pending",
        json!({"server": "other"}),
    )
    .await;
    assert_eq!(other["count"], json!(0));

    let bad = error(
        &server,
        4,
        "mcp.interactive.pending",
        json!({"bogus": true}),
    )
    .await;
    assert_eq!(bad["code"], json!(4000));

    // Invalid answers fail closed but leave the pending request available for a retry.
    let invalid = error(
        &server,
        5,
        "mcp.interactive.respond",
        json!({"id": id, "result": {"role": "assistant", "content": {"type": "bogus"}, "model": "m"}}),
    )
    .await;
    assert_eq!(invalid["code"], json!(4001));
    let non_object = error(
        &server,
        6,
        "mcp.interactive.respond",
        json!({"id": id, "result": "nope"}),
    )
    .await;
    assert_eq!(non_object["code"], json!(4001));
    assert_eq!(host.pending_count(), 1);

    let responded = result(
        &server,
        7,
        "mcp.interactive.respond",
        json!({
            "id": id,
            "result": {
                "role": "assistant",
                "content": {"type": "text", "text": "answer"},
                "model": "m",
                "stopReason": "endTurn"
            }
        }),
    )
    .await;
    assert_eq!(responded["ok"], json!(true));
    let response = task.await.unwrap().unwrap();
    assert_eq!(response.content["text"], json!("answer"));
    assert_eq!(host.pending_count(), 0);

    let missing = error(
        &server,
        8,
        "mcp.interactive.respond",
        json!({"id": "missing", "result": {"action": "decline"}}),
    )
    .await;
    assert_eq!(missing["code"], json!(4001));

    let handler = HostElicitationHandler::new("srv2", Arc::clone(&host));
    let task = tokio::spawn(async move {
        handler
            .elicit(ElicitationRequest::from_params(&json!({
                "mode": "form",
                "message": "Approve?",
                "requestedSchema": {
                    "type": "object",
                    "properties": {"approved": {"type": "boolean"}},
                    "required": ["approved"]
                }
            })))
            .await
    });
    assert!(host.wait_for_pending(1, Duration::from_secs(2)).await);
    let pending = result(&server, 9, "mcp.interactive.pending", json!({})).await;
    let entry = &pending["requests"][0];
    assert_eq!(entry["method"], json!("elicitation/create"));
    let id = entry["id"].as_str().unwrap().to_owned();
    let invalid = error(
        &server,
        10,
        "mcp.interactive.respond",
        json!({"id": id, "result": {"action": "accept", "content": {}}}),
    )
    .await;
    assert_eq!(invalid["code"], json!(4001));
    assert_eq!(host.pending_count(), 1);
    let cancelled = result(&server, 11, "mcp.interactive.cancel", json!({"id": id})).await;
    assert_eq!(cancelled["cancelled"], json!(true));
    assert!(task.await.unwrap().is_err());
    let again = result(&server, 12, "mcp.interactive.cancel", json!({"id": id})).await;
    assert_eq!(again["cancelled"], json!(false));
    let missing = error(&server, 13, "mcp.interactive.cancel", json!({})).await;
    assert_eq!(missing["code"], json!(4001));
    let extra = error(
        &server,
        14,
        "mcp.interactive.cancel",
        json!({"id": "x", "bogus": 1}),
    )
    .await;
    assert_eq!(extra["code"], json!(4000));
}
