#![forbid(unsafe_code)]

//! Bounded TTL prompt/resource response cache: cache hits avoid duplicate requests, prompt
//! arguments are canonicalized, TTL expiry uses an injected clock, and resource/prompt
//! notifications, subscriptions and shutdown invalidate the affected entries.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use hermes_tools::mcp::{
    ClientOptions, InMemoryServer, InMemoryTransport, McpClient, McpResponseCache,
    MemoryResponseCache, ResponseCacheConfig, ServerConfig, parse_servers,
};
use serde_json::{Value, json};

fn config() -> ServerConfig {
    let mut config = ServerConfig::for_command("in-memory-response-cache");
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

async fn expect_notification(
    notifications: &mut tokio::sync::broadcast::Receiver<hermes_tools::mcp::McpNotification>,
    method: &str,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for {method}");
        let note = tokio::time::timeout(remaining, notifications.recv())
            .await
            .expect("timed out waiting for notification")
            .unwrap();
        if note.method == method {
            return;
        }
    }
}

#[tokio::test]
async fn response_cache_hits_ttl_notifications_and_subscription_invalidation() {
    let resource_calls = Arc::new(AtomicUsize::new(0));
    let prompt_calls = Arc::new(AtomicUsize::new(0));
    let (transport, server) = InMemoryTransport::pair();
    let server_task = tokio::spawn({
        let server = Arc::clone(&server);
        let resource_calls = Arc::clone(&resource_calls);
        let prompt_calls = Arc::clone(&prompt_calls);
        async move {
            let init = next_message(&server).await;
            assert_eq!(init["method"], "initialize");
            respond(
                &server,
                &init,
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {
                        "resources": {"listChanged": true, "subscribe": true},
                        "prompts": {"listChanged": true}
                    },
                    "serverInfo": {"name": "cache-fake"}
                }),
            );
            let initialized = next_message(&server).await;
            assert_eq!(initialized["method"], "notifications/initialized");
            while let Some(message) = server.recv_json().await {
                let method = message["method"].as_str().unwrap_or("");
                match method {
                    "resources/read" => {
                        let call = resource_calls.fetch_add(1, Ordering::SeqCst) + 1;
                        let uri = message["params"]["uri"].as_str().unwrap_or("");
                        respond(
                            &server,
                            &message,
                            json!({"contents": [{"uri": uri, "text": format!("resource-{uri}-{call}")}]}),
                        );
                    }
                    "prompts/get" => {
                        let call = prompt_calls.fetch_add(1, Ordering::SeqCst) + 1;
                        let name = message["params"]["name"].as_str().unwrap_or("");
                        respond(
                            &server,
                            &message,
                            json!({
                                "description": "cached prompt",
                                "messages": [{
                                    "role": "user",
                                    "content": {"type": "text", "text": format!("prompt-{name}-{call}")}
                                }]
                            }),
                        );
                    }
                    "resources/subscribe" | "resources/unsubscribe" => {
                        respond(&server, &message, json!({}));
                    }
                    _ => {}
                }
            }
        }
    });

    let clock_ms = Arc::new(AtomicU64::new(100_000));
    let cache = Arc::new(MemoryResponseCache::with_clock(
        ResponseCacheConfig {
            ttl_secs: 5.0,
            max_entries: 8,
            max_value_chars: 4096,
        },
        {
            let clock_ms = Arc::clone(&clock_ms);
            Arc::new(move || clock_ms.load(Ordering::SeqCst) as f64 / 1000.0)
        },
    ));
    let options = ClientOptions {
        response_cache: Some(Arc::clone(&cache) as Arc<dyn McpResponseCache>),
        ..Default::default()
    };
    let mut client = McpClient::connect_with_transport("mem", &config(), transport, options)
        .await
        .unwrap();
    let mut notifications = client.subscribe_notifications();

    let first = client.read_resource("file:///a").await.unwrap();
    assert_eq!(
        first.render_for_model("mem"),
        json!({"result": "resource-file:///a-1"}).to_string()
    );
    let cached = client.read_resource("file:///a").await.unwrap();
    assert_eq!(
        cached.render_for_model("mem"),
        json!({"result": "resource-file:///a-1"}).to_string()
    );
    assert_eq!(resource_calls.load(Ordering::SeqCst), 1);
    let other = client.read_resource("file:///b").await.unwrap();
    assert_eq!(
        other.render_for_model("mem"),
        json!({"result": "resource-file:///b-2"}).to_string()
    );
    assert_eq!(resource_calls.load(Ordering::SeqCst), 2);
    assert_eq!(cache.len(), 2);

    // Prompt arguments are canonicalized when keying the cache.
    let first_prompt = client
        .get_prompt("greet", json!({"b": 2, "a": 1}))
        .await
        .unwrap();
    let cached_prompt = client
        .get_prompt("greet", json!({"a": 1, "b": 2}))
        .await
        .unwrap();
    assert_eq!(first_prompt, cached_prompt);
    assert_eq!(prompt_calls.load(Ordering::SeqCst), 1);
    let other_prompt = client.get_prompt("greet", json!({"a": 1})).await.unwrap();
    assert_ne!(first_prompt, other_prompt);
    assert_eq!(prompt_calls.load(Ordering::SeqCst), 2);
    assert_eq!(cache.len(), 4);

    // resources/updated invalidates exactly its URI.
    server.send_json(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/resources/updated",
        "params": {"uri": "file:///a"}
    }));
    expect_notification(&mut notifications, "notifications/resources/updated").await;
    let after_update = client.read_resource("file:///a").await.unwrap();
    assert_eq!(
        after_update.render_for_model("mem"),
        json!({"result": "resource-file:///a-3"}).to_string()
    );
    assert_eq!(resource_calls.load(Ordering::SeqCst), 3);
    // The updated notification did not clear unrelated prompt entries.
    let prompt_after_update = client.get_prompt("greet", json!({"a": 1})).await.unwrap();
    assert_eq!(prompt_after_update, other_prompt);

    // Subscribing invalidates the subscription URI; list_changed invalidates the whole family.
    let _ = client.read_resource("file:///b").await.unwrap();
    let before_subscribe = resource_calls.load(Ordering::SeqCst);
    client.subscribe_resource("file:///b").await.unwrap();
    let _ = client.read_resource("file:///b").await.unwrap();
    assert_eq!(resource_calls.load(Ordering::SeqCst), before_subscribe + 1);

    server.send_json(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/resources/list_changed"
    }));
    expect_notification(&mut notifications, "notifications/resources/list_changed").await;
    let before_list = resource_calls.load(Ordering::SeqCst);
    let _ = client.read_resource("file:///a").await.unwrap();
    assert_eq!(resource_calls.load(Ordering::SeqCst), before_list + 1);
    // Prompts survive a resources/list_changed notification.
    assert_eq!(
        client.get_prompt("greet", json!({"a": 1})).await.unwrap(),
        other_prompt
    );

    server.send_json(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/prompts/list_changed"
    }));
    expect_notification(&mut notifications, "notifications/prompts/list_changed").await;
    let before_prompts = prompt_calls.load(Ordering::SeqCst);
    let _ = client.get_prompt("greet", json!({"a": 1})).await.unwrap();
    assert_eq!(prompt_calls.load(Ordering::SeqCst), before_prompts + 1);

    // An updated notification with a missing URI invalidates resources conservatively.
    server.send_json(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/resources/updated",
        "params": {}
    }));
    expect_notification(&mut notifications, "notifications/resources/updated").await;
    let before_malformed = resource_calls.load(Ordering::SeqCst);
    let _ = client.read_resource("file:///a").await.unwrap();
    assert_eq!(resource_calls.load(Ordering::SeqCst), before_malformed + 1);

    // TTL expiry advances with the injected clock (no real sleeps).
    let before_expiry_resources = resource_calls.load(Ordering::SeqCst);
    let before_expiry_prompts = prompt_calls.load(Ordering::SeqCst);
    clock_ms.store(200_000, Ordering::SeqCst);
    let _ = client.read_resource("file:///a").await.unwrap();
    let _ = client.get_prompt("greet", json!({"a": 1})).await.unwrap();
    assert_eq!(
        resource_calls.load(Ordering::SeqCst),
        before_expiry_resources + 1
    );
    assert_eq!(
        prompt_calls.load(Ordering::SeqCst),
        before_expiry_prompts + 1
    );

    // Shutdown clears the cache.
    client.shutdown().await;
    assert!(cache.is_empty());
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server task did not finish");
}

#[test]
fn config_parses_opt_in_response_cache_flag_default_off() {
    let servers = parse_servers(
        "mcp_servers:\n  cached:\n    command: fake\n    response_cache: true\n  defaulted:\n    command: fake\n",
    );
    assert!(servers["cached"].response_cache);
    assert!(!servers["defaulted"].response_cache);
}
