#![forbid(unsafe_code)]

//! Automatic `-32042 URLElicitationRequiredError` retry coverage over the in-memory transport:
//! URL-containing progress calls are retried after acceptance, progress tokens/arguments are
//! preserved, completion waiting works, and malformed/declined/unsupported/timeout/exhausted
//! cases fail closed without unbounded retries.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_tools::mcp::{
    ClientOptions, ElicitationHandler, ElicitationRequest, ElicitationResponse,
    FnElicitationHandler, InMemoryServer, InMemoryTransport, MAX_URL_ELICITATION_RETRIES,
    McpClient, McpError, ServerConfig, UrlCompletionOutcome,
};
use serde_json::{Value, json};

fn config() -> ServerConfig {
    let mut config = ServerConfig::for_command("in-memory-url-required-fake");
    config.connect_timeout = Duration::from_secs(2);
    config.tool_timeout = Duration::from_secs(2);
    config
}

async fn next_message(server: &InMemoryServer) -> Option<Value> {
    tokio::time::timeout(Duration::from_secs(2), server.recv_json())
        .await
        .expect("timed out waiting for client frame")
}

fn respond(server: &InMemoryServer, request: &Value, result: Value) {
    server.send_json(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": result,
    }));
}

fn respond_error(server: &InMemoryServer, request: &Value, error: Value) {
    server.send_json(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "error": error,
    }));
}

fn required_error() -> Value {
    json!({
        "code": -32042,
        "message": "URL elicitation required",
        "data": {
            "elicitations": [{
                "mode": "url",
                "elicitationId": "e-url-1",
                "url": "https://example.test/connect?token=secret-value",
                "message": "Authorize access token=secret-value"
            }]
        }
    })
}

async fn initialize_server(server: &Arc<InMemoryServer>) {
    let init = next_message(server).await.unwrap();
    assert_eq!(init["method"], "initialize");
    respond(
        server,
        &init,
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "url-required-fake"}
        }),
    );
    let initialized = next_message(server).await.unwrap();
    assert_eq!(initialized["method"], "notifications/initialized");
}

struct UrlHandler {
    calls: Mutex<Vec<ElicitationRequest>>,
    response: ElicitationResponse,
    capability: Value,
    completion: UrlCompletionOutcome,
}

impl UrlHandler {
    fn accepting(completion: UrlCompletionOutcome) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            response: ElicitationResponse::accept_url(),
            capability: json!({"form": {}, "url": {}}),
            completion,
        })
    }

    fn calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

#[async_trait]
impl ElicitationHandler for UrlHandler {
    fn elicitation_capability(&self) -> Value {
        self.capability.clone()
    }

    async fn elicit(&self, request: ElicitationRequest) -> Result<ElicitationResponse, McpError> {
        self.calls.lock().unwrap().push(request);
        Ok(self.response.clone())
    }

    async fn wait_for_url_completion(
        &self,
        _elicitation_id: &str,
        _timeout: Duration,
    ) -> UrlCompletionOutcome {
        self.completion
    }
}

#[tokio::test]
async fn required_url_elicitation_retries_progress_call_and_preserves_params() {
    let handler = UrlHandler::accepting(UrlCompletionOutcome::Completed);
    let (transport, server) = InMemoryTransport::pair();
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let server_task = tokio::spawn({
        let server = Arc::clone(&server);
        let tool_calls = Arc::clone(&tool_calls);
        async move {
            initialize_server(&server).await;
            let first = next_message(&server).await.unwrap();
            assert_eq!(first["method"], "tools/call");
            assert_eq!(first["params"]["name"], json!("connect"));
            assert_eq!(first["params"]["arguments"], json!({"x": 1}));
            assert_eq!(first["params"]["_meta"]["progressToken"], json!("p-1"));
            tool_calls.fetch_add(1, Ordering::SeqCst);
            respond_error(&server, &first, required_error());
            let retry = next_message(&server).await.unwrap();
            assert_eq!(retry["method"], "tools/call");
            assert_eq!(retry["params"]["name"], json!("connect"));
            assert_eq!(retry["params"]["arguments"], json!({"x": 1}));
            assert_eq!(retry["params"]["_meta"]["progressToken"], json!("p-1"));
            tool_calls.fetch_add(1, Ordering::SeqCst);
            respond(
                &server,
                &retry,
                json!({"content": [{"type": "text", "text": "after-url"}]}),
            );
        }
    });
    let options = ClientOptions {
        elicitation: Some(Arc::clone(&handler) as _),
        ..Default::default()
    };
    let mut client = McpClient::connect_with_transport("mem", &config(), transport, options)
        .await
        .unwrap();
    let result = client
        .call_tool_with_progress_and_cancel("connect", json!({"x": 1}), json!("p-1"), None)
        .await
        .unwrap();
    let rendered = result.render_for_model("mem");
    assert!(rendered.contains("after-url"), "{rendered}");
    assert_eq!(tool_calls.load(Ordering::SeqCst), 2);
    assert_eq!(handler.calls(), 1);
    {
        let calls = handler.calls.lock().unwrap();
        assert_eq!(calls[0].mode, "url");
        assert_eq!(calls[0].elicitation_id.as_deref(), Some("e-url-1"));
        assert_eq!(
            calls[0].url.as_deref(),
            Some("https://example.test/connect?token=secret-value")
        );
        assert!(!calls[0].message.contains("secret-value"));
    }
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server task did not finish")
        .unwrap();
    client.shutdown().await;
}

#[tokio::test]
async fn required_url_elicitation_decline_and_missing_handler_fail_closed() {
    // Declined consent: no retry and no raw credential-bearing payload in the error.
    let handler = Arc::new(UrlHandler {
        calls: Mutex::new(Vec::new()),
        response: ElicitationResponse::decline(),
        capability: json!({"form": {}, "url": {}}),
        completion: UrlCompletionOutcome::Completed,
    });
    let (transport, server) = InMemoryTransport::pair();
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let server_task = tokio::spawn({
        let server = Arc::clone(&server);
        let tool_calls = Arc::clone(&tool_calls);
        async move {
            initialize_server(&server).await;
            while let Some(message) = next_message(&server).await {
                if message["method"] == "tools/call" {
                    tool_calls.fetch_add(1, Ordering::SeqCst);
                    respond_error(&server, &message, required_error());
                }
            }
        }
    });
    let options = ClientOptions {
        elicitation: Some(Arc::clone(&handler) as _),
        ..Default::default()
    };
    let mut client = McpClient::connect_with_transport("mem", &config(), transport, options)
        .await
        .unwrap();
    let error = client.call_tool("connect", json!({})).await.unwrap_err();
    assert!(
        matches!(error, McpError::Rpc { code: -32042, .. }),
        "{error:?}"
    );
    let message = error.model_message();
    assert!(message.contains("not accepted"), "{message}");
    assert!(!message.contains("secret-value"), "{message}");
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(handler.calls(), 1);
    client.shutdown().await;
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server task did not finish")
        .unwrap();

    // A handler that does not advertise URL mode is refused without retrying.
    let plain = Arc::new(FnElicitationHandler(|_request: ElicitationRequest| {
        Ok(ElicitationResponse::accept_url())
    }));
    let (transport, server) = InMemoryTransport::pair();
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let server_task = tokio::spawn({
        let server = Arc::clone(&server);
        let tool_calls = Arc::clone(&tool_calls);
        async move {
            initialize_server(&server).await;
            while let Some(message) = next_message(&server).await {
                if message["method"] == "tools/call" {
                    tool_calls.fetch_add(1, Ordering::SeqCst);
                    respond_error(&server, &message, required_error());
                }
            }
        }
    });
    let options = ClientOptions {
        elicitation: Some(plain as _),
        ..Default::default()
    };
    let mut client = McpClient::connect_with_transport("mem", &config(), transport, options)
        .await
        .unwrap();
    let error = client.call_tool("connect", json!({})).await.unwrap_err();
    assert!(
        matches!(error, McpError::Rpc { code: -32042, .. }),
        "{error:?}"
    );
    assert!(
        error.model_message().contains("not supported"),
        "{}",
        error.model_message()
    );
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
    client.shutdown().await;
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server task did not finish")
        .unwrap();
}

#[tokio::test]
async fn required_url_elicitation_retries_are_bounded_and_invalid_data_fails_closed() {
    // Server keeps requiring the URL: retry is bounded and each retry asks consent.
    let handler = UrlHandler::accepting(UrlCompletionOutcome::Completed);
    let (transport, server) = InMemoryTransport::pair();
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let server_task = tokio::spawn({
        let server = Arc::clone(&server);
        let tool_calls = Arc::clone(&tool_calls);
        async move {
            initialize_server(&server).await;
            while let Some(message) = next_message(&server).await {
                if message["method"] == "tools/call" {
                    tool_calls.fetch_add(1, Ordering::SeqCst);
                    respond_error(&server, &message, required_error());
                }
            }
        }
    });
    let options = ClientOptions {
        elicitation: Some(Arc::clone(&handler) as _),
        ..Default::default()
    };
    let mut client = McpClient::connect_with_transport("mem", &config(), transport, options)
        .await
        .unwrap();
    let error = client.call_tool("connect", json!({})).await.unwrap_err();
    assert!(
        matches!(error, McpError::Rpc { code: -32042, .. }),
        "{error:?}"
    );
    assert!(
        error.model_message().contains("retry limit reached"),
        "{}",
        error.model_message()
    );
    assert_eq!(
        tool_calls.load(Ordering::SeqCst),
        MAX_URL_ELICITATION_RETRIES + 1
    );
    assert_eq!(handler.calls(), MAX_URL_ELICITATION_RETRIES);
    client.shutdown().await;
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server task did not finish")
        .unwrap();

    // Malformed `data.elicitations` fails closed without invoking the handler.
    let handler = UrlHandler::accepting(UrlCompletionOutcome::Completed);
    let (transport, server) = InMemoryTransport::pair();
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let server_task = tokio::spawn({
        let server = Arc::clone(&server);
        let tool_calls = Arc::clone(&tool_calls);
        async move {
            initialize_server(&server).await;
            while let Some(message) = next_message(&server).await {
                if message["method"] == "tools/call" {
                    tool_calls.fetch_add(1, Ordering::SeqCst);
                    respond_error(
                        &server,
                        &message,
                        json!({
                            "code": -32042,
                            "message": "URL elicitation required",
                            "data": {"elicitations": [{
                                "mode": "url",
                                "elicitationId": "",
                                "url": "javascript:alert(1)"
                            }]}
                        }),
                    );
                }
            }
        }
    });
    let options = ClientOptions {
        elicitation: Some(Arc::clone(&handler) as _),
        ..Default::default()
    };
    let mut client = McpClient::connect_with_transport("mem", &config(), transport, options)
        .await
        .unwrap();
    let error = client.call_tool("connect", json!({})).await.unwrap_err();
    assert!(
        matches!(&error, McpError::Protocol(message) if message.contains("data was invalid")),
        "{error:?}"
    );
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(handler.calls(), 0);
    client.shutdown().await;
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server task did not finish")
        .unwrap();
}

#[tokio::test]
async fn required_url_elicitation_completion_timeout_does_not_retry() {
    let handler = UrlHandler::accepting(UrlCompletionOutcome::TimedOut);
    let (transport, server) = InMemoryTransport::pair();
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let server_task = tokio::spawn({
        let server = Arc::clone(&server);
        let tool_calls = Arc::clone(&tool_calls);
        async move {
            initialize_server(&server).await;
            while let Some(message) = next_message(&server).await {
                if message["method"] == "tools/call" {
                    tool_calls.fetch_add(1, Ordering::SeqCst);
                    respond_error(&server, &message, required_error());
                }
            }
        }
    });
    let options = ClientOptions {
        elicitation: Some(Arc::clone(&handler) as _),
        ..Default::default()
    };
    let mut client = McpClient::connect_with_transport("mem", &config(), transport, options)
        .await
        .unwrap();
    let error = client.call_tool("connect", json!({})).await.unwrap_err();
    assert!(
        matches!(&error, McpError::Timeout { method, .. } if method == "notifications/elicitation/complete"),
        "{error:?}"
    );
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(handler.calls(), 1);
    client.shutdown().await;
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server task did not finish")
        .unwrap();
}
