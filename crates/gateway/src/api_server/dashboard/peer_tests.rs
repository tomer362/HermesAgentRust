//! Loopback tests for `/api/peer/...`: peer-pass verification, permission table, Bot Chat
//! scoping, body/header filtering, control audit rows and the injectable forwarder seam.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::{StatusCode, header};
use serde_json::{Value, json};

use super::peer::{
    PeerForwardError, PeerForwardRequest, PeerForwardResponse, PeerGatewayForwarder,
};
use super::tests::{
    ScriptedRunner, dashboard, no_redirect_client, spawn_gateway, test_root, test_state,
};
use super::{DashboardTokenProvider, TokenPrincipal, TokenProviderError};

struct PeerPassProvider;

impl DashboardTokenProvider for PeerPassProvider {
    fn name(&self) -> &'static str {
        "peer"
    }
    fn supports_peer_pass(&self) -> bool {
        true
    }
    fn verify_peer_pass(&self, pass: &str) -> Result<Option<TokenPrincipal>, TokenProviderError> {
        let (subject, scope) = match pass {
            "pass-message" => ("usr_msg", "agents:message"),
            "pass-control" => ("usr_ctl", "agents:control"),
            "pass-dashboard" => ("usr_dash", "agent_dashboard:access"),
            _ => return Ok(None),
        };
        Ok(Some(TokenPrincipal {
            provider: "peer",
            subject: subject.to_owned(),
            email: String::new(),
            scopes: vec![scope.to_owned()],
        }))
    }
}

struct DownPeerProvider;

impl DashboardTokenProvider for DownPeerProvider {
    fn name(&self) -> &'static str {
        "down-provider"
    }
    fn supports_peer_pass(&self) -> bool {
        true
    }
    fn verify_peer_pass(&self, pass: &str) -> Result<Option<TokenPrincipal>, TokenProviderError> {
        if pass == "outage-token" {
            return Err(TokenProviderError::Unreachable(
                "pass keys unreachable".to_owned(),
            ));
        }
        Ok(None)
    }
}

struct ScriptedForwarder {
    queue: Mutex<VecDeque<Result<PeerForwardResponse, PeerForwardError>>>,
    requests: Mutex<Vec<PeerForwardRequest>>,
}

impl ScriptedForwarder {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn push(&self, response: Result<PeerForwardResponse, PeerForwardError>) {
        self.queue.lock().unwrap().push_back(response);
    }

    fn push_ok(&self, status: u16, body: Value, headers: &[(&str, &str)]) {
        self.push(Ok(PeerForwardResponse {
            status,
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: serde_json::to_vec(&body).unwrap(),
        }));
    }

    fn requests(&self) -> Vec<PeerForwardRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl PeerGatewayForwarder for ScriptedForwarder {
    async fn forward(
        &self,
        request: PeerForwardRequest,
    ) -> Result<PeerForwardResponse, PeerForwardError> {
        self.requests.lock().unwrap().push(request);
        self.queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(PeerForwardResponse {
                status: 500,
                headers: Vec::new(),
                body: b"{}".to_vec(),
            }))
    }
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

#[tokio::test]
async fn peer_pass_routes_permissions_bot_chat_filtering_and_audit() {
    let (_dir, root) = test_root();
    let dashboard = dashboard(None);
    dashboard.register_token_provider(Arc::new(PeerPassProvider));
    let forwarder = ScriptedForwarder::new();
    dashboard.set_peer_forwarder(forwarder.clone());
    let state = test_state(&root, Arc::clone(&dashboard), Arc::new(ScriptedRunner));
    let (base, server) = spawn_gateway(state).await;
    let client = no_redirect_client();

    // Messaging pass: Bot Chat preflight then main turn credited to the verified holder.
    forwarder.push_ok(
        200,
        json!({"session": {"id": "bot-1", "title": "Bot Chat"}}),
        &[],
    );
    forwarder.push_ok(
        202,
        json!({"ok": true}),
        &[
            ("X-Hermes-Session-Id", "s1"),
            ("X-Hermes-Session-Key", "chan-1"),
            ("Set-Cookie", "edge=1"),
            ("Access-Control-Allow-Origin", "*"),
            ("X-Hermes-Completed", "false"),
        ],
    );
    let response = client
        .post(format!("{base}/api/peer/v1/runs?wait=0"))
        .header(header::AUTHORIZATION, bearer("pass-message"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("Idempotency-Key", "ticket-1")
        .header(header::COOKIE, "hermes_session_at=browser")
        .header("X-Hermes-Peer-Principal", "someone-else")
        .header("X-Forwarded-For", "198.51.100.7")
        .header(header::ORIGIN, "https://attacker.example")
        .body(r#"{"input":"hi","session_id":"bot-1"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(response.headers().get("x-hermes-session-id").unwrap(), "s1");
    assert!(response.headers().get("x-hermes-session-key").is_none());
    assert!(response.headers().get("set-cookie").is_none());
    assert!(
        response
            .headers()
            .get("access-control-allow-origin")
            .is_none()
    );
    assert_eq!(
        response.headers().get("x-hermes-completed").unwrap(),
        "false"
    );
    assert_eq!(response.json::<Value>().await.unwrap(), json!({"ok": true}));

    let recorded = forwarder.requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].method, "GET");
    assert_eq!(recorded[0].target_path, "/api/sessions/bot-1");
    assert!(recorded[0].headers.is_empty());
    let main = &recorded[1];
    assert_eq!(main.method, "POST");
    assert_eq!(main.target_path, "/v1/runs");
    assert_eq!(main.query.as_deref(), Some("wait=0"));
    let header_value = |name: &str| {
        main.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(header_value("authorization"), None);
    assert_eq!(header_value("cookie"), None);
    assert_eq!(header_value("origin"), None);
    assert_eq!(header_value("x-hermes-session-key"), None);
    assert_eq!(header_value("idempotency-key"), Some("ticket-1"));
    assert_eq!(header_value("x-hermes-peer-principal"), Some("usr_msg"));
    // Caller-supplied forwarding headers are dropped; the loopback peer client is not forwarded.
    assert_ne!(header_value("x-forwarded-for"), Some("198.51.100.7"));
    assert_eq!(header_value("content-type"), Some("application/json"));
    let body: Value = serde_json::from_slice(main.body.as_deref().expect("json body")).unwrap();
    assert_eq!(
        body,
        json!({"input": "hi", "session_id": "bot-1", "author": {"id": "peer:usr_msg"}})
    );

    // A messaging pass reaches only the Bot Chat, and only the plain fields hermes peer sends.
    let listing = client
        .get(format!("{base}/api/peer/api/sessions"))
        .header(header::AUTHORIZATION, bearer("pass-message"))
        .send()
        .await
        .unwrap();
    assert_eq!(listing.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        listing.json::<Value>().await.unwrap()["error"],
        "bot_chat_only"
    );
    let extra_field = client
        .post(format!("{base}/api/peer/api/sessions/bot-1/chat"))
        .header(header::AUTHORIZATION, bearer("pass-message"))
        .json(&json!({"message": "hi", "model": "m-expensive"}))
        .send()
        .await
        .unwrap();
    assert_eq!(extra_field.status(), StatusCode::FORBIDDEN);
    let payload: Value = extra_field.json().await.unwrap();
    assert_eq!(payload["error"], "insufficient_scope");
    assert!(payload["detail"].as_str().unwrap().contains("model"));
    assert!(
        payload["detail"]
            .as_str()
            .unwrap()
            .contains("agents:control")
    );

    let control_route = client
        .post(format!("{base}/api/peer/v1/runs/run_1/approval"))
        .header(header::AUTHORIZATION, bearer("pass-message"))
        .json(&json!({"choice": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(control_route.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        control_route.json::<Value>().await.unwrap()["detail"],
        "This pass does not grant agents:control."
    );
    let outside_table = client
        .post(format!("{base}/api/peer/api/cron/fire"))
        .header(header::AUTHORIZATION, bearer("pass-control"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(outside_table.status(), StatusCode::NOT_FOUND);
    assert_eq!(forwarder.requests().len(), 2, "refusals never forward");

    // Exact-title listing lookup is allowed for a messaging pass.
    forwarder.push_ok(200, json!({"ok": true}), &[]);
    let lookup = client
        .get(format!(
            "{base}/api/peer/api/sessions?title=Bot+Chat&limit=1"
        ))
        .header(header::AUTHORIZATION, bearer("pass-message"))
        .send()
        .await
        .unwrap();
    assert_eq!(lookup.status(), StatusCode::OK);
    let recorded = forwarder.requests();
    let lookup_request = recorded.last().unwrap();
    assert_eq!(lookup_request.target_path, "/api/sessions");
    assert_eq!(
        lookup_request.query.as_deref(),
        Some("title=Bot+Chat&limit=1")
    );

    // Control pass: key-holder parity, memory scope forwarded, control action audited.
    forwarder.push_ok(202, json!({"ok": true}), &[]);
    let control = client
        .post(format!("{base}/api/peer/v1/runs/run_1/approval"))
        .header(header::AUTHORIZATION, bearer("pass-control"))
        .header("X-Hermes-Session-Key", "chan-1")
        .json(&json!({"choice": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(control.status(), StatusCode::ACCEPTED);
    let recorded = forwarder.requests();
    let control_request = recorded.last().unwrap();
    assert_eq!(control_request.target_path, "/v1/runs/run_1/approval");
    assert!(
        control_request
            .headers
            .iter()
            .any(|(name, value)| { name == "x-hermes-session-key" && value == "chan-1" })
    );
    assert_eq!(
        control_request
            .headers
            .iter()
            .find(|(name, _)| name == "x-hermes-peer-principal")
            .map(|(_, value)| value.as_str()),
        Some("usr_ctl")
    );
    // Non-messaging routes preserve the raw JSON body and content type.
    assert_eq!(
        serde_json::from_slice::<Value>(control_request.body.as_deref().unwrap()).unwrap(),
        json!({"choice": "once"})
    );

    let audit_text = std::fs::read_to_string(root.join("logs/dashboard-auth.log")).unwrap();
    let rows: Vec<Value> = audit_text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let control_row = rows
        .iter()
        .find(|row| row["event"] == "peer_control")
        .expect("peer_control audit row");
    assert_eq!(control_row["principal"], "usr_ctl");
    assert_eq!(control_row["provider"], "peer");
    assert_eq!(control_row["method"], "POST");
    assert_eq!(control_row["path"], "/v1/runs/run_1/approval");
    assert_eq!(control_row["status"], 202);
    assert!(
        rows.iter().any(|row| {
            row["event"] == "token_auth_failure"
                && row["reason"] == "insufficient_scope"
                && row["principal"] == "usr_msg"
        }),
        "{audit_text}"
    );
    server.abort();
}

#[tokio::test]
async fn peer_pass_auth_outcomes_profiles_and_forwarder_errors() {
    let (_dir, root) = test_root();
    let dashboard = dashboard(None);
    let forwarder = ScriptedForwarder::new();
    dashboard.set_peer_forwarder(forwarder.clone());
    let state = test_state(&root, Arc::clone(&dashboard), Arc::new(ScriptedRunner));
    let (base, server) = spawn_gateway(state).await;
    let client = no_redirect_client();

    // No peer-pass provider: the route answers 404 (peer_access_unavailable) even with a bearer.
    let unavailable = client
        .get(format!("{base}/api/peer/health"))
        .header(header::AUTHORIZATION, bearer("pass-message"))
        .send()
        .await
        .unwrap();
    assert_eq!(unavailable.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        unavailable.json::<Value>().await.unwrap()["error"],
        "peer_access_unavailable"
    );

    // An unreachable provider yields 503 and audits provider_unreachable.
    dashboard.register_token_provider(Arc::new(DownPeerProvider));
    let outage = client
        .get(format!("{base}/api/peer/health"))
        .header(header::AUTHORIZATION, bearer("outage-token"))
        .send()
        .await
        .unwrap();
    assert_eq!(outage.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        outage.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("down-provider")
    );

    // A later accepting provider beats the earlier outage.
    dashboard.register_token_provider(Arc::new(PeerPassProvider));
    forwarder.push_ok(200, json!({"ok": true}), &[]);
    let accepted = client
        .get(format!("{base}/api/peer/p/tester/health"))
        .header(header::AUTHORIZATION, bearer("pass-message"))
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(forwarder.requests().last().unwrap().target_path, "/health");

    // No bearer / forged pass / deployment token never open peer paths.
    let deployment = format!("Bearer {}", super::tests::TOKEN);
    let auth_cases: Vec<(Vec<(&str, String)>, &str)> = vec![
        (Vec::new(), "no_peer_pass"),
        (
            vec![("Authorization", "Bearer forged".to_owned())],
            "peer_pass_rejected",
        ),
        (vec![("Authorization", deployment)], "peer_pass_rejected"),
    ];
    for (headers, expected_reason) in auth_cases {
        let mut request = client.get(format!("{base}/api/peer/health"));
        for (name, value) in &headers {
            request = request.header(*name, value.as_str());
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let payload: Value = response.json().await.unwrap();
        assert_eq!(payload["error"], "unauthenticated");
        assert_eq!(payload["detail"], "A peer pass for this agent is required.");
        let audit_text = std::fs::read_to_string(root.join("logs/dashboard-auth.log")).unwrap();
        assert!(
            audit_text.contains(expected_reason),
            "{expected_reason}: {audit_text}"
        );
    }

    // Unknown profile prefix answers the API server's profile_unknown body without forwarding.
    let before = forwarder.requests().len();
    let unknown = client
        .get(format!("{base}/api/peer/p/nosuch/health"))
        .header(header::AUTHORIZATION, bearer("pass-message"))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        unknown.json::<Value>().await.unwrap(),
        json!({"error": "Unknown or unconfigured profile", "code": "profile_unknown"})
    );
    assert_eq!(forwarder.requests().len(), before);

    // Control audit carries the resolved profile for `/p/<profile>/...`.
    forwarder.push_ok(202, json!({"ok": true}), &[]);
    let profiled = client
        .post(format!("{base}/api/peer/p/tester/api/jobs"))
        .header(header::AUTHORIZATION, bearer("pass-control"))
        .json(&json!({"prompt": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(profiled.status(), StatusCode::ACCEPTED);
    let audit_text = std::fs::read_to_string(root.join("logs/dashboard-auth.log")).unwrap();
    let row = audit_text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|row| row["event"] == "peer_control" && row["path"] == "/api/jobs")
        .unwrap();
    assert_eq!(row["profile"], "tester");

    // Invalid JSON on a messaging-fields route is refused before any upstream call.
    let before = forwarder.requests().len();
    let invalid = client
        .post(format!("{base}/api/peer/v1/runs"))
        .header(header::AUTHORIZATION, bearer("pass-control"))
        .header(header::CONTENT_TYPE, "application/json")
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        invalid.json::<Value>().await.unwrap()["error"],
        "invalid_json"
    );
    assert_eq!(forwarder.requests().len(), before);

    // Upstream error mapping: connect failures are retryable 503, auth refusal 502,
    // dropped-after-send 502 with a peer_control audit row.
    forwarder.push(Err(PeerForwardError::Unavailable));
    let unreachable = client
        .post(format!("{base}/api/peer/api/jobs"))
        .header(header::AUTHORIZATION, bearer("pass-control"))
        .json(&json!({"prompt": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unreachable.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(unreachable.headers().get("retry-after").unwrap(), "5");
    assert_eq!(
        unreachable.json::<Value>().await.unwrap()["error"],
        "peer_gateway_unavailable"
    );

    forwarder.push_ok(401, json!({"error": "bad key"}), &[]);
    let auth_refused = client
        .get(format!("{base}/api/peer/health"))
        .header(header::AUTHORIZATION, bearer("pass-message"))
        .send()
        .await
        .unwrap();
    assert_eq!(auth_refused.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        auth_refused.json::<Value>().await.unwrap()["error"],
        "peer_gateway_auth"
    );

    forwarder.push(Err(PeerForwardError::Dropped));
    let dropped = client
        .post(format!("{base}/api/peer/api/jobs"))
        .header(header::AUTHORIZATION, bearer("pass-control"))
        .json(&json!({"prompt": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(dropped.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        dropped.json::<Value>().await.unwrap()["error"],
        "peer_gateway_dropped"
    );
    let audit_text = std::fs::read_to_string(root.join("logs/dashboard-auth.log")).unwrap();
    assert!(
        audit_text.lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|row| {
                row["event"] == "peer_control" && row["path"] == "/api/jobs" && row["status"] == 502
            })
        }),
        "{audit_text}"
    );
    server.abort();
}
