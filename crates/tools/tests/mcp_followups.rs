#![forbid(unsafe_code)]

//! URL-mode elicitation follow-ups: in-memory fake server accept with omitted content,
//! `notifications/elicitation/complete` correlation/wait loop, bounded fail-closed validation and
//! redacted audit output.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::SessionId;
use hermes_runtime::approval::{ApprovalPrompt, ApprovalRequest, PromptChoice};
use hermes_tools::mcp::{
    CallContextSlot, ClientOptions, ElicitationConfig, ElicitationHandler, FnBrowserOpener,
    InMemoryServer, InMemoryTransport, McpClient, ServerConfig, SessionElicitationHandler,
    SessionInteractiveContext, UrlCompletionOutcome, UrlElicitationOpenRequest,
};
use serde_json::{Value, json};

fn config() -> ServerConfig {
    let mut config = ServerConfig::for_command("in-memory-url-fake");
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

struct ScriptedApproval {
    choice: PromptChoice,
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl ApprovalPrompt for ScriptedApproval {
    async fn ask(&self, _session: &SessionId, request: &ApprovalRequest<'_>) -> PromptChoice {
        self.seen
            .lock()
            .unwrap()
            .push(request.description.to_owned());
        self.choice
    }
}

#[tokio::test]
async fn url_mode_elicitation_accepts_without_content_and_waits_for_completion() {
    let dir = tempfile::tempdir().unwrap();
    let slot = CallContextSlot::new();
    let context = SessionInteractiveContext::new();
    context.set_session_id("sess-url");
    let approval = Arc::new(ScriptedApproval {
        choice: PromptChoice::Once,
        seen: Mutex::new(Vec::new()),
    });
    context.set_approval(Arc::clone(&approval) as Arc<dyn ApprovalPrompt>);
    let opened = Arc::new(Mutex::new(Vec::<UrlElicitationOpenRequest>::new()));
    let seen_open = Arc::clone(&opened);
    let opener = Arc::new(FnBrowserOpener(move |request| {
        seen_open.lock().unwrap().push(request.clone());
        Ok(true)
    }));
    let handler = Arc::new(
        SessionElicitationHandler::new(
            "mem",
            dir.path(),
            ElicitationConfig {
                enabled: true,
                timeout: Duration::from_secs(2),
            },
            Arc::clone(&slot),
        )
        .with_browser_opener(opener),
    );
    assert_eq!(
        handler.elicitation_capability(),
        json!({"form": {}, "url": {}})
    );
    let tracker = handler.url_elicitation_tracker();
    let _guard = slot.enter(Some(Arc::clone(&context)));

    let (transport, server) = InMemoryTransport::pair();
    let server_task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            let init = next_message(&server).await;
            assert_eq!(init["method"], "initialize");
            assert_eq!(
                init["params"]["capabilities"]["elicitation"],
                json!({"form": {}, "url": {}})
            );
            respond(
                &server,
                &init,
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "url-fake"}
                }),
            );
            let initialized = next_message(&server).await;
            assert_eq!(initialized["method"], "notifications/initialized");
            let call = next_message(&server).await;
            assert_eq!(call["method"], "tools/call");
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "id": 9001,
                "method": "elicitation/create",
                "params": {
                    "mode": "url",
                    "elicitationId": "e-url-1",
                    "url": "https://example.test/connect?token=secret-value",
                    "message": "Authorize access token=secret-value"
                }
            }));
            let reply = next_message(&server).await;
            assert_eq!(reply["id"], json!(9001));
            assert_eq!(reply["result"], json!({"action": "accept"}));
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/elicitation/complete",
                "params": {"elicitationId": "e-url-1"}
            }));
            respond(
                &server,
                &call,
                json!({"content": [{"type": "text", "text": "url-ok"}]}),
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
    let rendered = client.call_tool_rendered("mem", "connect", json!({})).await;
    assert!(
        rendered.contains("url-ok"),
        "{rendered} ({:?})",
        approval.seen.lock().unwrap()
    );
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server task did not finish")
        .unwrap();
    assert_eq!(
        handler
            .wait_for_url_completion("e-url-1", Duration::from_secs(2))
            .await,
        UrlCompletionOutcome::Completed
    );
    assert_eq!(
        handler
            .wait_for_url_completion("unknown-id", Duration::from_secs(1))
            .await,
        UrlCompletionOutcome::Unknown
    );
    assert_eq!(tracker.pending_count(), 0);

    {
        let requests = opened.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].url,
            "https://example.test/connect?token=secret-value"
        );
        assert_eq!(requests[0].host, "example.test");
        assert!(!requests[0].message.contains("secret-value"));
        let prompt = &approval.seen.lock().unwrap()[0];
        assert!(prompt.contains("https://example.test/connect?token=secret-value"));
        assert!(prompt.contains("Target host: example.test"));
    }

    let log = std::fs::read_to_string(dir.path().join("logs/agent.log")).unwrap();
    assert!(log.contains("mode=url"), "{log}");
    assert!(log.contains("host=example.test"), "{log}");
    assert!(!log.contains("secret-value"), "{log}");
    assert!(!log.contains("/connect"), "{log}");
    assert_eq!(handler.metrics().accepted, 1);
    client.shutdown().await;
}

#[tokio::test]
async fn url_mode_failures_decline_fail_closed_without_opening() {
    let dir = tempfile::tempdir().unwrap();
    let slot = CallContextSlot::new();
    let context = SessionInteractiveContext::new();
    context.set_session_id("sess-url-fail");
    let _guard = slot.enter(Some(Arc::clone(&context)));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&calls);
    let opener = Arc::new(FnBrowserOpener(move |request| {
        seen.lock().unwrap().push(request.url.clone());
        Ok(false)
    }));
    let handler = SessionElicitationHandler::new(
        "mem",
        dir.path(),
        ElicitationConfig {
            enabled: true,
            timeout: Duration::from_secs(1),
        },
        Arc::clone(&slot),
    )
    .with_browser_opener(opener)
    .with_audit_root(None);

    let declined = handler
        .elicit(hermes_tools::mcp::ElicitationRequest::from_params(&json!({
            "mode": "url",
            "elicitationId": "e-1",
            "url": "https://example.test/auth",
            "message": "Open"
        })))
        .await
        .unwrap();
    assert_eq!(
        declined.action,
        hermes_tools::mcp::ElicitationAction::Decline
    );
    assert_eq!(calls.lock().unwrap().len(), 1);

    for params in [
        json!({"mode": "url", "elicitationId": "e-2", "url": "javascript:alert(1)", "message": "bad"}),
        json!({"mode": "url", "elicitationId": "", "url": "https://example.test/auth", "message": "missing id"}),
        json!({"mode": "url", "elicitationId": "e-3", "url": "https://user:pass@example.test/auth", "message": "creds"}),
    ] {
        let response = handler
            .elicit(hermes_tools::mcp::ElicitationRequest::from_params(&params))
            .await
            .unwrap();
        assert_eq!(
            response.action,
            hermes_tools::mcp::ElicitationAction::Decline,
            "{params}"
        );
    }
    assert_eq!(calls.lock().unwrap().len(), 1, "invalid URLs must not open");

    // Without an approval surface the system opener cannot gather consent and declines.
    let context = SessionInteractiveContext::new();
    context.set_session_id("sess-url-no-consent");
    let _guard = slot.enter(Some(Arc::clone(&context)));
    let handler = SessionElicitationHandler::new(
        "mem",
        dir.path(),
        ElicitationConfig::default(),
        Arc::clone(&slot),
    )
    .with_audit_root(None);
    let response = handler
        .elicit(hermes_tools::mcp::ElicitationRequest::from_params(&json!({
            "mode": "url",
            "elicitationId": "e-4",
            "url": "https://example.test/auth",
            "message": "Open"
        })))
        .await
        .unwrap();
    assert_eq!(
        response.action,
        hermes_tools::mcp::ElicitationAction::Decline
    );
}
