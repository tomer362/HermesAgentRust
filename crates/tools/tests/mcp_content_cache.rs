#![forbid(unsafe_code)]

//! Document/image/audio blob materialization seam tests: injectable `McpBlobCache` for MCP tool
//! results and `resources/read` blobs, default unavailable notices preserved without a cache,
//! and profile cache directory writes.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hermes_tools::mcp::{
    BlobKind, CallToolResult, ClientOptions, FileBlobCache, FrameTransport, InMemoryServer,
    InMemoryTransport, McpClient, McpSelection, MemoryBlobCache, ServerConfig, UtilityKind,
    session_tools, shutdown_sessions,
};
use serde_json::{Value, json};

fn config() -> ServerConfig {
    let mut config = ServerConfig::for_command("in-memory-cache");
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

const PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const HELLO_B64: &str = "aGVsbG8=";

fn spawn_cache_server() -> (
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
                "capabilities": {
                    "tools": {},
                    "resources": {"subscribe": true},
                    "prompts": {}
                },
                "serverInfo": {"name": "cache-fake", "version": "1.0"}
            }),
        );
        let initialized = next_message(&task_server).await;
        assert_eq!(initialized["method"], "notifications/initialized");
        loop {
            let Some(message) = task_server.recv_json().await else {
                break;
            };
            match message.get("method").and_then(Value::as_str) {
                Some("tools/call") => {
                    respond(
                        &task_server,
                        &message,
                        json!({
                            "content": [
                                {"type": "text", "text": "shot"},
                                {"type": "image", "mimeType": "image/png", "data": PNG_B64},
                                {"type": "audio", "mimeType": "audio/wav", "data": "UklGRg=="},
                                {"type": "resource", "resource": {
                                    "uri": "files://doc.pdf",
                                    "mimeType": "application/pdf",
                                    "blob": HELLO_B64
                                }},
                                {"type": "resource_link", "uri": "files://other.txt", "name": "other"}
                            ]
                        }),
                    );
                }
                Some("resources/read") => {
                    respond(
                        &task_server,
                        &message,
                        json!({
                            "contents": [{
                                "uri": "files://doc.pdf",
                                "mimeType": "application/pdf",
                                "blob": HELLO_B64
                            }]
                        }),
                    );
                }
                Some("resources/subscribe" | "resources/unsubscribe") => {
                    respond(&task_server, &message, json!({}));
                }
                _ => {}
            }
        }
    });
    (transport, server, task)
}

#[tokio::test]
async fn memory_blob_cache_materializes_tool_media_and_resource_blobs() {
    let (transport, _server, _task) = spawn_cache_server();
    let cache = Arc::new(MemoryBlobCache::new());
    let options = ClientOptions {
        blob_cache: Some(cache.clone()),
        ..Default::default()
    };
    let client = McpClient::connect_with_transport("cache", &config(), transport, options)
        .await
        .unwrap();
    let rendered = client.call_tool_rendered("cache", "media", json!({})).await;
    let value: Value = serde_json::from_str(&rendered).unwrap();
    let text = value["result"].as_str().unwrap();
    assert!(text.contains("shot"), "{text}");
    assert!(text.contains("MEDIA:memory://cache/images/"), "{text}");
    assert!(text.contains("MEDIA:memory://cache/audio/"), "{text}");
    assert!(
        text.contains("MCP resource saved to memory://cache/documents/"),
        "{text}"
    );
    assert!(text.contains("(application/pdf, 5 bytes)"), "{text}");
    assert!(!text.contains(PNG_B64), "base64 leaked: {text}");
    assert!(!text.contains(HELLO_B64), "base64 leaked: {text}");
    assert!(!text.contains("unavailable"), "{text}");
    // Resource link stays a pointer to the read_resource utility.
    assert!(
        text.contains("MCP resource link: uri=files://other.txt"),
        "{text}"
    );

    let entries = cache.entries();
    assert_eq!(entries.len(), 3);
    let image = entries
        .iter()
        .find(|entry| entry.kind == BlobKind::Image)
        .unwrap();
    assert_eq!(image.mime_type, "image/png");
    assert!(image.bytes.starts_with(b"\x89PNG"));
    assert!(image.filename.ends_with(".png"), "{}", image.filename);
    let audio = entries
        .iter()
        .find(|entry| entry.kind == BlobKind::Audio)
        .unwrap();
    assert_eq!(audio.bytes, b"RIFF");
    assert!(audio.filename.ends_with(".wav"), "{}", audio.filename);
    let document = entries
        .iter()
        .find(|entry| entry.kind == BlobKind::Document)
        .unwrap();
    assert_eq!(document.bytes, b"hello");
    assert!(
        document.filename.ends_with("doc.pdf"),
        "{}",
        document.filename
    );

    // resources/read blob uses the same document cache path.
    let read = client
        .call_utility_rendered(
            "cache",
            UtilityKind::ReadResource,
            json!({"uri": "files://doc.pdf"}),
        )
        .await;
    let read_value: Value = serde_json::from_str(&read).unwrap();
    let read_text = read_value["result"].as_str().unwrap();
    assert!(
        read_text.contains("MCP resource saved to memory://cache/documents/"),
        "{read_text}"
    );
    assert!(
        read_text.contains("(application/pdf, 5 bytes)"),
        "{read_text}"
    );
    assert!(!read_text.contains(HELLO_B64), "{read_text}");
    assert_eq!(cache.len(), 4);
    // Subscriptions track active resource URIs via the utility path too.
    let subscribed = client
        .call_utility_rendered(
            "cache",
            UtilityKind::SubscribeResource,
            json!({"uri": "files://doc.pdf"}),
        )
        .await;
    let subscribed: Value = serde_json::from_str(&subscribed).unwrap();
    assert_eq!(subscribed["subscribed"], json!(true));
    assert_eq!(subscribed["active"], json!(["files://doc.pdf"]));

    let mut client = client;
    client.shutdown().await;
}

#[tokio::test]
async fn file_blob_cache_writes_into_profile_cache_dirs_and_no_cache_keeps_notices() {
    let profile = tempfile::tempdir().unwrap();
    {
        let (transport, _server, _task) = spawn_cache_server();
        let options = ClientOptions {
            blob_cache: Some(Arc::new(FileBlobCache::new(profile.path()))),
            ..Default::default()
        };
        let client = McpClient::connect_with_transport("cache", &config(), transport, options)
            .await
            .unwrap();
        let rendered = client.call_tool_rendered("cache", "media", json!({})).await;
        let value: Value = serde_json::from_str(&rendered).unwrap();
        let text = value["result"].as_str().unwrap();
        let document_dir = profile.path().join("cache/documents");
        let image_dir = profile.path().join("cache/images");
        let audio_dir = profile.path().join("cache/audio");
        let files = |dir: &PathBuf| -> Vec<PathBuf> {
            std::fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect()
        };
        assert_eq!(files(&document_dir).len(), 1, "{text}");
        assert_eq!(files(&image_dir).len(), 1, "{text}");
        assert_eq!(files(&audio_dir).len(), 1, "{text}");
        let doc_path = files(&document_dir).remove(0);
        assert_eq!(std::fs::read(&doc_path).unwrap(), b"hello");
        assert!(
            text.contains(&doc_path.to_string_lossy().to_string()),
            "{text}"
        );
        assert!(text.contains("MEDIA:"), "{text}");
        let mut client = client;
        client.shutdown().await;
    }

    // Without an injected cache, existing model-facing notices are preserved (no silent drop).
    let rendered = CallToolResult::from_json(&json!({
        "content": [
            {"type": "image", "mimeType": "image/png", "data": PNG_B64},
            {"type": "resource", "resource": {"uri": "file:///a.bin", "mimeType": "application/octet-stream", "blob": HELLO_B64}}
        ]
    }))
    .render_for_model("srv");
    let value: Value = serde_json::from_str(&rendered).unwrap();
    let text = value["result"].as_str().unwrap();
    assert!(
        text.contains("media caching is unavailable in this build"),
        "{text}"
    );
    assert!(
        text.contains("document caching is unavailable in this build"),
        "{text}"
    );
}

fn python() -> Option<String> {
    ["python3", "python"].into_iter().find_map(|name| {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
            .map(|path| path.display().to_string())
    })
}

#[tokio::test]
async fn session_connections_materialize_resource_blobs_into_profile_cache() {
    let Some(python) = python() else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake_mcp_server.py");
    let config = format!(
        "mcp_servers:\n  cache_session:\n    command: {}\n    args:\n      - {}\n    env:\n      FAKE_MCP_MODE: full\n    enabled: true\n",
        json!(python),
        json!(script.display().to_string())
    );
    std::fs::write(home.path().join("config.yaml"), config).unwrap();
    let tools = session_tools(home.path(), &McpSelection::Configured(None)).await;
    assert!(tools.problems.is_empty(), "{:?}", tools.problems);
    let read = tools
        .tools
        .iter()
        .find(|tool| tool.name() == "mcp__cache_session__read_resource")
        .expect("read_resource utility registered");
    let rendered = read
        .call_for_model(&json!({"uri": "blob://data.bin"}))
        .await;
    let value: Value = serde_json::from_str(&rendered).unwrap();
    let text = value["result"].as_str().unwrap();
    let docs = home.path().join("cache/documents");
    let files: Vec<PathBuf> = std::fs::read_dir(&docs)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    assert_eq!(files.len(), 1, "{text}");
    assert!(text.contains("MCP resource saved to"), "{text}");
    assert!(
        text.contains(&files[0].to_string_lossy().to_string()),
        "{text}"
    );
    assert_eq!(std::fs::read(&files[0]).unwrap(), b"hello");
    assert!(!text.contains("aGVsbG8="), "{text}");
    assert!(files[0].starts_with(&docs));
    shutdown_sessions();
}
