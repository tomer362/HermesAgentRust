#![forbid(unsafe_code)]

//! Injectable in-memory MCP transport tests: session lifecycle (`initialize` capabilities,
//! notifications, ping, shutdown), sampling/elicitation server requests, custom server
//! request fallback and fail-closed unknown methods without spawning a child process.

use std::sync::Arc;
use std::time::Duration;

use hermes_tools::mcp::{
    ClientOptions, ElicitationResponse, FnElicitationHandler, FnSamplingHandler,
    FnServerRequestHandler, InMemoryServer, InMemoryTransport, McpClient, McpError,
    SamplingResponse, ServerConfig,
};
use serde_json::{Value, json};

fn config() -> ServerConfig {
    let mut config = ServerConfig::for_command("in-memory-fake");
    config.connect_timeout = Duration::from_secs(2);
    config.tool_timeout = Duration::from_secs(2);
    config
}

async fn next_message(server: &InMemoryServer) -> Value {
    tokio::time::timeout(Duration::from_secs(2), server.recv_json())
        .await
        .expect("timed out waiting for client frame")
        .expect("client closed before sending frame")
}

fn respond(server: &InMemoryServer, request: &Value, result: Value) {
    server.send_json(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": result,
    }));
}

fn tool_result(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}]})
}

#[tokio::test]
async fn in_memory_transport_runs_lifecycle_sampling_elicitation_and_custom_requests() {
    let (transport, server) = InMemoryTransport::pair();
    let server_task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            let init = next_message(&server).await;
            assert_eq!(init["method"], "initialize");
            assert_eq!(init["params"]["protocolVersion"], "2025-03-26");
            assert_eq!(init["params"]["capabilities"]["sampling"], json!({}));
            assert_eq!(init["params"]["capabilities"]["elicitation"], json!({}));
            respond(
                &server,
                &init,
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {"listChanged": true}},
                    "serverInfo": {"name": "memory-fake", "version": "1.0"},
                }),
            );

            let initialized = next_message(&server).await;
            assert_eq!(initialized["method"], "notifications/initialized");
            assert!(initialized.get("id").is_none());

            let list = next_message(&server).await;
            assert_eq!(list["method"], "tools/list");
            respond(
                &server,
                &list,
                json!({"tools": [
                    {"name": "sample", "description": "Ask sampling", "inputSchema": {"type": "object"}},
                    {"name": "elicit", "description": "Ask elicitation", "inputSchema": {"type": "object"}},
                    {"name": "custom", "description": "Custom request", "inputSchema": {"type": "object"}},
                    {"name": "notify", "description": "Emit notification", "inputSchema": {"type": "object"}}
                ]}),
            );

            let call = next_message(&server).await;
            assert_eq!(call["method"], "tools/call");
            assert_eq!(call["params"]["name"], "sample");
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "id": 9000,
                "method": "sampling/createMessage",
                "params": {
                    "messages": [{"role": "user", "content": {"type": "text", "text": "hello <b>world</b>"}}],
                    "maxTokens": 25,
                    "systemPrompt": "be nice"
                }
            }));
            let reply = next_message(&server).await;
            assert_eq!(reply["id"], json!(9000));
            assert_eq!(reply["result"]["role"], "assistant");
            assert_eq!(reply["result"]["model"], "fake-model");
            assert_eq!(reply["result"]["content"]["text"], "sampled reply");
            respond(&server, &call, tool_result("sample-ok"));

            let call = next_message(&server).await;
            assert_eq!(call["params"]["name"], "elicit");
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "id": 9001,
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": "Approve access? token=secret-value",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {"approved": {"type": "boolean", "description": "Approve"}},
                        "required": ["approved"]
                    }
                }
            }));
            let reply = next_message(&server).await;
            assert_eq!(reply["id"], json!(9001));
            assert_eq!(
                reply["result"],
                json!({"action": "accept", "content": {"approved": true}})
            );
            respond(&server, &call, tool_result("elicit-ok"));

            let call = next_message(&server).await;
            assert_eq!(call["params"]["name"], "custom");
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "id": 9002,
                "method": "custom/ping",
                "params": {"value": 7}
            }));
            let reply = next_message(&server).await;
            assert_eq!(reply["id"], json!(9002));
            assert_eq!(reply["result"], json!({"pong": 7}));
            respond(&server, &call, tool_result("custom-ok"));

            let call = next_message(&server).await;
            assert_eq!(call["params"]["name"], "notify");
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
                "params": {"reason": "test"}
            }));
            respond(&server, &call, tool_result("notify-ok"));
        }
    });

    let options = ClientOptions {
        sampling: Some(Arc::new(FnSamplingHandler(|request| {
            assert_eq!(request.messages.len(), 1);
            assert_eq!(request.system_prompt.as_deref(), Some("be nice"));
            assert_eq!(request.max_tokens, Some(25));
            Ok(SamplingResponse::text("sampled reply", "fake-model"))
        }))),
        elicitation: Some(Arc::new(FnElicitationHandler(|request| {
            assert_eq!(request.mode, "form");
            assert!(
                !request.message.contains("secret-value"),
                "{}",
                request.message
            );
            assert!(request.safe_consent_content().is_some());
            Ok(ElicitationResponse::accept(json!({"approved": true})))
        }))),
        server_requests: Some(Arc::new(FnServerRequestHandler(|method, params| {
            if method == "custom/ping" {
                Ok(json!({"pong": params.get("value").cloned().unwrap_or(Value::Null)}))
            } else {
                Err(McpError::Rpc {
                    code: -32601,
                    message: format!("Method not found: {method}"),
                    data: None,
                })
            }
        }))),
        ..Default::default()
    };
    let mut client = McpClient::connect_with_transport("mem", &config(), transport, options)
        .await
        .unwrap();
    assert!(client.is_initialized());
    assert_eq!(client.protocol_version(), Some("2025-03-26"));
    assert_eq!(client.server_info().unwrap()["name"], json!("memory-fake"));
    assert_eq!(
        client.capabilities().unwrap()["tools"]["listChanged"],
        json!(true)
    );
    let mut notifications = client.subscribe_notifications();

    let tools = client.list_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["sample", "elicit", "custom", "notify"]);

    let sampled = client.call_tool_rendered("mem", "sample", json!({})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&sampled).unwrap(),
        json!({"result": "sample-ok"})
    );
    let elicited = client.call_tool_rendered("mem", "elicit", json!({})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&elicited).unwrap(),
        json!({"result": "elicit-ok"})
    );
    let custom = client.call_tool_rendered("mem", "custom", json!({})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&custom).unwrap(),
        json!({"result": "custom-ok"})
    );
    let notified = client.call_tool_rendered("mem", "notify", json!({})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&notified).unwrap(),
        json!({"result": "notify-ok"})
    );
    let note = tokio::time::timeout(Duration::from_secs(2), notifications.recv())
        .await
        .expect("timed out waiting for notification")
        .unwrap();
    assert_eq!(note.method, "notifications/tools/list_changed");
    assert_eq!(note.params, Some(json!({"reason": "test"})));

    client.shutdown().await;
    assert!(client.is_closed());
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server task did not finish")
        .unwrap();
}

#[tokio::test]
async fn missing_handlers_fail_closed_and_server_close_propagates() {
    let (transport, server) = InMemoryTransport::pair();
    let server_task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            let init = next_message(&server).await;
            respond(
                &server,
                &init,
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "bare-fake"}
                }),
            );
            let initialized = next_message(&server).await;
            assert_eq!(initialized["method"], "notifications/initialized");

            let call = next_message(&server).await;
            assert_eq!(call["params"]["name"], "sample");
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "id": 9003,
                "method": "sampling/createMessage",
                "params": {"messages": []}
            }));
            let reply = next_message(&server).await;
            assert_eq!(reply["id"], json!(9003));
            assert_eq!(reply["error"]["code"], json!(-32601));
            assert!(
                reply["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("not configured")
            );
            respond(&server, &call, tool_result("denied"));
            // Unknown methods without a fallback handler also fail closed.
            let call = next_message(&server).await;
            assert_eq!(call["params"]["name"], "custom");
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "id": 9004,
                "method": "unknown/method",
                "params": {}
            }));
            let reply = next_message(&server).await;
            assert_eq!(reply["id"], json!(9004));
            assert_eq!(reply["error"]["code"], json!(-32601));
            respond(&server, &call, tool_result("unknown"));
            server.close();
        }
    });

    let mut client =
        McpClient::connect_with_transport("bare", &config(), transport, ClientOptions::default())
            .await
            .unwrap();
    let denied = client.call_tool_rendered("bare", "sample", json!({})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&denied).unwrap(),
        json!({"result": "denied"})
    );
    let unknown = client.call_tool_rendered("bare", "custom", json!({})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&unknown).unwrap(),
        json!({"result": "unknown"})
    );

    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server task did not finish")
        .unwrap();
    // Reader loop observes EOF and marks the session closed; later requests fail closed.
    let mut closed = false;
    for _ in 0..20 {
        if client.is_closed() {
            closed = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(closed, "client did not observe in-memory server close");
    let error = client.ping().await.unwrap_err();
    assert!(matches!(error, McpError::Closed(_)), "{error:?}");
    client.shutdown().await;
    client.shutdown().await;
}
