#![forbid(unsafe_code)]

//! MCP event subscription lifecycle edges over an in-memory transport: a route removed while
//! events/subscribe is in flight never gets a durable grant and releases the granted
//! subscription; refresh passes do the same and leave no state behind.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hermes_tools::mcp::{
    ClientOptions, FnEventsConsent, InMemoryServer, InMemoryTransport, McpClient, ServerConfig,
    UtilityKind, refresh_server_subscriptions, route_name,
};
use serde_json::{Value, json};

fn event_config(home: &Path) -> ServerConfig {
    let mut config = ServerConfig::for_command("in-memory");
    config.hermes_home = Some(home.to_path_buf());
    config.connect_timeout = Duration::from_secs(2);
    config.tool_timeout = Duration::from_secs(2);
    config
}

fn write_webhook_config(home: &Path) {
    std::fs::write(
        home.join("config.yaml"),
        "platforms:\n  webhook:\n    enabled: true\n    extra:\n      public_url: https://hermes.example.com/\n",
    )
    .unwrap();
}

fn respond(server: &InMemoryServer, request: &Value, result: Value) {
    server.send_json(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": result
    }));
}

async fn recv_json(server: &InMemoryServer) -> Value {
    tokio::time::timeout(Duration::from_secs(3), server.recv_json())
        .await
        .expect("timed out waiting for client request")
        .expect("client closed before sending request")
}

async fn handshake(server: &InMemoryServer) {
    let init = recv_json(server).await;
    assert_eq!(init["method"], "initialize");
    respond(
        server,
        &init,
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "events-fake"}
        }),
    );
    let initialized = recv_json(server).await;
    assert_eq!(initialized["method"], "notifications/initialized");
}

fn consent_options() -> ClientOptions {
    ClientOptions {
        events_consent: Some(Arc::new(FnEventsConsent(|_| true))),
        ..Default::default()
    }
}

#[tokio::test]
async fn subscribe_route_removed_in_flight_releases_grant_without_state() {
    let home = tempfile::tempdir().unwrap();
    write_webhook_config(home.path());
    let (transport, server) = InMemoryTransport::pair();
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_server = Arc::clone(&seen);
    let home_path = home.path().to_path_buf();
    let task = tokio::spawn(async move {
        handshake(&server).await;
        loop {
            let Some(message) = server.recv_json().await else {
                break;
            };
            let Some(method) = message.get("method").and_then(Value::as_str) else {
                continue;
            };
            match method {
                "events/subscribe" => {
                    seen_server.lock().unwrap().push(message.clone());
                    // Another process unsubscribes while the request is in flight.
                    std::fs::write(home_path.join("webhook_subscriptions.json"), "{}").unwrap();
                    respond(
                        &server,
                        &message,
                        json!({"id": "sub_1", "refreshBefore": "2030-01-01T00:00:00Z"}),
                    );
                }
                "events/unsubscribe" => {
                    seen_server.lock().unwrap().push(message.clone());
                    respond(&server, &message, json!({}));
                    break;
                }
                "ping" => respond(&server, &message, json!({})),
                _ => {
                    if message.get("id").is_some() {
                        server.send_json(&json!({
                            "jsonrpc": "2.0",
                            "id": message["id"],
                            "error": {"code": -32601, "message": "Method not found"}
                        }));
                    }
                }
            }
        }
    });
    let client = McpClient::connect_with_transport(
        "events",
        &event_config(home.path()),
        transport,
        consent_options(),
    )
    .await
    .unwrap();
    let args = json!({"name": "feed.created", "arguments": {"b": 2, "a": 1}});
    let rendered = client
        .call_utility_rendered("events", UtilityKind::SubscribeEvent, args)
        .await;
    assert!(
        rendered.contains("removed while it was being made"),
        "{rendered}"
    );
    let route = route_name("events", "feed.created", &json!({"a": 1, "b": 2}));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0]["method"], json!("events/subscribe"));
        assert_eq!(seen[1]["method"], json!("events/unsubscribe"));
        assert_eq!(
            seen[1]["params"]["delivery"]["url"],
            json!(format!("https://hermes.example.com/webhooks/{route}"))
        );
        assert_eq!(
            seen[1]["params"]["name"],
            json!("feed.created"),
            "release must use the route's stored event contract"
        );
    }
    let state = std::fs::read_to_string(home.path().join("mcp_event_subscriptions.json"))
        .unwrap_or_default();
    assert!(!state.contains(&route), "{state}");
    let routes = std::fs::read_to_string(home.path().join("webhook_subscriptions.json")).unwrap();
    assert_eq!(routes.trim(), "{}");
    let mut client = client;
    client.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
}

#[tokio::test]
async fn refresh_route_removed_in_flight_releases_grant_and_leaves_no_failures() {
    let home = tempfile::tempdir().unwrap();
    write_webhook_config(home.path());
    let route = "mcp-events-feed";
    std::fs::write(
        home.path().join("webhook_subscriptions.json"),
        json!({
            route: {
                "description": "MCP event feed.created from events",
                "secret": "whsec_test",
                "prompt": "Event {eventId}",
                "deliver": "log",
                "mcp_event": {"server": "events", "name": "feed.created", "arguments": {}}
            }
        })
        .to_string(),
    )
    .unwrap();
    let (transport, server) = InMemoryTransport::pair();
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_server = Arc::clone(&seen);
    let home_path = home.path().to_path_buf();
    let task = tokio::spawn(async move {
        handshake(&server).await;
        loop {
            let Some(message) = server.recv_json().await else {
                break;
            };
            let Some(method) = message.get("method").and_then(Value::as_str) else {
                continue;
            };
            match method {
                "events/subscribe" => {
                    seen_server.lock().unwrap().push(message.clone());
                    std::fs::write(home_path.join("webhook_subscriptions.json"), "{}").unwrap();
                    respond(
                        &server,
                        &message,
                        json!({"id": "sub_1", "refreshBefore": "2030-01-01T00:00:00Z"}),
                    );
                }
                "events/unsubscribe" => {
                    seen_server.lock().unwrap().push(message.clone());
                    respond(&server, &message, json!({}));
                    break;
                }
                "ping" => respond(&server, &message, json!({})),
                _ => {
                    if message.get("id").is_some() {
                        server.send_json(&json!({
                            "jsonrpc": "2.0",
                            "id": message["id"],
                            "error": {"code": -32601, "message": "Method not found"}
                        }));
                    }
                }
            }
        }
    });
    let client = McpClient::connect_with_transport(
        "events",
        &event_config(home.path()),
        transport,
        ClientOptions::default(),
    )
    .await
    .unwrap();
    let mut failures = BTreeMap::new();
    let next_due = refresh_server_subscriptions(
        &client,
        "events",
        home.path(),
        Some("https://hermes.example.com"),
        true,
        &mut failures,
        1000.0,
    )
    .await;
    assert!(next_due.is_infinite(), "{next_due}");
    assert!(failures.is_empty(), "{failures:?}");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0]["method"], json!("events/subscribe"));
        assert_eq!(seen[1]["method"], json!("events/unsubscribe"));
        assert_eq!(
            seen[1]["params"]["delivery"]["url"],
            json!(format!("https://hermes.example.com/webhooks/{route}"))
        );
        assert_eq!(seen[1]["params"]["name"], json!("feed.created"));
    }
    let state = std::fs::read_to_string(home.path().join("mcp_event_subscriptions.json"))
        .unwrap_or_default();
    assert!(!state.contains(route), "{state}");
    let mut client = client;
    client.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
}
