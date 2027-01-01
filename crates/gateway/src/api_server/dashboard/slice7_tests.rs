//! Deterministic loopback tests for dashboard remaining-routers depth slice 7.
//!
//! Covers the Webapp relay proxy (`/api/relay/*` HTTP + WebSocket) through an injectable
//! HTTP/WS transport seam (saved-credential forwarding, browser-header stripping, response
//! hardening, redirect containment, OAuth refresh/401 retry, relay tickets, frames, close codes
//! and connection-removal teardown) and messaging platform runtime-state/posture depth
//! (gateway_state platform entries, stale-runtime suppression, WhatsApp setup view, auth posture
//! from allowlists/allow-all/pairing/dm_policy with profile isolation). No real network or sleeps.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use futures_util::SinkExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::gateway_connections_admin::RelayOAuthTokens;
use super::tests::{
    ScriptedRunner, TOKEN, dashboard, no_redirect_client, spawn_gateway, test_root, test_state,
};
use super::webapp_relay_admin::{
    RelayHttpRequest, RelayHttpResponse, RelaySocket, RelaySocketEvent, RelayTransportError,
    RelayWsDialRequest, WebappRelayTransport,
};

fn admin_client() -> reqwest::Client {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
    );
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()
        .unwrap()
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn state_root(root: &Path) -> PathBuf {
    root.parent().unwrap().parent().unwrap().to_path_buf()
}

fn create_sibling_profile(root: &Path, name: &str, config: &str) -> PathBuf {
    let dir = state_root(root).join("profiles").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.yaml"), config).unwrap();
    dir
}

// ---------------------------------------------------------------------------
// Fake relay transport
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum FakeSent {
    Text(String),
    Binary(Vec<u8>),
    Close { code: u16, reason: String },
}

struct FakeSocket {
    events: mpsc::UnboundedReceiver<RelaySocketEvent>,
    sent: mpsc::UnboundedSender<FakeSent>,
    subprotocol: Option<String>,
}

#[async_trait]
impl RelaySocket for FakeSocket {
    async fn send_text(&mut self, text: String) -> Result<(), ()> {
        self.sent.send(FakeSent::Text(text)).map_err(|_| ())
    }

    async fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), ()> {
        self.sent.send(FakeSent::Binary(bytes)).map_err(|_| ())
    }

    async fn next(&mut self) -> Option<RelaySocketEvent> {
        self.events.recv().await
    }

    async fn close(&mut self, code: u16, reason: String) {
        let _ = self.sent.send(FakeSent::Close { code, reason });
    }

    fn subprotocol(&self) -> Option<String> {
        self.subprotocol.clone()
    }
}

struct FakeWsScript {
    subprotocol: Option<String>,
    error: Option<RelayTransportError>,
    events: Option<mpsc::UnboundedReceiver<RelaySocketEvent>>,
    sent: Option<mpsc::UnboundedSender<FakeSent>>,
}

struct FakeRelayTransport {
    http_requests: Mutex<Vec<RelayHttpRequest>>,
    http_responses: Mutex<Vec<Result<RelayHttpResponse, RelayTransportError>>>,
    ws_dials: Mutex<Vec<RelayWsDialRequest>>,
    ws_scripts: Mutex<Vec<FakeWsScript>>,
}

impl FakeRelayTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            http_requests: Mutex::default(),
            http_responses: Mutex::default(),
            ws_dials: Mutex::default(),
            ws_scripts: Mutex::default(),
        })
    }

    fn push_http(&self, status: u16, headers: &[(&str, &str)], body: Value) {
        self.http_responses
            .lock()
            .unwrap()
            .push(Ok(RelayHttpResponse {
                status,
                headers: headers
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
                body: serde_json::to_vec(&body).unwrap(),
            }));
    }

    fn push_http_error(&self, error: RelayTransportError) {
        self.http_responses.lock().unwrap().push(Err(error));
    }

    fn queue_ws(
        &self,
        subprotocol: Option<&str>,
    ) -> (
        mpsc::UnboundedSender<RelaySocketEvent>,
        mpsc::UnboundedReceiver<FakeSent>,
    ) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (sent_tx, sent_rx) = mpsc::unbounded_channel();
        self.ws_scripts.lock().unwrap().push(FakeWsScript {
            subprotocol: subprotocol.map(str::to_owned),
            error: None,
            events: Some(events_rx),
            sent: Some(sent_tx),
        });
        (events_tx, sent_rx)
    }

    fn queue_ws_error(&self, error: RelayTransportError) {
        self.ws_scripts.lock().unwrap().push(FakeWsScript {
            subprotocol: None,
            error: Some(error),
            events: None,
            sent: None,
        });
    }

    fn http_requests(&self) -> Vec<RelayHttpRequest> {
        self.http_requests.lock().unwrap().clone()
    }

    fn ws_dials(&self) -> Vec<RelayWsDialRequest> {
        self.ws_dials.lock().unwrap().clone()
    }
}

#[async_trait]
impl WebappRelayTransport for FakeRelayTransport {
    async fn send_http(
        &self,
        request: RelayHttpRequest,
    ) -> Result<RelayHttpResponse, RelayTransportError> {
        self.http_requests.lock().unwrap().push(request);
        let mut responses = self.http_responses.lock().unwrap();
        if responses.is_empty() {
            return Ok(RelayHttpResponse {
                status: 200,
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body: b"{}".to_vec(),
            });
        }
        responses.remove(0)
    }

    async fn dial_ws(
        &self,
        request: RelayWsDialRequest,
    ) -> Result<Box<dyn RelaySocket>, RelayTransportError> {
        self.ws_dials.lock().unwrap().push(request);
        let mut scripts = self.ws_scripts.lock().unwrap();
        if scripts.is_empty() {
            return Err(RelayTransportError::Unreachable(
                "No fake socket scripted".to_owned(),
            ));
        }
        let script = scripts.remove(0);
        if let Some(error) = script.error {
            return Err(error);
        }
        Ok(Box::new(FakeSocket {
            events: script.events.expect("events"),
            sent: script.sent.expect("sent"),
            subprotocol: script.subprotocol,
        }))
    }
}

async fn save_connection(client: &reqwest::Client, base: &str, payload: Value) -> Value {
    let response = client
        .post(format!("{base}/api/gateway-connections"))
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{payload}");
    response.json::<Value>().await.unwrap()
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn ws_url(base: &str, path_and_query: &str) -> String {
    format!(
        "ws://{}{}",
        base.strip_prefix("http://").unwrap_or(base),
        path_and_query
    )
}

async fn relay_ticket(client: &reqwest::Client, base: &str) -> String {
    let response = client
        .post(format!("{base}/api/webapp/socket-ticket?socket=relay"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    body["ticket"].as_str().unwrap().to_owned()
}

async fn ws_recv<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>) -> Message
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::time::timeout(Duration::from_secs(5), futures_util::StreamExt::next(ws))
        .await
        .expect("ws frame timed out")
        .expect("ws stream ended")
        .expect("ws frame error")
}

// ---------------------------------------------------------------------------
// Relay HTTP
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dashboard_webapp_relay_http_forwarding_hardening_and_oauth_refresh() {
    let (_dir, root) = test_root();
    let state_root = state_root(&root);
    let dash = dashboard(None);
    dash.set_ui_surface("webapp");
    let transport = FakeRelayTransport::new();
    dash.set_webapp_relay_transport(transport.clone());
    let state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    // Auth gate covers the relay prefix.
    assert_eq!(
        anonymous
            .get(format!("{base}/api/relay/other/api/profiles"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Saved connections: token remote with custom header, oauth remote, SSH.
    save_connection(
        &client,
        &base,
        json!({
            "kind": "remote",
            "label": "Other",
            "url": "http://other.lan:8000",
            "authMode": "token",
            "token": "saved-token-0123456789",
            "headers": {"CF-Access-Client-Id": "edge-id"}
        }),
    )
    .await;
    save_connection(
        &client,
        &base,
        json!({
            "kind": "remote",
            "label": "Signed",
            "url": "http://signed.lan:8100",
            "authMode": "oauth"
        }),
    )
    .await;
    save_connection(
        &client,
        &base,
        json!({"kind": "ssh", "label": "Box", "host": "box.example", "user": "u"}),
    )
    .await;

    // Local, unknown and SSH connections are not relayed; other surfaces answer 404.
    assert_eq!(
        client
            .get(format!("{base}/api/relay/local/api/profiles"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .get(format!("{base}/api/relay/nope/api/profiles"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let ssh_refused = client
        .get(format!("{base}/api/relay/box/api/profiles"))
        .send()
        .await
        .unwrap();
    assert_eq!(ssh_refused.status(), StatusCode::CONFLICT);
    let ssh_refused: Value = ssh_refused.json().await.unwrap();
    assert_eq!(ssh_refused["error"], json!("relay_reconnect"));
    dash.set_ui_surface("gateway");
    assert_eq!(
        client
            .get(format!("{base}/api/relay/other/api/profiles"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    dash.set_ui_surface("webapp");

    // Sec-Fetch-Site: only same-origin or absent passes, refused before any upstream call.
    for site in ["cross-site", "same-site", "none"] {
        let refused = client
            .get(format!("{base}/api/relay/other/api/profiles"))
            .header("Sec-Fetch-Site", site)
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{site}");
    }
    assert!(transport.http_requests().is_empty());

    // Target validation: another relay or scheme-relative path is refused 400.
    assert_eq!(
        client
            .get(format!("{base}/api/relay/other/api/relay/other/x"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .get(format!("{base}/api/relay/other//evil"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(transport.http_requests().is_empty());

    // Forwarded request carries the saved credential + headers and strips browser credentials.
    transport.push_http(
        200,
        &[
            ("Content-Type", "application/json"),
            ("Set-Cookie", "edge=sticky; Path=/"),
            ("Service-Worker-Allowed", "/"),
            ("Cache-Control", "public, max-age=31536000"),
            ("ETag", "\"v1\""),
            ("Strict-Transport-Security", "max-age=1"),
        ],
        json!({"profiles": [{"name": "default"}]}),
    );
    let reached = client
        .get(format!("{base}/api/relay/other/api/profiles?x=1"))
        .header("Cookie", "hermes_session_at=browser-login")
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("X-Forwarded-For", "10.0.0.9")
        .header("Origin", "http://origin.example")
        .header("Referer", "http://referer.example")
        .header("Sec-Fetch-Site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(reached.status(), StatusCode::OK);
    assert_eq!(
        reached
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap(),
        "sandbox"
    );
    assert_eq!(
        reached
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        reached.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    for header in [
        "set-cookie",
        "service-worker-allowed",
        "etag",
        "strict-transport-security",
    ] {
        assert!(reached.headers().get(header).is_none(), "{header}");
    }
    let body: Value = reached.json().await.unwrap();
    assert_eq!(body["profiles"][0]["name"], json!("default"));
    let sent = transport.http_requests().pop().unwrap();
    assert_eq!(sent.method, "GET");
    assert_eq!(sent.url, "http://other.lan:8000/api/profiles?x=1");
    assert_eq!(
        header_value(&sent.headers, "X-Hermes-Session-Token"),
        Some("saved-token-0123456789")
    );
    assert_eq!(
        header_value(&sent.headers, "CF-Access-Client-Id"),
        Some("edge-id")
    );
    for dropped in [
        "Cookie",
        "Authorization",
        "X-Forwarded-For",
        "Origin",
        "Referer",
    ] {
        assert!(header_value(&sent.headers, dropped).is_none(), "{dropped}");
    }

    // Upstream 401 means the saved credential no longer works -> relay_reconnect 409.
    transport.push_http(
        401,
        &[("Content-Type", "application/json")],
        json!({"error": "unauthenticated"}),
    );
    let refused = client
        .get(format!("{base}/api/relay/other/api/profiles"))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let refused: Value = refused.json().await.unwrap();
    assert_eq!(refused["error"], json!("relay_reconnect"));
    assert!(
        refused["detail"]
            .as_str()
            .unwrap()
            .contains("no longer accepts the saved credential")
    );

    // Transport failure -> relay_unreachable 502.
    transport.push_http_error(RelayTransportError::Unreachable(
        "connection refused".to_owned(),
    ));
    let unreachable = client
        .get(format!("{base}/api/relay/other/api/profiles"))
        .send()
        .await
        .unwrap();
    assert_eq!(unreachable.status(), StatusCode::BAD_GATEWAY);
    let unreachable: Value = unreachable.json().await.unwrap();
    assert_eq!(unreachable["error"], json!("relay_unreachable"));

    // Redirects stay under the relay prefix; dot segments resolve against the remote gateway.
    for (to, expected) in [
        (
            "http://other.lan:8000/../../../api/gateway/restart",
            "/api/relay/other/api/gateway/restart",
        ),
        ("/a/../b?x=1", "/api/relay/other/b?x=1"),
        ("/a/%2E/b/.", "/api/relay/other/a/b/"),
        ("/a/b/..", "/api/relay/other/a/"),
    ] {
        transport.push_http(307, &[("Location", to)], json!({}));
        let response = client
            .get(format!("{base}/api/relay/other/redirect"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT, "{to}");
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            expected,
            "{to}"
        );
    }
    transport.push_http(307, &[("Location", "/a/../b?x=1")], json!({}));
    let prefixed = client
        .get(format!("{base}/api/relay/other/redirect"))
        .header("x-forwarded-prefix", "/pre/fix/")
        .send()
        .await
        .unwrap();
    assert_eq!(
        prefixed.headers().get(header::LOCATION).unwrap(),
        "/pre/fix/api/relay/other/b?x=1"
    );

    for hidden in [
        "/.\t./.\t./../api/gateway/restart",
        "/..\\..\\api/gateway/restart",
        "/ok\n/x",
        "/a b",
        "../../api/gateway/restart",
        "https://attacker.example/phish",
    ] {
        transport.push_http(302, &[("Location", hidden)], json!({}));
        let refused = client
            .get(format!("{base}/api/relay/other/redirect"))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_GATEWAY, "{hidden:?}");
        assert!(
            refused.headers().get(header::LOCATION).is_none(),
            "{hidden:?}"
        );
        let body: Value = refused.json().await.unwrap();
        assert_eq!(body["error"], json!("relay_redirect"), "{hidden:?}");
    }

    // OAuth unsigned connection asks for sign-in (409, no upstream call).
    let before_unsigned = transport.http_requests().len();
    let unsigned = client
        .get(format!("{base}/api/relay/signed/api/profiles"))
        .send()
        .await
        .unwrap();
    assert_eq!(unsigned.status(), StatusCode::CONFLICT);
    let unsigned: Value = unsigned.json().await.unwrap();
    assert_eq!(unsigned["error"], json!("relay_reconnect"));
    assert_eq!(transport.http_requests().len(), before_unsigned);

    // OAuth near expiry refreshes through the remote before relaying.
    let signed_id = "signed";
    super::gateway_connections_admin::relay_write_oauth_tokens(
        &state_root,
        signed_id,
        json!({
            "accessToken": "old-access",
            "refreshToken": "old-refresh",
            "expiresAt": now_secs() - 10,
            "provider": "nous",
            "userId": "u1"
        }),
        "http://signed.lan:8100",
    )
    .unwrap();
    transport.push_http(
        200,
        &[("Content-Type", "application/json")],
        json!({
            "access_token": "fresh-access",
            "refresh_token": "fresh-refresh",
            "expires_at": now_secs() + 900,
            "provider": "nous",
            "user_id": "u1"
        }),
    );
    transport.push_http(
        200,
        &[("Content-Type", "application/json")],
        json!({"profiles": []}),
    );
    let refreshed = client
        .get(format!("{base}/api/relay/signed/api/profiles"))
        .send()
        .await
        .unwrap();
    assert_eq!(refreshed.status(), StatusCode::OK);
    let requests = transport.http_requests();
    let refresh_request = &requests[requests.len() - 2];
    let actual_request = &requests[requests.len() - 1];
    assert_eq!(refresh_request.method, "POST");
    assert_eq!(
        refresh_request.url,
        "http://signed.lan:8100/auth/native/refresh"
    );
    let refresh_body: Value =
        serde_json::from_slice(refresh_request.body.as_ref().unwrap()).unwrap();
    assert_eq!(refresh_body["refresh_token"], json!("old-refresh"));
    assert_eq!(refresh_body["provider"], json!("nous"));
    assert_eq!(
        header_value(&actual_request.headers, "Authorization"),
        Some("Bearer fresh-access")
    );
    let snapshot = super::gateway_connections_admin::relay_snapshot(&state_root, signed_id)
        .unwrap()
        .unwrap();
    let tokens: RelayOAuthTokens = snapshot.oauth.unwrap();
    assert_eq!(tokens.access_token, "fresh-access");
    assert_eq!(tokens.refresh_token, "fresh-refresh");

    // A remote 401 on a body-less GET earns one forced refresh; a request with a body does not.
    transport.push_http(401, &[], json!({}));
    transport.push_http(
        200,
        &[("Content-Type", "application/json")],
        json!({
            "access_token": "fresh-access-2",
            "refresh_token": "fresh-refresh-2",
            "expires_at": now_secs() + 900,
            "provider": "nous",
            "user_id": "u1"
        }),
    );
    transport.push_http(
        200,
        &[("Content-Type", "application/json")],
        json!({"profiles": []}),
    );
    let retried = client
        .get(format!("{base}/api/relay/signed/api/profiles"))
        .send()
        .await
        .unwrap();
    assert_eq!(retried.status(), StatusCode::OK);
    let requests = transport.http_requests();
    let last_three = &requests[requests.len() - 3..];
    assert_eq!(
        header_value(&last_three[0].headers, "Authorization"),
        Some("Bearer fresh-access")
    );
    assert_eq!(
        last_three[1].url,
        "http://signed.lan:8100/auth/native/refresh"
    );
    assert_eq!(
        header_value(&last_three[2].headers, "Authorization"),
        Some("Bearer fresh-access-2")
    );

    transport.push_http(401, &[], json!({}));
    let before = transport.http_requests().len();
    let body_refused = client
        .post(format!("{base}/api/relay/signed/api/profiles"))
        .json(&json!({"hello": "world"}))
        .send()
        .await
        .unwrap();
    assert_eq!(body_refused.status(), StatusCode::CONFLICT);
    let requests = transport.http_requests();
    assert_eq!(requests.len(), before + 1);
    assert_eq!(
        serde_json::from_slice::<Value>(requests.last().unwrap().body.as_ref().unwrap()).unwrap(),
        json!({"hello": "world"})
    );
}

// ---------------------------------------------------------------------------
// Relay WebSocket
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dashboard_webapp_relay_websocket_tickets_frames_close_and_removal() {
    let (_dir, root) = test_root();
    let state_root = state_root(&root);
    let dash = dashboard(None);
    dash.set_ui_surface("webapp");
    let transport = FakeRelayTransport::new();
    dash.set_webapp_relay_transport(transport.clone());
    let state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    save_connection(
        &client,
        &base,
        json!({
            "kind": "remote",
            "label": "Other",
            "url": "http://other.lan:8000",
            "authMode": "token",
            "token": "saved-ws-token-0123456789"
        }),
    )
    .await;

    // Missing, forged, wrong-socket and wrong-origin tickets are refused before dialing.
    for (query, origin) in [
        ("", Some(base.clone())),
        ("?relay_ticket=forged", Some(base.clone())),
        ("", None),
        ("", Some("http://evil.example".to_owned())),
    ] {
        let mut request = ws_url(
            &base,
            &format!("/api/relay/other/api/audio/speak-stream{query}"),
        )
        .into_client_request()
        .unwrap();
        if let Some(origin) = origin.clone() {
            request
                .headers_mut()
                .insert("Origin", HeaderValue::from_str(&origin).unwrap());
        }
        assert!(
            tokio_tungstenite::connect_async(request).await.is_err(),
            "{query} {origin:?}"
        );
    }
    let generic_ticket: Value = client
        .post(format!("{base}/api/auth/ws-ticket?socket=gateway"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let generic_ticket = generic_ticket["ticket"].as_str().unwrap();
    let mut wrong_socket = ws_url(
        &base,
        &format!("/api/relay/other/api/audio/speak-stream?relay_ticket={generic_ticket}"),
    )
    .into_client_request()
    .unwrap();
    wrong_socket
        .headers_mut()
        .insert("Origin", HeaderValue::from_str(&base).unwrap());
    assert!(
        tokio_tungstenite::connect_async(wrong_socket)
            .await
            .is_err()
    );
    assert!(transport.ws_dials().is_empty());

    // A failed upstream dial refuses the browser upgrade without leaking details.
    transport.queue_ws_error(RelayTransportError::Unreachable("dial refused".to_owned()));
    let ticket = relay_ticket(&client, &base).await;
    let mut failed_dial = ws_url(
        &base,
        &format!("/api/relay/other/api/audio/speak-stream?relay_ticket={ticket}"),
    )
    .into_client_request()
    .unwrap();
    failed_dial
        .headers_mut()
        .insert("Origin", HeaderValue::from_str(&base).unwrap());
    assert!(tokio_tungstenite::connect_async(failed_dial).await.is_err());
    assert_eq!(transport.ws_dials().len(), 1);
    transport.ws_dials.lock().unwrap().clear();

    // A live relayed socket opens with the minted relay ticket, drops browser credentials and
    // carries frames + the remote close with its code/reason.
    let (up_events, mut sent) = transport.queue_ws(Some("chat"));
    let ticket = relay_ticket(&client, &base).await;
    let mut request = ws_url(
        &base,
        &format!(
            "/api/relay/other/api/audio/speak-stream?foo=1&token=browser-token&relay_ticket={ticket}"
        ),
    )
    .into_client_request()
    .unwrap();
    request
        .headers_mut()
        .insert("Origin", HeaderValue::from_str(&base).unwrap());
    request.headers_mut().insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static("chat, other"),
    );
    let (mut ws, response) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(
        response.headers().get("sec-websocket-protocol").unwrap(),
        "chat"
    );
    let dial = transport.ws_dials().pop().expect("dial");
    assert!(
        dial.url
            .starts_with("ws://other.lan:8000/api/audio/speak-stream?foo=1&token=")
    );
    assert!(dial.url.contains("saved-ws-token-0123456789"));
    assert!(!dial.url.contains("relay_ticket"));
    assert!(!dial.url.contains("browser-token"));
    assert_eq!(
        dial.subprotocols,
        vec!["chat".to_owned(), "other".to_owned()]
    );
    assert_eq!(
        header_value(&dial.headers, "Origin"),
        Some("http://other.lan:8000")
    );
    assert!(header_value(&dial.headers, "Cookie").is_none());
    assert!(header_value(&dial.headers, "Authorization").is_none());
    assert!(header_value(&dial.headers, "X-Hermes-Session-Token").is_none());

    ws.send(Message::Text(json!({"text": "hi"}).to_string().into()))
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), sent.recv())
            .await
            .unwrap()
            .unwrap(),
        FakeSent::Text(json!({"text": "hi"}).to_string())
    );
    up_events
        .send(RelaySocketEvent::Text(
            json!({"echo": {"text": "hi"}}).to_string(),
        ))
        .unwrap();
    match ws_recv(&mut ws).await {
        Message::Text(text) => {
            assert_eq!(
                serde_json::from_str::<Value>(text.as_str()).unwrap(),
                json!({"echo": {"text": "hi"}})
            );
        }
        other => panic!("unexpected frame {other:?}"),
    }
    up_events
        .send(RelaySocketEvent::Binary(vec![1, 2, 3]))
        .unwrap();
    assert_eq!(
        ws_recv(&mut ws).await,
        Message::Binary(vec![1, 2, 3].into())
    );
    up_events
        .send(RelaySocketEvent::Close {
            code: Some(4401),
            reason: "Signed out there".to_owned(),
        })
        .unwrap();
    match ws_recv(&mut ws).await {
        Message::Close(Some(frame)) => {
            assert_eq!(u16::from(frame.code), 4401);
            assert_eq!(frame.reason.as_str(), "Signed out there");
        }
        other => panic!("unexpected close frame {other:?}"),
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), sent.recv())
        .await
        .ok();

    // Removing the connection closes its live relayed socket with 4404.
    let (up_events, _sent) = transport.queue_ws(None);
    let ticket = relay_ticket(&client, &base).await;
    let mut request = ws_url(
        &base,
        &format!("/api/relay/other/api/audio/speak-stream?relay_ticket={ticket}"),
    )
    .into_client_request()
    .unwrap();
    request
        .headers_mut()
        .insert("Origin", HeaderValue::from_str(&base).unwrap());
    let (mut ws, _response) = tokio_tungstenite::connect_async(request).await.unwrap();
    up_events
        .send(RelaySocketEvent::Text("ready".to_owned()))
        .unwrap();
    assert!(matches!(ws_recv(&mut ws).await, Message::Text(text) if text == "ready"));
    assert_eq!(
        client
            .delete(format!("{base}/api/gateway-connections/other"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    match ws_recv(&mut ws).await {
        Message::Close(Some(frame)) => {
            assert_eq!(u16::from(frame.code), 4404);
            assert_eq!(frame.reason.as_str(), "Gateway removed");
        }
        other => panic!("unexpected close frame {other:?}"),
    }

    // Re-pointing an existing connection also closes its relayed socket.
    save_connection(
        &client,
        &base,
        json!({
            "kind": "remote",
            "label": "Other",
            "url": "http://other.lan:8000",
            "authMode": "token",
            "token": "saved-ws-token-0123456789"
        }),
    )
    .await;
    let (up_events, _sent) = transport.queue_ws(None);
    let ticket = relay_ticket(&client, &base).await;
    let mut request = ws_url(
        &base,
        &format!("/api/relay/other/api/audio/speak-stream?relay_ticket={ticket}"),
    )
    .into_client_request()
    .unwrap();
    request
        .headers_mut()
        .insert("Origin", HeaderValue::from_str(&base).unwrap());
    let (mut ws, _response) = tokio_tungstenite::connect_async(request).await.unwrap();
    up_events
        .send(RelaySocketEvent::Text("ready".to_owned()))
        .unwrap();
    assert!(matches!(ws_recv(&mut ws).await, Message::Text(text) if text == "ready"));
    save_connection(
        &client,
        &base,
        json!({
            "id": "other",
            "kind": "remote",
            "label": "Other",
            "url": "http://other2.lan:8001",
            "authMode": "token",
            "token": "saved-ws-token-0123456789"
        }),
    )
    .await;
    match ws_recv(&mut ws).await {
        Message::Close(Some(frame)) => {
            assert_eq!(u16::from(frame.code), 4404);
            assert_eq!(frame.reason.as_str(), "Gateway removed");
        }
        other => panic!("unexpected close frame {other:?}"),
    }

    // OAuth connections mint a remote socket ticket instead of sending the bearer on the URL.
    save_connection(
        &client,
        &base,
        json!({
            "kind": "remote",
            "label": "Signed",
            "url": "http://signed.lan:8100",
            "authMode": "oauth"
        }),
    )
    .await;
    super::gateway_connections_admin::relay_write_oauth_tokens(
        &state_root,
        "signed",
        json!({
            "accessToken": "oauth-access",
            "refreshToken": "oauth-refresh",
            "expiresAt": now_secs() + 900,
            "provider": "nous",
            "userId": "u1"
        }),
        "http://signed.lan:8100",
    )
    .unwrap();
    transport.push_http(
        200,
        &[("Content-Type", "application/json")],
        json!({"ticket": "remote-socket-ticket"}),
    );
    let (up_events, _sent) = transport.queue_ws(None);
    let ticket = relay_ticket(&client, &base).await;
    let mut request = ws_url(
        &base,
        &format!("/api/relay/signed/api/audio/speak-stream?relay_ticket={ticket}"),
    )
    .into_client_request()
    .unwrap();
    request
        .headers_mut()
        .insert("Origin", HeaderValue::from_str(&base).unwrap());
    let (mut ws, _response) = tokio_tungstenite::connect_async(request).await.unwrap();
    let ticket_request = transport.http_requests().pop().unwrap();
    assert_eq!(ticket_request.method, "POST");
    assert_eq!(
        ticket_request.url,
        "http://signed.lan:8100/api/auth/ws-ticket"
    );
    assert_eq!(
        header_value(&ticket_request.headers, "Authorization"),
        Some("Bearer oauth-access")
    );
    let dial = transport.ws_dials().last().unwrap().clone();
    assert!(dial.url.starts_with("wss://") || dial.url.starts_with("ws://"));
    assert!(
        dial.url
            .contains("ws://signed.lan:8100/api/audio/speak-stream?ticket=remote-socket-ticket")
    );
    assert!(header_value(&dial.headers, "Authorization").is_none());
    up_events
        .send(RelaySocketEvent::Close {
            code: Some(1000),
            reason: "done".to_owned(),
        })
        .unwrap();
    let _ = ws_recv(&mut ws).await;
}

// ---------------------------------------------------------------------------
// Messaging runtime state + auth posture
// ---------------------------------------------------------------------------

fn gateway_state_doc(pid: i64, state: &str, platforms: Value) -> String {
    json!({
        "kind": "gateway",
        "pid": pid,
        "gateway_state": state,
        "updated_at": "2026-01-01T00:00:00+00:00",
        "platforms": platforms,
    })
    .to_string()
}

#[tokio::test]
async fn dashboard_messaging_runtime_state_stale_runtime_and_auth_posture() {
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "platforms:\n  telegram:\n    enabled: true\n  whatsapp:\n    enabled: true\n    home_channel:\n      id: chat-1\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".env"),
        "TELEGRAM_BOT_TOKEN=123456:token\nWHATSAPP_ENABLED=true\nWHATSAPP_MODE=self-chat\nWHATSAPP_ALLOWED_USERS=42\n",
    )
    .unwrap();
    let live_pid = i64::from(std::process::id());
    std::fs::write(
        root.join("gateway_state.json"),
        gateway_state_doc(
            live_pid,
            "running",
            json!({
                "telegram": {"state": "connected", "updated_at": "2026-01-01T00:00:01+00:00"},
                "whatsapp": {"state": "connected"}
            }),
        ),
    )
    .unwrap();
    let dash = dashboard(None);
    let state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let payload: Value = client
        .get(format!("{base}/api/messaging/platforms"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = |payload: &Value, id: &str| -> Value {
        payload["platforms"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap()
            .clone()
    };
    let telegram = row(&payload, "telegram");
    assert_eq!(telegram["state"], json!("connected"));
    assert_eq!(telegram["gateway_running"], json!(true));
    assert_eq!(telegram["error_code"], Value::Null);
    assert_eq!(telegram["updated_at"], json!("2026-01-01T00:00:01+00:00"));
    assert!(telegram.get("auth_posture").is_none());
    let whatsapp = row(&payload, "whatsapp");
    assert_eq!(whatsapp["home_channel"], json!({"id": "chat-1"}));
    assert_eq!(
        whatsapp["whatsapp_setup"],
        json!({
            "mode": "self-chat",
            "allowed_users_set": true,
            "home_channel_set": true
        })
    );

    // Test button answers auth posture: deny_all -> allowlist -> open -> gateway open -> pairing.
    async fn test_platform(client: &reqwest::Client, base: &str) -> Value {
        let response = client
            .post(format!("{base}/api/messaging/platforms/telegram/test"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.json::<Value>().await.unwrap()
    }
    let denied = test_platform(&client, &base).await;
    assert_eq!(denied["ok"], json!(true));
    assert_eq!(denied["state"], json!("connected"));
    assert_eq!(denied["auth_posture"], json!("deny_all"));
    assert!(
        denied["message"]
            .as_str()
            .unwrap()
            .contains("TELEGRAM_ALLOWED_USERS")
    );

    std::fs::write(
        root.join(".env"),
        "TELEGRAM_BOT_TOKEN=123456:token\nTELEGRAM_ALLOWED_USERS=42, 43\n",
    )
    .unwrap();
    let allowlisted = test_platform(&client, &base).await;
    assert_eq!(allowlisted["auth_posture"], json!("allowlist"));
    assert!(
        allowlisted["message"]
            .as_str()
            .unwrap()
            .contains("2 users allowlisted via TELEGRAM_ALLOWED_USERS")
    );

    std::fs::write(
        root.join(".env"),
        "TELEGRAM_BOT_TOKEN=123456:token\nTELEGRAM_ALLOW_ALL_USERS=true\n",
    )
    .unwrap();
    let open = test_platform(&client, &base).await;
    assert_eq!(open["auth_posture"], json!("open"));
    assert!(
        open["message"]
            .as_str()
            .unwrap()
            .contains("Telegram is open: TELEGRAM_ALLOW_ALL_USERS is set.")
    );

    std::fs::write(
        root.join(".env"),
        "TELEGRAM_BOT_TOKEN=123456:token\nGATEWAY_ALLOW_ALL_USERS=true\n",
    )
    .unwrap();
    let gateway_open = test_platform(&client, &base).await;
    assert_eq!(gateway_open["auth_posture"], json!("open"));
    assert!(
        gateway_open["message"]
            .as_str()
            .unwrap()
            .contains("Gateway is open: GATEWAY_ALLOW_ALL_USERS is set.")
    );

    std::fs::write(
        root.join(".env"),
        "TELEGRAM_BOT_TOKEN=123456:token\nGATEWAY_ALLOWED_USERS=42\n",
    )
    .unwrap();
    let gateway_allowlist = test_platform(&client, &base).await;
    assert_eq!(gateway_allowlist["auth_posture"], json!("allowlist"));
    assert!(
        gateway_allowlist["message"]
            .as_str()
            .unwrap()
            .contains("GATEWAY_ALLOWED_USERS")
    );

    // Pairing approval is a first-class grant; pending requests mention approval but stay deny_all.
    let store = crate::pairing::PairingStore::open(&root, Some("tester")).unwrap();
    let code = store
        .generate_code("telegram", "42", "operator")
        .unwrap()
        .unwrap();
    assert!(store.approve_code("telegram", &code).unwrap().is_some());
    std::fs::write(root.join(".env"), "TELEGRAM_BOT_TOKEN=123456:token\n").unwrap();
    let paired = test_platform(&client, &base).await;
    assert_eq!(paired["auth_posture"], json!("pairing"));
    assert!(
        paired["message"]
            .as_str()
            .unwrap()
            .contains("1 user paired")
    );
    assert!(store.revoke("telegram", "42").unwrap());
    let _ = store.generate_code("telegram", "77", "pending").unwrap();
    let pending = test_platform(&client, &base).await;
    assert_eq!(pending["auth_posture"], json!("deny_all"));
    assert!(
        pending["message"]
            .as_str()
            .unwrap()
            .contains("1 pairing request pending approval")
    );
    store.clear_pending(Some("telegram")).unwrap();

    // dm_policy allowlist counts as a configured allow_from policy.
    std::fs::write(
        root.join("config.yaml"),
        "platforms:\n  telegram:\n    enabled: true\n    extra:\n      dm_policy: allowlist\n",
    )
    .unwrap();
    let policy = test_platform(&client, &base).await;
    assert_eq!(policy["auth_posture"], json!("allowlist"));
    assert!(
        policy["message"]
            .as_str()
            .unwrap()
            .contains("configured allow_from policy")
    );

    // Running gateway without a per-platform entry reads pending_restart.
    std::fs::write(
        root.join("gateway_state.json"),
        gateway_state_doc(live_pid, "running", json!({})),
    )
    .unwrap();
    let pending_restart: Value = client
        .get(format!("{base}/api/messaging/platforms"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        row(&pending_restart, "telegram")["state"],
        json!("pending_restart")
    );
    let pending_restart_test = test_platform(&client, &base).await;
    assert_eq!(pending_restart_test["ok"], json!(false));
    assert!(
        pending_restart_test["message"]
            .as_str()
            .unwrap()
            .contains("gateway has not reported a connection yet")
    );

    // A stopped gateway's stale per-platform failure is history, not current state.
    std::fs::write(
        root.join("gateway_state.json"),
        json!({
            "kind": "gateway",
            "pid": 999_999_999_i64,
            "gateway_state": "stopped",
            "exit_reason": "shutdown",
            "platforms": {
                "telegram": {
                    "state": "fatal",
                    "error_code": "missing_credentials",
                    "error_message": "No bot token configured",
                    "writer_pid": 999_999_999_i64
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let stopped: Value = client
        .get(format!("{base}/api/messaging/platforms"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let telegram_stopped = row(&stopped, "telegram");
    assert_eq!(telegram_stopped["gateway_running"], json!(false));
    assert_eq!(telegram_stopped["configured"], json!(true));
    assert_eq!(telegram_stopped["state"], json!("gateway_stopped"));
    assert_eq!(telegram_stopped["error_code"], Value::Null);
    assert_eq!(telegram_stopped["error_message"], Value::Null);

    // Operator-stopped startup failure stays stopped; a retained startup_failed keeps its reason.
    std::fs::write(
        root.join("gateway_state.json"),
        json!({
            "kind": "gateway",
            "pid": 999_999_999_i64,
            "gateway_state": "startup_failed",
            "desired_state": "stopped",
            "exit_reason": "Port 8642 already in use",
            "platforms": {}
        })
        .to_string(),
    )
    .unwrap();
    let operator_stopped: Value = client
        .get(format!("{base}/api/messaging/platforms"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        row(&operator_stopped, "telegram")["state"],
        json!("gateway_stopped")
    );
    std::fs::write(
        root.join("gateway_state.json"),
        json!({
            "kind": "gateway",
            "pid": 999_999_999_i64,
            "gateway_state": "startup_failed",
            "exit_reason": "Port 8642 already in use",
            "platforms": {}
        })
        .to_string(),
    )
    .unwrap();
    let startup_failed: Value = client
        .get(format!("{base}/api/messaging/platforms"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let telegram_or_failed = row(&startup_failed, "telegram");
    assert_eq!(telegram_or_failed["state"], json!("startup_failed"));
    assert_eq!(telegram_or_failed["error_code"], json!("startup_failed"));
    assert_eq!(
        telegram_or_failed["error_message"],
        json!("Port 8642 already in use")
    );

    // Profile-scoped posture reads only the target profile's env/config, never the root allowlist.
    let worker = create_sibling_profile(
        &root,
        "worker",
        "platforms:\n  telegram:\n    enabled: true\n",
    );
    std::fs::write(worker.join(".env"), "TELEGRAM_BOT_TOKEN=worker-token\n").unwrap();
    std::fs::write(
        worker.join("gateway_state.json"),
        gateway_state_doc(
            live_pid,
            "running",
            json!({"telegram": {"state": "connected"}}),
        ),
    )
    .unwrap();
    std::fs::write(
        root.join(".env"),
        "TELEGRAM_BOT_TOKEN=root-token\nTELEGRAM_ALLOWED_USERS=111,222\n",
    )
    .unwrap();
    std::fs::write(
        root.join("gateway_state.json"),
        gateway_state_doc(
            live_pid,
            "running",
            json!({"telegram": {"state": "connected"}}),
        ),
    )
    .unwrap();
    let worker_denied: Value = client
        .post(format!(
            "{base}/api/messaging/platforms/telegram/test?profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(worker_denied["auth_posture"], json!("deny_all"));
    std::fs::write(
        worker.join(".env"),
        "TELEGRAM_BOT_TOKEN=worker-token\nTELEGRAM_ALLOWED_USERS=7\n",
    )
    .unwrap();
    let worker_allowed: Value = client
        .post(format!(
            "{base}/api/messaging/platforms/telegram/test?profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(worker_allowed["auth_posture"], json!("allowlist"));
    assert!(
        worker_allowed["message"]
            .as_str()
            .unwrap()
            .contains("TELEGRAM_ALLOWED_USERS")
    );
}
