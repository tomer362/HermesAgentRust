#![forbid(unsafe_code)]

//! Durable prompt/resource response cache integration: client cache hits avoid repeat
//! `resources/read` / `prompts/get` round trips, notifications invalidate the matching entries,
//! and the file cache persists across client instances with TTL/fingerprint checks.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hermes_tools::mcp::{
    ClientOptions, FileResponseCache, FrameTransport, InMemoryServer, InMemoryTransport, McpClient,
    ServerConfig,
};
use serde_json::{Value, json};

fn config(home: &Path) -> ServerConfig {
    let mut config = ServerConfig::for_command("in-memory-response-cache");
    config.hermes_home = Some(home.to_path_buf());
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

fn spawn_server(
    reads: Arc<AtomicUsize>,
    prompts: Arc<AtomicUsize>,
) -> (
    Arc<dyn FrameTransport>,
    Arc<InMemoryServer>,
    tokio::task::JoinHandle<()>,
) {
    let (transport, server) = InMemoryTransport::pair();
    let task_server = Arc::clone(&server);
    let task = tokio::spawn(async move {
        let init = next_message(&task_server).await;
        assert_eq!(init["method"], "initialize");
        respond(
            &task_server,
            &init,
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}, "resources": {}, "prompts": {}},
                "serverInfo": {"name": "response-cache-fake", "version": "1.0"}
            }),
        );
        let initialized = next_message(&task_server).await;
        assert_eq!(initialized["method"], "notifications/initialized");
        loop {
            let Some(message) = task_server.recv_json().await else {
                break;
            };
            match message.get("method").and_then(Value::as_str) {
                Some("resources/read") => {
                    let count = reads.fetch_add(1, Ordering::SeqCst) + 1;
                    let uri = message["params"]["uri"].as_str().unwrap_or("");
                    respond(
                        &task_server,
                        &message,
                        json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": "text/plain",
                                "text": format!("read-{count}")
                            }]
                        }),
                    );
                }
                Some("prompts/get") => {
                    let count = prompts.fetch_add(1, Ordering::SeqCst) + 1;
                    respond(
                        &task_server,
                        &message,
                        json!({
                            "description": format!("prompt-{count}"),
                            "messages": [{
                                "role": "user",
                                "content": {"type": "text", "text": format!("hello-{count}")}
                            }]
                        }),
                    );
                }
                _ => {}
            }
        }
    });
    (transport, server, task)
}

async fn await_notification(
    client: &McpClient,
    server: &InMemoryServer,
    method: &str,
    params: Option<Value>,
) {
    let mut receiver = client.subscribe_notifications();
    server.send_json(&json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params.unwrap_or(Value::Null),
    }));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for {method}");
        let notification = tokio::time::timeout(remaining, receiver.recv())
            .await
            .expect("timed out")
            .expect("notification channel closed");
        if notification.method == method {
            return;
        }
    }
}

#[tokio::test]
async fn client_caches_resources_and_prompts_and_invalidates_on_notifications() {
    let home = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let prompts = Arc::new(AtomicUsize::new(0));
    let (transport, server, task) = spawn_server(reads.clone(), prompts.clone());
    let cache = Arc::new(FileResponseCache::new(home.path()));
    let options = ClientOptions {
        response_cache: Some(cache.clone()),
        ..Default::default()
    };
    let mut client =
        McpClient::connect_with_transport("cache", &config(home.path()), transport, options)
            .await
            .unwrap();

    let first = client.read_resource("file://a").await.unwrap();
    assert_eq!(first.contents[0]["text"], json!("read-1"));
    let second = client.read_resource("file://a").await.unwrap();
    assert_eq!(second.contents[0]["text"], json!("read-1"));
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert!(
        cache.cache_path().is_file(),
        "response cache should persist to the profile cache directory"
    );

    // A resource update only invalidates its URI.
    let other = client.read_resource("file://b").await.unwrap();
    assert_eq!(other.contents[0]["text"], json!("read-2"));
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    await_notification(
        &client,
        &server,
        "notifications/resources/updated",
        Some(json!({"uri": "file://a"})),
    )
    .await;
    // file://b is still cached.
    let cached_other = client.read_resource("file://b").await.unwrap();
    assert_eq!(cached_other.contents[0]["text"], json!("read-2"));
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    let refreshed = client.read_resource("file://a").await.unwrap();
    assert_eq!(refreshed.contents[0]["text"], json!("read-3"));
    assert_eq!(reads.load(Ordering::SeqCst), 3);

    // resources/list_changed clears every resource response but not prompts.
    let prompt_first = client.get_prompt("greet", json!({})).await.unwrap();
    assert_eq!(prompt_first.description.as_deref(), Some("prompt-1"));
    let prompt_second = client.get_prompt("greet", json!({})).await.unwrap();
    assert_eq!(prompt_second.description.as_deref(), Some("prompt-1"));
    assert_eq!(prompts.load(Ordering::SeqCst), 1);
    await_notification(
        &client,
        &server,
        "notifications/resources/list_changed",
        None,
    )
    .await;
    let after_list = client.read_resource("file://b").await.unwrap();
    assert_eq!(after_list.contents[0]["text"], json!("read-4"));
    assert_eq!(reads.load(Ordering::SeqCst), 4);
    let prompt_still_cached = client.get_prompt("greet", json!({})).await.unwrap();
    assert_eq!(prompt_still_cached.description.as_deref(), Some("prompt-1"));
    assert_eq!(prompts.load(Ordering::SeqCst), 1);

    // prompts/list_changed clears prompt responses.
    await_notification(&client, &server, "notifications/prompts/list_changed", None).await;
    let prompt_refreshed = client.get_prompt("greet", json!({})).await.unwrap();
    assert_eq!(prompt_refreshed.description.as_deref(), Some("prompt-2"));
    assert_eq!(prompts.load(Ordering::SeqCst), 2);

    // Argument differences produce distinct prompt keys.
    let other_args = client
        .get_prompt("greet", json!({"who": "world"}))
        .await
        .unwrap();
    assert_eq!(other_args.description.as_deref(), Some("prompt-3"));
    assert_eq!(prompts.load(Ordering::SeqCst), 3);

    // A fresh cache instance over the same profile still serves cached responses across clients.
    let reads_again = Arc::new(AtomicUsize::new(0));
    let prompts_again = Arc::new(AtomicUsize::new(0));
    let (transport2, _server2, task2) = spawn_server(reads_again.clone(), prompts_again.clone());
    let options2 = ClientOptions {
        response_cache: Some(Arc::new(FileResponseCache::new(home.path()))),
        ..Default::default()
    };
    let mut client2 =
        McpClient::connect_with_transport("cache", &config(home.path()), transport2, options2)
            .await
            .unwrap();
    let persisted = client2.read_resource("file://b").await.unwrap();
    assert_eq!(persisted.contents[0]["text"], json!("read-4"));
    assert_eq!(reads_again.load(Ordering::SeqCst), 0);
    let persisted_prompt = client2.get_prompt("greet", json!({})).await.unwrap();
    assert_eq!(persisted_prompt.description.as_deref(), Some("prompt-2"));
    assert_eq!(prompts_again.load(Ordering::SeqCst), 0);

    client.shutdown().await;
    client2.shutdown().await;
    task.abort();
    task2.abort();
}

#[tokio::test]
async fn zero_ttl_and_missing_profile_disable_client_caching() {
    let home = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let prompts = Arc::new(AtomicUsize::new(0));
    let (transport, _server, task) = spawn_server(reads.clone(), prompts.clone());
    let options = ClientOptions {
        response_cache: Some(Arc::new(FileResponseCache::new(home.path()))),
        response_cache_ttl: Some(Duration::ZERO),
        ..Default::default()
    };
    let mut client =
        McpClient::connect_with_transport("cache", &config(home.path()), transport, options)
            .await
            .unwrap();
    let first = client.read_resource("file://a").await.unwrap();
    let second = client.read_resource("file://a").await.unwrap();
    assert_eq!(first.contents[0]["text"], json!("read-1"));
    assert_eq!(second.contents[0]["text"], json!("read-2"));
    assert_eq!(reads.load(Ordering::SeqCst), 2);

    // Without a profile home no response cache writes happen.
    let reads2 = Arc::new(AtomicUsize::new(0));
    let prompts2 = Arc::new(AtomicUsize::new(0));
    let (transport2, _server2, task2) = spawn_server(reads2.clone(), prompts2.clone());
    let mut no_home = ServerConfig::for_command("in-memory-response-cache");
    no_home.connect_timeout = Duration::from_secs(2);
    no_home.tool_timeout = Duration::from_secs(2);
    let options2 = ClientOptions {
        response_cache: Some(Arc::new(FileResponseCache::new(home.path().join("unused")))),
        ..Default::default()
    };
    let mut client2 = McpClient::connect_with_transport("cache", &no_home, transport2, options2)
        .await
        .unwrap();
    let _ = client2.read_resource("file://a").await.unwrap();
    let _ = client2.read_resource("file://a").await.unwrap();
    assert_eq!(reads2.load(Ordering::SeqCst), 2);
    assert!(
        !home
            .path()
            .join("unused/cache/mcp_response_cache.json")
            .exists()
    );

    client.shutdown().await;
    client2.shutdown().await;
    task.abort();
    task2.abort();
}
