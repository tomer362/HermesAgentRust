use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hermes_contracts::{Message, TokenUsage, ToolCall, TurnEvent};
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
use hermes_rpc::transport::serve_websocket;
use hermes_rpc::{BatteryBackend, BatteryReading, RpcError, RpcServer, serve_stdio};
use hermes_runtime::clock::FakeClock;
use hermes_runtime::subagent::{
    BackgroundDispatchOptions, BackgroundRunRequest, BackgroundSubagentRegistry,
    BackgroundSubagentRunner, SubagentTask,
};
use hermes_tui::app::{App, Effect, LocalAction, RequestTag};
use hermes_tui::client::ClientIncoming;
use hermes_tui::protocol::{GatewayEvent, parse_event_params};
use hermes_tui::transport::{FrameIo, StdioFrameIo, TransportError};
use hermes_tui::ui::render_app_to_string;
use hermes_tui::{RpcClient, spawn_client};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream, ReadHalf,
    WriteHalf,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

fn write_fixture(dir: &tempfile::TempDir, steps: &str) -> PathBuf {
    let path = dir.path().join("fixture.json");
    std::fs::write(&path, steps).expect("write fixture");
    path
}

struct KillableIo<R, W> {
    inner: StdioFrameIo<R, W>,
    alive: Arc<AtomicBool>,
}

#[async_trait]
impl<R, W> FrameIo for KillableIo<R, W>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send,
{
    async fn send_frame(&mut self, frame: Value) -> Result<(), TransportError> {
        if !self.alive.load(Ordering::Relaxed) {
            return Err(TransportError::Io("simulated disconnect".to_owned()));
        }
        self.inner.send_frame(frame).await
    }

    async fn recv_frame(&mut self) -> Result<Option<Value>, TransportError> {
        if !self.alive.load(Ordering::Relaxed) {
            return Err(TransportError::Io("simulated disconnect".to_owned()));
        }
        self.inner.recv_frame().await
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        self.inner.close().await
    }
}

fn stdio_client(server: RpcServer) -> (RpcClient, UnboundedReceiver<ClientIncoming>) {
    let (client_io, server_io) = tokio::io::duplex(512 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    tokio::spawn(async move {
        let _ = serve_stdio(server, server_read, server_write).await;
    });
    let (client_read, client_write) = tokio::io::split(client_io);
    let connection = spawn_client(Box::new(StdioFrameIo::new(client_read, client_write)));
    (connection.client, connection.incoming)
}

fn killable_stdio_client(
    server: RpcServer,
    alive: Arc<AtomicBool>,
) -> (RpcClient, UnboundedReceiver<ClientIncoming>) {
    let (client_io, server_io) = tokio::io::duplex(512 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    tokio::spawn(async move {
        let _ = serve_stdio(server, server_read, server_write).await;
    });
    let (client_read, client_write) = tokio::io::split(client_io);
    let inner: StdioFrameIo<ReadHalf<DuplexStream>, WriteHalf<DuplexStream>> =
        StdioFrameIo::new(client_read, client_write);
    let connection = spawn_client(Box::new(KillableIo { inner, alive }));
    (connection.client, connection.incoming)
}

async fn next_incoming(incoming: &mut UnboundedReceiver<ClientIncoming>) -> ClientIncoming {
    tokio::time::timeout(Duration::from_secs(10), incoming.recv())
        .await
        .expect("timed out waiting for client incoming")
        .expect("client incoming closed")
}

async fn wait_ready(incoming: &mut UnboundedReceiver<ClientIncoming>) -> Value {
    match next_incoming(incoming).await {
        ClientIncoming::Event(params) => {
            assert_eq!(params["type"], "gateway.ready", "unexpected event {params}");
            params
        }
        other => panic!("expected gateway.ready, got {other:?}"),
    }
}

#[tokio::test]
async fn stdio_loopback_handshake_capabilities_sessions_and_streaming() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {
                "expected_messages": [{"role": "user", "content": "hello"}],
                "reply": {"type": "text", "chunks": ["Hello ", "world"]}
            }
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let (client, mut incoming) = stdio_client(server);

    let ready = wait_ready(&mut incoming).await;
    let ready_epoch = ready["payload"]["replay_epoch"]
        .as_str()
        .expect("replay epoch")
        .to_owned();
    assert!(ready["payload"].get("heartbeat").is_none());

    let caps = client
        .request(
            "client.capabilities",
            json!({
                "server_requests": true,
                "client": {"name": "hermes-tui", "kind": "tui", "version": "test"}
            }),
        )
        .await
        .expect("capabilities");
    let advertised = caps["server_requests"].as_array().unwrap();
    assert!(advertised.iter().any(|value| value == "approval"));
    assert!(advertised.iter().any(|value| value == "clarify"));
    assert_eq!(
        client.request("ping", json!({})).await.unwrap(),
        json!({"pong": true})
    );
    let unknown = client.request("bogus", json!({})).await.unwrap_err();
    assert_eq!(unknown.code, -32601);
    assert_eq!(
        unknown.message,
        "unknown method: bogus — not available on this Hermes backend"
    );

    let created = client
        .request("session.create", json!({"title": "Stdio Test"}))
        .await
        .expect("session.create");
    let sid = created["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();
    assert_eq!(created["info"]["title"], "Stdio Test");

    let submitted = client
        .request("prompt.submit", json!({"session_id": sid, "text": "hello"}))
        .await
        .expect("prompt.submit");
    assert_eq!(submitted, json!({"status": "streaming"}));

    let mut kinds = Vec::new();
    let mut deltas = String::new();
    let mut completion = None;
    let mut last_seq = 0u64;
    while completion.is_none() {
        match next_incoming(&mut incoming).await {
            ClientIncoming::Event(params) => match parse_event_params(&params) {
                Some(GatewayEvent::Ready { .. }) => {}
                _ => {
                    let seq = params["seq"].as_u64().expect("event seq");
                    assert!(seq > last_seq, "seq {seq} did not advance past {last_seq}");
                    last_seq = seq;
                    let kind = params["type"].as_str().unwrap().to_owned();
                    if kind == "message.delta" {
                        deltas.push_str(params["payload"]["text"].as_str().unwrap());
                    }
                    if kind == "message.complete" {
                        completion = Some(params["payload"].clone());
                    }
                    kinds.push(kind);
                }
            },
            other => panic!("unexpected incoming during turn: {other:?}"),
        }
    }
    assert_eq!(kinds.first().map(String::as_str), Some("message.start"));
    assert_eq!(deltas, "Hello world");
    let completion = completion.unwrap();
    assert_eq!(completion["status"], "complete");
    assert_eq!(completion["text"], "Hello world");
    assert_eq!(completion["response_previewed"], true);
    assert!(completion["usage"]["total"].is_number());

    let listed = client.request("session.list", json!({})).await.unwrap();
    let rows = listed["sessions"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|row| row["id"] == sid)
        .expect("listed session");
    assert_eq!(row["title"], "Stdio Test");
    assert_eq!(row["message_count"], 2);
    assert_eq!(row["preview"], "hello");

    let replay = client
        .request(
            "session.events.since",
            json!({"session_id": sid, "last_seen": 0}),
        )
        .await
        .unwrap();
    assert_eq!(replay["epoch"], ready_epoch);
    assert_eq!(replay["truncated"], false);
    assert_eq!(replay["open_requests"], json!([]));
    assert!(replay["events"].as_array().unwrap().len() >= 4);
    assert_eq!(replay["latest_seq"].as_u64(), Some(last_seq));

    let status = client
        .request("session.status", json!({"session_id": sid}))
        .await
        .unwrap();
    assert!(
        status["output"]
            .as_str()
            .unwrap()
            .contains(&format!("Session: {sid}"))
    );

    let resumed = client
        .request("session.resume", json!({"session_id": sid}))
        .await
        .unwrap();
    assert_eq!(resumed["messages"][0]["role"], "user");
    assert_eq!(resumed["messages"][0]["text"], "hello");
    assert_eq!(resumed["messages"][1]["role"], "assistant");
    assert_eq!(resumed["messages"][1]["text"], "Hello world");

    let closed = client
        .request("session.close", json!({"session_id": sid}))
        .await
        .unwrap();
    assert_eq!(closed["closed"], true);
    let stored = client
        .request("session.resume", json!({"session_id": sid}))
        .await
        .unwrap();
    assert_eq!(stored["messages"].as_array().unwrap().len(), 2);
    let closed = client
        .request("session.close", json!({"session_id": sid}))
        .await
        .unwrap();
    assert_eq!(closed["closed"], true);
    let deleted = client
        .request("session.delete", json!({"session_id": sid}))
        .await
        .unwrap();
    assert_eq!(deleted["deleted"], sid);
    let missing = client
        .request("session.resume", json!({"session_id": sid}))
        .await
        .unwrap_err();
    assert_eq!(missing.code, 4007);
    assert_eq!(missing.message, "session not found");
    client.close();
}

#[tokio::test]
async fn websocket_loopback_handshake_streams_and_closes() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "text", "chunks": ["ws ", "reply"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let _ = serve_websocket(listener, server).await;
    });

    let io = hermes_tui::connect_websocket(&format!("ws://{address}"))
        .await
        .expect("websocket connect");
    let connection = spawn_client(io);
    let client = connection.client;
    let mut incoming = connection.incoming;
    let ready = wait_ready(&mut incoming).await;
    assert_eq!(ready["payload"]["heartbeat"], true);

    let created = client
        .request("session.create", json!({"title": "WS"}))
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        client
            .request("prompt.submit", json!({"session_id": sid, "text": "hi"}))
            .await
            .unwrap(),
        json!({"status": "streaming"})
    );
    let mut complete = None;
    let mut text = String::new();
    while complete.is_none() {
        if let ClientIncoming::Event(params) = next_incoming(&mut incoming).await {
            let kind = params["type"].as_str().unwrap();
            if kind == "message.delta" {
                text.push_str(params["payload"]["text"].as_str().unwrap());
            }
            if kind == "message.complete" {
                complete = Some(params["payload"].clone());
            }
        }
    }
    assert_eq!(text, "ws reply");
    assert_eq!(complete.unwrap()["text"], "ws reply");
    client.close();
    server_task.abort();
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        if ch == '\n' {
            app.handle_key(key(KeyCode::Enter, KeyModifiers::SHIFT));
        } else {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
    }
}

struct Harness {
    app: App,
    client: RpcClient,
    incoming: UnboundedReceiver<ClientIncoming>,
    action_tx: UnboundedSender<(RequestTag, Result<Value, RpcError>)>,
    action_rx: UnboundedReceiver<(RequestTag, Result<Value, RpcError>)>,
    reconnects: Vec<u64>,
    local: Vec<LocalAction>,
    quit: bool,
}

impl Harness {
    fn new(client: RpcClient, incoming: UnboundedReceiver<ClientIncoming>) -> Self {
        Self::with_app(App::new(), client, incoming)
    }

    fn with_app(app: App, client: RpcClient, incoming: UnboundedReceiver<ClientIncoming>) -> Self {
        let (action_tx, action_rx) = mpsc::unbounded_channel();
        Self {
            app,
            client,
            incoming,
            action_tx,
            action_rx,
            reconnects: Vec::new(),
            local: Vec::new(),
            quit: false,
        }
    }

    fn dispatch(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Request {
                    tag,
                    method,
                    params,
                } => {
                    let client = self.client.clone();
                    let tx = self.action_tx.clone();
                    tokio::spawn(async move {
                        let result = client.request(&method, params).await;
                        let _ = tx.send((tag, result));
                    });
                }
                Effect::Respond { id, result } => {
                    self.client.respond(id, result);
                }
                Effect::RespondError { id, code, message } => {
                    self.client.respond_error(id, code, message);
                }
                Effect::Reconnect { delay_ms } => self.reconnects.push(delay_ms),
                Effect::Local { action } => self.local.push(action),
                Effect::Quit => self.quit = true,
            }
        }
    }

    fn start(&mut self, now_ms: u64) {
        let effects = self.app.on_connected(now_ms);
        self.dispatch(effects);
    }

    fn attach(
        &mut self,
        client: RpcClient,
        incoming: UnboundedReceiver<ClientIncoming>,
        now_ms: u64,
    ) {
        self.client = client;
        self.incoming = incoming;
        let effects = self.app.on_connected(now_ms);
        self.dispatch(effects);
    }

    fn handle_incoming(&mut self, incoming: ClientIncoming) {
        let effects = match incoming {
            ClientIncoming::Event(params) => self.app.on_event_params(&params),
            ClientIncoming::ServerRequest { id, method, params } => {
                self.app.on_server_request(id, &method, &params)
            }
            ClientIncoming::ProtocolError(message) => self.app.on_protocol_error(&message),
            ClientIncoming::Disconnected(reason) => self.app.on_disconnected(&reason, 50_000),
        };
        self.dispatch(effects);
    }

    async fn pump_until<F>(&mut self, timeout: Duration, condition: F)
    where
        F: Fn(&App) -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if condition(&self.app) {
                return;
            }
            tokio::select! {
                incoming = self.incoming.recv() => {
                    let Some(incoming) = incoming else {
                        panic!("client incoming closed before condition; state: {:?}", self.app.notice);
                    };
                    self.handle_incoming(incoming);
                }
                action = self.action_rx.recv() => {
                    let Some((tag, result)) = action else {
                        panic!("action channel closed before condition");
                    };
                    let effects = self.app.on_response(tag, result);
                    self.dispatch(effects);
                }
                _ = tokio::time::sleep_until(deadline) => {
                    panic!(
                        "timed out waiting for condition; notice={:?} transcript={:?} running={}",
                        self.app.notice, self.app.transcript, self.app.running
                    );
                }
            }
        }
    }

    async fn settle(&mut self, duration: Duration) {
        let deadline = tokio::time::Instant::now() + duration;
        loop {
            tokio::select! {
                incoming = self.incoming.recv() => {
                    let Some(incoming) = incoming else { break; };
                    self.handle_incoming(incoming);
                }
                action = self.action_rx.recv() => {
                    let Some((tag, result)) = action else { break; };
                    let effects = self.app.on_response(tag, result);
                    self.dispatch(effects);
                }
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
    }
}

#[tokio::test]
async fn app_driver_against_fixture_server_streams_new_lists_and_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "text", "chunks": ["Hello ", "world"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let (client, incoming) = stdio_client(server);
    let mut harness = Harness::new(client, incoming);
    harness.start(1_000);
    harness
        .pump_until(Duration::from_secs(10), |app| app.session_id.is_some())
        .await;
    let first_sid = harness.app.session_id.clone().unwrap();

    type_text(&mut harness.app, "hello");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            !app.running
                && app
                    .transcript
                    .iter()
                    .any(|entry| entry.text == "Hello world")
        })
        .await;
    let rendered = render_app_to_string(&harness.app, 90, 26);
    assert!(rendered.contains("you › hello"), "{rendered}");
    assert!(rendered.contains("hermes › Hello world"), "{rendered}");
    assert!(rendered.contains("(scripted fixture)"), "{rendered}");
    assert!(rendered.contains("connected"), "{rendered}");

    // /new closes the idle session and creates another; the transcript resets.
    type_text(&mut harness.app, "/new Second Chat");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.session_id.as_deref() != Some(first_sid.as_str())
                && app.session_title() == Some("Second Chat")
        })
        .await;
    let second_sid = harness.app.session_id.clone().unwrap();
    assert_ne!(second_sid, first_sid);
    assert!(
        harness
            .app
            .transcript
            .iter()
            .any(|entry| entry.text.contains("Started session"))
    );

    type_text(&mut harness.app, "again");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            !app.running
                && app.transcript.iter().any(|entry| {
                    entry.role == hermes_tui::Role::Assistant && entry.text == "Hello world"
                })
        })
        .await;

    // /status prints the gateway's bounded status output.
    type_text(&mut harness.app, "/status");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.transcript
                .iter()
                .any(|entry| entry.text.contains(&format!("Session: {second_sid}")))
        })
        .await;

    // /resume lists stored sessions; pick the first one and resume its transcript.
    type_text(&mut harness.app, "/resume");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| app.overlay.is_some())
        .await;
    let picker = harness.app.overlay.as_ref().unwrap();
    assert!(
        !picker.rows.is_empty(),
        "expected stored sessions: {:?}",
        picker.rows
    );
    let rendered = render_app_to_string(&harness.app, 90, 26);
    assert!(rendered.contains("Sessions"), "{rendered}");
    let target_index = picker
        .rows
        .iter()
        .position(|row| row.id == first_sid)
        .expect("first session in picker");
    for _ in 0..target_index {
        harness
            .app
            .handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    }
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.session_id.as_deref() == Some(first_sid.as_str())
                && app.overlay.is_none()
                && !app.running
                && app
                    .transcript
                    .iter()
                    .any(|entry| entry.text == "Hello world")
        })
        .await;
    // Give the post-resume watermark sync a moment to complete.
    harness.settle(Duration::from_millis(150)).await;
    let rendered = render_app_to_string(&harness.app, 90, 26);
    assert!(rendered.contains("hermes › Hello world"), "{rendered}");
    assert!(rendered.contains("you › hello"), "{rendered}");
    assert!(
        !rendered.contains("you › again"),
        "resume must restore the stored transcript only:
{rendered}"
    );
    harness.client.close();
}

struct SlowRunner;

#[async_trait]
impl TurnRunner for SlowRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
        }
    }

    async fn run(
        &self,
        _request: TurnRunRequest,
        events: mpsc::Sender<TurnEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        let _ = events
            .send(TurnEvent::Text {
                delta: "start ".to_owned(),
            })
            .await;
        let _ = events
            .send(TurnEvent::ToolStarted {
                id: "tool-1".to_owned(),
                name: "read_file".to_owned(),
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = events
            .send(TurnEvent::ToolFinished {
                id: "tool-1".to_owned(),
            })
            .await;
        let _ = events
            .send(TurnEvent::Text {
                delta: "mid ".to_owned(),
            })
            .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        if cancel.is_cancelled() {
            return Err(TurnFailure {
                cancelled: true,
                message: "turn cancelled".to_owned(),
                transcript: None,
            });
        }
        let _ = events
            .send(TurnEvent::Text {
                delta: "end".to_owned(),
            })
            .await;
        let _ = events
            .send(TurnEvent::Usage {
                counts: TokenUsage {
                    input_tokens: 4,
                    output_tokens: 3,
                    ..TokenUsage::default()
                },
            })
            .await;
        Ok(TurnOutcome {
            response: "start mid end".to_owned(),
            usage: TokenUsage {
                input_tokens: 4,
                output_tokens: 3,
                ..TokenUsage::default()
            },
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

#[tokio::test]
async fn reconnect_resumes_live_turn_replays_missed_events_without_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let server = RpcServer::new(dir.path().to_path_buf(), Arc::new(SlowRunner));
    let alive = Arc::new(AtomicBool::new(true));
    let (client, incoming) = killable_stdio_client(server.clone(), Arc::clone(&alive));
    let mut harness = Harness::new(client, incoming);
    harness.start(1_000);
    harness
        .pump_until(Duration::from_secs(10), |app| app.session_id.is_some())
        .await;
    let sid = harness.app.session_id.clone().unwrap();

    type_text(&mut harness.app, "slow");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.streaming
                .as_ref()
                .is_some_and(|streaming| streaming.text.contains("start"))
                && app.streaming.as_ref().is_some_and(|streaming| {
                    streaming.tools.iter().any(|tool| tool.name == "read_file")
                })
        })
        .await;
    let seq_before_drop = harness.app.last_seq;
    assert!(seq_before_drop >= 2);

    // Simulate a network drop. The server turn keeps running and records the
    // tool.complete + delta emitted while the client is offline in the replay ring.
    alive.store(false, Ordering::Relaxed);
    harness
        .pump_until(Duration::from_secs(5), |app| {
            matches!(
                app.connection,
                hermes_tui::ConnectionState::Reconnecting { .. }
            )
        })
        .await;
    assert_eq!(harness.reconnects.first().copied(), Some(100));
    assert!(harness.app.running);
    assert!(
        harness
            .app
            .streaming
            .as_ref()
            .is_some_and(|streaming| streaming.text.contains("start"))
    );

    tokio::time::sleep(Duration::from_millis(180)).await;
    let alive2 = Arc::new(AtomicBool::new(true));
    let (client2, incoming2) = killable_stdio_client(server.clone(), alive2);
    harness.attach(client2, incoming2, 2_100);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.session_id.as_deref() == Some(sid.as_str())
                && !app.running
                && app
                    .transcript
                    .iter()
                    .any(|entry| entry.role == hermes_tui::Role::Assistant)
        })
        .await;

    // Let queue/notice updates settle, then check the recovered transcript.
    harness.settle(Duration::from_millis(100)).await;
    assert_eq!(harness.app.session_id.as_deref(), Some(sid.as_str()));
    assert!(!harness.app.running);
    assert!(harness.app.streaming.is_none());
    let users = harness
        .app
        .transcript
        .iter()
        .filter(|entry| entry.role == hermes_tui::Role::User)
        .count();
    assert_eq!(
        users, 1,
        "reconnect must not duplicate the optimistic user prompt"
    );
    let assistant = harness
        .app
        .transcript
        .iter()
        .rev()
        .find(|entry| entry.role == hermes_tui::Role::Assistant)
        .expect("recovered assistant message");
    assert_eq!(assistant.text, "start mid end");
    assert_eq!(assistant.tools.len(), 1);
    assert_eq!(
        assistant.tools[0].status,
        hermes_tui::protocol::ToolStatus::Complete
    );
    assert!(harness.app.last_seq >= seq_before_drop + 2);
    assert!(
        harness
            .app
            .usage
            .as_ref()
            .is_some_and(|usage| usage.total == 7)
    );
    let rendered = render_app_to_string(&harness.app, 90, 26);
    assert!(rendered.contains("start mid end"), "{rendered}");
    assert!(rendered.contains("read_file"), "{rendered}");
    assert_eq!(
        rendered.matches("you › slow").count(),
        1,
        "single user line expected:\n{rendered}"
    );
    harness.client.close();
}

async fn write_json_line<W: AsyncWrite + Unpin>(writer: &mut W, frame: &Value) {
    writer
        .write_all(format!("{}\n", serde_json::to_string(frame).unwrap()).as_bytes())
        .await
        .unwrap();
    writer.flush().await.unwrap();
}

async fn read_json_line<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Value {
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out reading frame")
        .expect("read frame");
    assert!(read > 0, "server-side stream closed");
    serde_json::from_str(line.trim()).expect("valid json frame")
}

#[tokio::test]
async fn client_loopback_handles_server_requests_protocol_noise_and_disconnect() {
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, mut server_write) = tokio::io::split(server_io);
    let mut server_reader = BufReader::new(server_read);
    let connection = spawn_client(Box::new(StdioFrameIo::new(client_read, client_write)));
    let client = connection.client;
    let mut incoming = connection.incoming;

    // Protocol noise is reported and skipped without dropping the connection.
    server_write.write_all(b"not-json\n").await.unwrap();
    server_write.flush().await.unwrap();
    match next_incoming(&mut incoming).await {
        ClientIncoming::ProtocolError(message) => assert!(!message.is_empty()),
        other => panic!("expected protocol error, got {other:?}"),
    }

    // A server→client approval request surfaces verbatim and accepts a response
    // frame carrying the same id (the peer-to-peer JSON-RPC contract).
    let request = json!({
        "jsonrpc": "2.0",
        "id": "srq-abc123",
        "method": "approval",
        "params": {
            "session_id": "s1",
            "command": "echo hi",
            "description": "Run command"
        }
    });
    write_json_line(&mut server_write, &request).await;
    let (id, method, params) = match next_incoming(&mut incoming).await {
        ClientIncoming::ServerRequest { id, method, params } => (id, method, params),
        other => panic!("expected server request, got {other:?}"),
    };
    assert_eq!(id, json!("srq-abc123"));
    assert_eq!(method, "approval");
    assert_eq!(params["command"], "echo hi");
    assert!(client.respond(id.clone(), json!({"choice": "once"})));
    let response = read_json_line(&mut server_reader).await;
    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(response["id"], json!("srq-abc123"));
    assert_eq!(response["result"], json!({"choice": "once"}));
    assert!(response.get("method").is_none());

    // Client requests are correlated by id; the loop keeps reading events
    // while a request is pending.
    let client_for_request = client.clone();
    let pending = tokio::spawn(async move { client_for_request.request("ping", json!({})).await });
    let frame = read_json_line(&mut server_reader).await;
    assert_eq!(frame["method"], "ping");
    let request_id = frame["id"].clone();
    // Interleave a server event before the response.
    write_json_line(
        &mut server_write,
        &json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {"type": "message.delta", "session_id": "s1", "seq": 1, "payload": {"text": "x"}}
        }),
    )
    .await;
    write_json_line(
        &mut server_write,
        &json!({"jsonrpc": "2.0", "id": request_id, "result": {"pong": true}}),
    )
    .await;
    let result = pending.await.unwrap().unwrap();
    assert_eq!(result, json!({"pong": true}));
    match next_incoming(&mut incoming).await {
        ClientIncoming::Event(params) => {
            assert_eq!(params["type"], "message.delta");
            assert_eq!(params["payload"]["text"], "x");
        }
        other => panic!("expected event, got {other:?}"),
    }

    // Error responses keep upstream codes/messages.
    let client_for_error = client.clone();
    let pending = tokio::spawn(async move { client_for_error.request("bogus", json!({})).await });
    let frame = read_json_line(&mut server_reader).await;
    let request_id = frame["id"].clone();
    write_json_line(
        &mut server_write,
        &json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {"code": -32601, "message": "unknown method: bogus"}
        }),
    )
    .await;
    let error = pending.await.unwrap().unwrap_err();
    assert_eq!(error.code, -32601);
    assert_eq!(error.message, "unknown method: bogus");

    // EOF resolves pending requests with the local disconnect code and emits
    // one Disconnected incoming for the runtime to schedule recovery.
    let client_for_drop = client.clone();
    let pending = tokio::spawn(async move { client_for_drop.request("slow", json!({})).await });
    let frame = read_json_line(&mut server_reader).await;
    assert_eq!(frame["method"], "slow");
    server_write.shutdown().await.unwrap();
    let error = pending.await.unwrap().unwrap_err();
    assert_eq!(error.code, hermes_tui::client::CLIENT_DISCONNECTED);
    match next_incoming(&mut incoming).await {
        ClientIncoming::Disconnected(_) => {}
        other => panic!("expected disconnect, got {other:?}"),
    }
}

#[tokio::test]
async fn app_driver_round_trips_real_clarify_and_approval_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-c", "name": "clarify", "arguments": {"questions": [
                    {"question": "Pick one", "choices": ["alpha", "beta"]}
                ]}},
                {"id": "call-w", "name": "write_file",
                 "arguments": {"path": "never-written.txt", "content": "x"}}
            ]}},
            {"reply": {"type": "text", "chunks": ["All done"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let (client, incoming) = stdio_client(server);
    let mut harness = Harness::new(client, incoming);
    harness.start(1_000);
    harness
        .pump_until(Duration::from_secs(10), |app| app.session_id.is_some())
        .await;
    type_text(&mut harness.app, "start");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            matches!(
                app.visible_prompt().map(|prompt| &prompt.kind),
                Some(hermes_tui::app::PromptKind::Clarify(_))
            )
        })
        .await;
    let rendered = render_app_to_string(&harness.app, 90, 28);
    assert!(rendered.contains("Pick one"), "{rendered}");
    assert!(rendered.contains("alpha"), "{rendered}");
    // Quick-pick the second choice; the app sends one final response frame.
    let effects = harness
        .app
        .handle_key(key(KeyCode::Char('2'), KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            matches!(
                app.visible_prompt().map(|prompt| &prompt.kind),
                Some(hermes_tui::app::PromptKind::Approval(_))
            )
        })
        .await;
    let rendered = render_app_to_string(&harness.app, 90, 28);
    assert!(rendered.contains("never-written.txt"), "{rendered}");
    // Esc denies the workspace write, then the scripted turn completes.
    let effects = harness
        .app
        .handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            !app.running && app.transcript.iter().any(|entry| entry.text == "All done")
        })
        .await;
    assert!(harness.app.prompts.is_empty());
    harness.client.close();
}

fn python() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    ["python3", "python"].into_iter().find_map(|name| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

#[tokio::test]
async fn app_driver_round_trips_mcp_elicitation_through_a_tui_clarify_card() {
    let Some(python) = python() else { return };
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("mcp-trace.jsonl");
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tools/tests/fake_mcp_server.py");
    std::fs::write(
        dir.path().join("config.yaml"),
        format!(
            "mcp_servers:\n  fake:\n    command: {}\n    args: [{}]\n    env:\n      FAKE_MCP_MODE: interactive\n      FAKE_MCP_TRACE: {}\n",
            json!(python),
            json!(script),
            json!(trace)
        ),
    )
    .unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-e", "name": "mcp__fake__elicit", "arguments": {}}
            ]}},
            {"reply": {"type": "text", "chunks": ["All done"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let (client, incoming) = stdio_client(server);
    let mut harness = Harness::new(client, incoming);
    harness.start(1_000);
    harness
        .pump_until(Duration::from_secs(10), |app| app.session_id.is_some())
        .await;
    type_text(&mut harness.app, "start");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            matches!(
                app.visible_prompt().map(|prompt| &prompt.kind),
                Some(hermes_tui::app::PromptKind::Clarify(_))
            )
        })
        .await;
    let rendered = render_app_to_string(&harness.app, 90, 28);
    assert!(rendered.contains("Approve access"), "{rendered}");
    assert!(rendered.contains("Yes"), "{rendered}");
    assert!(!rendered.contains("secret-value"), "{rendered}");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Char('1'), KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            !app.running && app.transcript.iter().any(|entry| entry.text == "All done")
        })
        .await;
    assert!(harness.app.prompts.is_empty());
    let entries: Vec<Value> = std::fs::read_to_string(&trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    assert!(
        entries.iter().any(|entry| {
            entry["id"] == json!(9001)
                && entry["result"]["action"] == json!("accept")
                && entry["result"]["content"]["approved"] == json!(true)
        }),
        "elicitation response missing from trace: {entries:?}"
    );
    harness.client.close();
}

#[tokio::test]
async fn app_driver_surfaces_slash_exec_outputs_prefill_and_session_info() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "text", "chunks": ["Hello ", "slash"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let (client, incoming) = stdio_client(server);
    let mut harness = Harness::new(client, incoming);
    harness.start(1_000);
    harness
        .pump_until(Duration::from_secs(10), |app| app.session_id.is_some())
        .await;

    type_text(&mut harness.app, "hello");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            !app.running
                && app
                    .transcript
                    .iter()
                    .any(|entry| entry.text == "Hello slash")
        })
        .await;

    type_text(&mut harness.app, "/usage");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.transcript
                .iter()
                .any(|entry| entry.text.contains("Session Token Usage"))
        })
        .await;

    type_text(&mut harness.app, "/title Tui Slash Title");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.session_title() == Some("Tui Slash Title")
        })
        .await;

    type_text(&mut harness.app, "/goal status");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.transcript
                .iter()
                .any(|entry| entry.text.contains("No active goal"))
        })
        .await;

    type_text(&mut harness.app, "/undo");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.input == "hello"
                && app
                    .transcript
                    .iter()
                    .any(|entry| entry.text.contains("Undid 1 turn"))
        })
        .await;
    harness.client.close();
}

#[tokio::test]
async fn app_driver_picker_search_rename_export_archive_and_delete_against_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "text", "chunks": ["Hello ", "picker"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let (client, incoming) = stdio_client(server);
    let mut harness = Harness::new(client, incoming);
    harness.start(1_000);
    harness
        .pump_until(Duration::from_secs(10), |app| app.session_id.is_some())
        .await;
    let first_sid = harness.app.session_id.clone().unwrap();
    type_text(&mut harness.app, "hello");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            !app.running
                && app
                    .transcript
                    .iter()
                    .any(|entry| entry.text == "Hello picker")
        })
        .await;
    type_text(&mut harness.app, "/title First Chat");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.session_title() == Some("First Chat")
        })
        .await;
    type_text(&mut harness.app, "/new Second Chat");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.session_id.as_deref() != Some(first_sid.as_str())
                && app.session_title() == Some("Second Chat")
        })
        .await;
    type_text(&mut harness.app, "again");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            !app.running
                && app
                    .transcript
                    .iter()
                    .any(|entry| entry.text == "Hello picker")
        })
        .await;

    // Open the stored-session picker, search for the first session, rename it.
    type_text(&mut harness.app, "/resume");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| app.overlay.is_some())
        .await;
    assert!(
        harness
            .app
            .overlay
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .any(|row| row.id == first_sid)
    );
    harness
        .app
        .handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
    type_text(&mut harness.app, "First");
    let rendered = render_app_to_string(&harness.app, 96, 26);
    assert!(rendered.contains("Search: First"), "{rendered}");
    assert!(rendered.contains("First Chat"), "{rendered}");
    harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!harness.app.overlay.as_ref().unwrap().search_mode);
    harness
        .app
        .handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE));
    type_text(&mut harness.app, " Renamed");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.overlay.as_ref().is_some_and(|picker| {
                picker
                    .rows
                    .iter()
                    .any(|row| row.id == first_sid && row.title == "First Chat Renamed")
            })
        })
        .await;

    // Export the selected session transcript through session.history.
    harness.local.clear();
    let effects = harness
        .app
        .handle_key(key(KeyCode::Char('e'), KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.transcript
                .iter()
                .any(|entry| entry.text.contains("Exported session"))
        })
        .await;
    let export = harness
        .local
        .iter()
        .find_map(|action| match action {
            LocalAction::WriteFile { path, content } => Some((path.clone(), content.clone())),
            _ => None,
        })
        .expect("export write effect");
    let short_first = hermes_tui::app::short_id(&first_sid);
    assert!(export.0.contains(&short_first), "{export:?}");
    assert!(export.1.contains("# First Chat Renamed"), "{}", export.1);
    assert!(export.1.contains("hello"), "{}", export.1);
    assert!(export.1.contains("Hello picker"), "{}", export.1);

    // Archive, then show archived rows, then unarchive.
    let effects = harness
        .app
        .handle_key(key(KeyCode::Char('a'), KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.overlay.as_ref().is_some_and(|picker| {
                picker
                    .rows
                    .iter()
                    .any(|row| row.id == first_sid && row.archived)
            })
        })
        .await;
    let effects = harness
        .app
        .handle_key(key(KeyCode::Char('o'), KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.overlay
                .as_ref()
                .is_some_and(|picker| picker.include_archived)
        })
        .await;
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.overlay.as_ref().is_some_and(|picker| {
                picker
                    .rows
                    .iter()
                    .any(|row| row.id == first_sid && row.archived)
            })
        })
        .await;
    let rendered = render_app_to_string(&harness.app, 96, 26);
    assert!(rendered.contains("(archived)"), "{rendered}");
    // The search filter still selects the first row; unarchive it.
    let effects = harness
        .app
        .handle_key(key(KeyCode::Char('u'), KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.overlay.as_ref().is_some_and(|picker| {
                picker
                    .rows
                    .iter()
                    .any(|row| row.id == first_sid && !row.archived)
            })
        })
        .await;

    // Delete requires a second keypress and removes the stored session.
    harness
        .app
        .handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE));
    assert!(harness.app.overlay.as_ref().unwrap().confirm_delete);
    let effects = harness
        .app
        .handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.overlay
                .as_ref()
                .is_some_and(|picker| picker.rows.iter().all(|row| row.id != first_sid))
        })
        .await;
    harness.client.close();
}

#[tokio::test]
async fn app_driver_catalog_path_completion_recent_and_goal_loop_indicators() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::write(workspace.join("src/file.txt"), "contents").unwrap();
    let skill_dir = root.join("skills/demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo-skill\ndescription: Demo skill\n---\n# Demo\n",
    )
    .unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[{"reply": {"type": "text", "chunks": ["Hello slash"]}}]"#,
    );
    let server = RpcServer::with_fixture(root, fixture);
    let (client, incoming) = stdio_client(server);
    let app = App::with_options(hermes_tui::AppOptions {
        initial_cwd: Some(workspace.to_string_lossy().into_owned()),
        ..hermes_tui::AppOptions::interactive()
    });
    let mut harness = Harness::with_app(app, client, incoming);
    harness.start(1_000);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.session_id.is_some() && app.slash_catalog.is_some()
        })
        .await;

    assert!(
        harness
            .app
            .slash_catalog
            .as_ref()
            .is_some_and(|catalog| !catalog.is_empty())
    );
    harness.app.set_input("/");
    assert!(
        harness
            .app
            .palette_matches()
            .iter()
            .any(|entry| entry.name == "demo-skill")
    );
    harness.app.set_input("");
    type_text(&mut harness.app, "/demo");
    assert!(
        harness
            .app
            .palette_matches()
            .iter()
            .any(|entry| entry.name == "demo-skill")
    );
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.palette_matches()
                .iter()
                .any(|entry| entry.name == "demo-skill")
        })
        .await;
    harness
        .app
        .handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(harness.app.input, "/demo-skill");

    harness.app.set_input("");
    type_text(&mut harness.app, "open src/f");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Char('i'), KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.completions
                .iter()
                .any(|item| item.text == "src/file.txt")
        })
        .await;
    harness
        .app
        .handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(harness.app.input, "open src/file.txt");

    harness.app.set_input("");
    type_text(&mut harness.app, "hello");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            !app.running
                && app
                    .transcript
                    .iter()
                    .any(|entry| entry.text == "Hello slash")
        })
        .await;
    type_text(&mut harness.app, "/title First Recent");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.session_title() == Some("First Recent")
        })
        .await;
    type_text(&mut harness.app, "/recent");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.transcript
                .iter()
                .any(|entry| entry.text.contains("Resumed session"))
        })
        .await;

    type_text(&mut harness.app, "/goal Build depth");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.control
                .as_ref()
                .and_then(|control| control.goal_line())
                .is_some()
        })
        .await;
    let rendered = render_app_to_string(&harness.app, 150, 24);
    assert!(rendered.contains("⊙ goal"), "{rendered}");

    type_text(&mut harness.app, "/loop 5m check CI --later");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.control
                .as_ref()
                .and_then(|control| control.loop_line())
                .is_some()
        })
        .await;
    let rendered = render_app_to_string(&harness.app, 150, 24);
    assert!(rendered.contains("↻ loop"), "{rendered}");
    harness.client.close();
}

#[tokio::test]
async fn app_driver_syncs_display_tui_theme_and_configures_auto_resume() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::write(
        root.join("config.yaml"),
        "display:\n  tui_theme: light\n  tui_auto_resume_recent: true\n",
    )
    .unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[{"reply": {"type": "text", "chunks": ["Recent stored"]}}]"#,
    );
    let server = RpcServer::with_fixture(root.clone(), fixture.clone());

    // Seed one stored session through a raw client.
    let (seed_client, mut seed_incoming) = stdio_client(server.clone());
    let created = seed_client
        .request("session.create", json!({"title": "Seeded"}))
        .await
        .unwrap();
    let side = created["session_id"].as_str().unwrap().to_owned();
    seed_client
        .request("prompt.submit", json!({"session_id": side, "text": "seed"}))
        .await
        .unwrap();
    loop {
        match next_incoming(&mut seed_incoming).await {
            ClientIncoming::Event(params) => {
                if params["type"] == "message.complete" {
                    assert_eq!(params["payload"]["text"], "Recent stored");
                    break;
                }
            }
            other => panic!("unexpected seed incoming: {other:?}"),
        }
    }
    seed_client
        .request("session.close", json!({"session_id": side}))
        .await
        .unwrap();
    seed_client.close();

    // Config-driven startup auto-resume plus display.tui_theme hydration.
    let (client, incoming) = stdio_client(RpcServer::with_fixture(root, fixture));
    let app = App::with_options(hermes_tui::AppOptions {
        auto_resume_recent: None,
        ..hermes_tui::AppOptions::interactive()
    });
    let mut harness = Harness::with_app(app, client, incoming);
    harness.start(1_000);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.session_id.as_deref() == Some(side.as_str())
                && app.theme.name == hermes_tui::ThemeName::Light
                && app
                    .transcript
                    .iter()
                    .any(|entry| entry.text == "Recent stored")
        })
        .await;
    assert_eq!(harness.app.session_title(), Some("Seeded"));

    type_text(&mut harness.app, "/theme dark");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.notice.as_deref() == Some("Theme synced: dark")
        })
        .await;
    let theme = harness
        .client
        .request("config.get", json!({"key": "theme"}))
        .await
        .unwrap();
    assert_eq!(theme["value"], "dark");
    assert_eq!(theme["configured"], true);
    harness.client.close();
}

#[tokio::test]
async fn app_driver_progressive_clarify_and_tell_then_deny_approval() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-c", "name": "clarify", "arguments": {"questions": [
                    {"question": "Colour?", "choices": ["red", "blue"]},
                    {"question": "Why?"}
                ]}},
                {"id": "call-w", "name": "write_file",
                 "arguments": {"path": "never-written.txt", "content": "x"}}
            ]}},
            {"reply": {"type": "text", "chunks": ["All done"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let (client, incoming) = stdio_client(server);
    let mut harness = Harness::new(client, incoming);
    harness.start(1_000);
    harness
        .pump_until(Duration::from_secs(10), |app| app.session_id.is_some())
        .await;
    assert!(harness.app.clarify_lock_supported);
    type_text(&mut harness.app, "start");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            matches!(
                app.visible_prompt().map(|prompt| &prompt.kind),
                Some(hermes_tui::app::PromptKind::Clarify(_))
            )
        })
        .await;
    let effects = harness
        .app
        .handle_key(key(KeyCode::Char('2'), KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            matches!(
                app.visible_prompt().map(|prompt| &prompt.kind),
                Some(hermes_tui::app::PromptKind::Clarify(clarify))
                    if !clarify.lock_in_flight
                        && clarify.answers.get("q0").map(String::as_str) == Some("blue")
                        && clarify.active == 1
            )
        })
        .await;
    type_text(&mut harness.app, "because");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            matches!(
                app.visible_prompt().map(|prompt| &prompt.kind),
                Some(hermes_tui::app::PromptKind::Approval(_))
            )
        })
        .await;
    assert!(harness.app.transcript.iter().any(
        |entry| entry.text.contains("Colour? → blue") && entry.text.contains("Why? → because")
    ));
    let rendered = render_app_to_string(&harness.app, 90, 30);
    assert!(rendered.contains("never-written.txt"), "{rendered}");
    // Tell Hermes what to do instead, then the prompt is denied after steering.
    harness
        .app
        .handle_key(key(KeyCode::Char('5'), KeyModifiers::NONE));
    type_text(&mut harness.app, "skip the file");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            !app.running
                && app.prompts.is_empty()
                && app.transcript.iter().any(|entry| entry.text == "All done")
        })
        .await;
    assert!(
        harness
            .app
            .transcript
            .iter()
            .any(|entry| entry.text.contains("Steer queued: skip the file")),
        "{:?}",
        harness.app.transcript
    );
    assert!(!harness.app.approval_history.is_empty());
    harness.client.close();
}

struct IdleRunner;

#[async_trait]
impl TurnRunner for IdleRunner {
    async fn run(
        &self,
        _request: TurnRunRequest,
        _events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        Ok(TurnOutcome {
            response: "ok".to_owned(),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

fn subagent_task(goal: &str) -> SubagentTask {
    SubagentTask {
        goal: goal.to_owned(),
        context: None,
        output_schema: None,
        images: Vec::new(),
        group: None,
    }
}

struct SteerOrCancelRunner {
    started: watch::Sender<usize>,
    observed: Mutex<Vec<String>>,
}

#[async_trait]
impl BackgroundSubagentRunner for SteerOrCancelRunner {
    async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String> {
        request
            .activity
            .set_child_session_id(&format!("child-{}", request.subagent_id));
        if request.resume.is_some() {
            return Ok(json!({
                "task_index": request.task_index,
                "status": "completed",
                "summary": format!("continued: {}", request.goal),
                "exit_reason": "completed",
                "model": "fake-model",
            }));
        }
        self.started.send_modify(|count| *count += 1);
        tokio::select! {
            text = request.steer.wait_drained() => {
                self.observed.lock().unwrap().push(text.clone());
                Ok(json!({
                    "task_index": request.task_index,
                    "status": "completed",
                    "summary": format!("steered: {text}"),
                    "exit_reason": "completed",
                    "model": "fake-model",
                }))
            }
            _ = request.cancel.cancelled() => Ok(json!({
                "task_index": request.task_index,
                "status": "interrupted",
                "summary": "Operation interrupted.",
                "error": "Operation interrupted.",
                "exit_reason": "interrupted",
                "model": "fake-model",
            })),
        }
    }
}

#[tokio::test]
async fn app_driver_subagent_roster_tail_steer_and_interrupt_against_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(SteerOrCancelRunner {
        started: watch::channel(0usize).0,
        observed: Mutex::new(Vec::new()),
    });
    let registry = Arc::new(BackgroundSubagentRegistry::new(
        Arc::clone(&runner) as Arc<dyn BackgroundSubagentRunner>,
        Arc::new(FakeClock::new(100.0)),
        dir.path().to_path_buf(),
    ));
    let server = RpcServer::new(dir.path().to_path_buf(), Arc::new(IdleRunner))
        .with_subagent_registry(Arc::clone(&registry));
    let (client, incoming) = stdio_client(server);
    let mut harness = Harness::new(client, incoming);
    harness.start(1_000);
    harness
        .pump_until(Duration::from_secs(10), |app| app.session_id.is_some())
        .await;
    let sid = harness.app.session_id.clone().unwrap();
    let mut started = runner.started.subscribe();
    let handle = registry
        .dispatch(
            Some(sid.clone()),
            vec![subagent_task("inspect roster")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
    tokio::time::timeout(
        Duration::from_secs(5),
        started.wait_for(|count| *count >= 1),
    )
    .await
    .expect("subagent start timed out")
    .expect("started watch");

    type_text(&mut harness.app, "/agents");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            matches!(app.panel, Some(hermes_tui::PanelState::Agents(_)))
                && app.subagents.iter().any(|agent| agent.id == id)
        })
        .await;
    let panel = render_app_to_string(&harness.app, 120, 32);
    assert!(panel.contains("Agents"), "{panel}");
    assert!(panel.contains("inspect roster"), "{panel}");
    assert!(panel.contains("steerable"), "{panel}");

    // Enter loads the bounded transcript tail for the selected child.
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            matches!(
                app.panel.as_ref(),
                Some(hermes_tui::PanelState::Agents(panel))
                    if panel
                        .tail
                        .as_ref()
                        .is_some_and(|tail| tail.available && tail.text.contains("inspect roster"))
            )
        })
        .await;
    let tail = render_app_to_string(&harness.app, 120, 32);
    assert!(tail.contains("Transcript"), "{tail}");
    assert!(tail.contains("inspect roster"), "{tail}");
    harness
        .app
        .handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

    // s + Enter steers the live child through subagent.steer.
    harness
        .app
        .handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE));
    type_text(&mut harness.app, "focus tests");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            !app.running
                && app
                    .transcript
                    .iter()
                    .any(|entry| entry.text.contains("Steer queued for agent"))
                && matches!(
                    app.panel.as_ref(),
                    Some(hermes_tui::PanelState::Agents(panel)) if panel.steer.is_none()
                )
        })
        .await;
    let terminal = tokio::time::timeout(Duration::from_secs(5), registry.wait_for_terminal(&id))
        .await
        .expect("steered child completion timed out");
    assert_eq!(terminal["summary"], json!("steered: focus tests"));

    // Dispatch a second child and interrupt it from the panel with x.
    let handle_two = registry
        .dispatch(
            Some(sid.clone()),
            vec![subagent_task("cancel me")],
            BackgroundDispatchOptions::default(),
        )
        .unwrap();
    let id_two = handle_two["subagent_ids"][0].as_str().unwrap().to_owned();
    tokio::time::timeout(
        Duration::from_secs(5),
        started.wait_for(|count| *count >= 2),
    )
    .await
    .expect("second subagent start timed out")
    .expect("started watch");
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.subagents.iter().any(|agent| agent.id == id_two)
        })
        .await;
    for _ in 0..6 {
        if harness
            .app
            .selected_subagent()
            .is_some_and(|agent| agent.id == id_two)
        {
            break;
        }
        harness
            .app
            .handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    }
    assert_eq!(
        harness
            .app
            .selected_subagent()
            .map(|agent| agent.id.as_str()),
        Some(id_two.as_str())
    );
    let effects = harness
        .app
        .handle_key(key(KeyCode::Char('x'), KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            matches!(
                app.panel.as_ref(),
                Some(hermes_tui::PanelState::Agents(panel))
                    if panel
                        .status
                        .as_deref()
                        .is_some_and(|status| status.contains("Interrupted agent"))
            )
        })
        .await;
    let terminal =
        tokio::time::timeout(Duration::from_secs(5), registry.wait_for_terminal(&id_two))
            .await
            .expect("interrupted child completion timed out");
    assert_eq!(terminal["status"], json!("interrupted"));
    harness.client.close();
}

struct TodoRunner;

#[async_trait]
impl TurnRunner for TodoRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
        }
    }

    async fn run(
        &self,
        request: TurnRunRequest,
        _events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        let result = json!({
            "todos": [
                {"id": "a", "content": "Finished task", "status": "completed"},
                {"id": "b", "content": "Pending task", "status": "in_progress"}
            ],
            "revision": 1
        })
        .to_string();
        Ok(TurnOutcome {
            response: "Tasks ready".to_owned(),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: Some(vec![
                Message::User {
                    content: request.text,
                },
                Message::AssistantToolCalls {
                    calls: vec![ToolCall {
                        id: "call-todos".to_owned(),
                        name: "todo_list".to_owned(),
                        arguments: json!({"todos": [{"id": "a", "content": "Finished task", "status": "completed"}]}),
                    }],
                    content: None,
                    reasoning: Vec::new(),
                },
                Message::Tool {
                    tool_call_id: "call-todos".to_owned(),
                    content: result,
                    effect_disposition: None,
                },
                Message::Assistant {
                    content: "Tasks ready".to_owned(),
                    reasoning: Vec::new(),
                },
            ]),
        })
    }
}

#[tokio::test]
async fn app_driver_todo_panel_and_context_fields_against_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let server = RpcServer::new(dir.path().to_path_buf(), Arc::new(TodoRunner));
    let (client, incoming) = stdio_client(server);
    let mut harness = Harness::new(client, incoming);
    harness.start(1_000);
    harness
        .pump_until(Duration::from_secs(10), |app| app.session_id.is_some())
        .await;

    type_text(&mut harness.app, "plan tasks");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            !app.running
                && app.todos.is_some()
                && app
                    .transcript
                    .iter()
                    .any(|entry| entry.text == "Tasks ready")
        })
        .await;
    let rendered = render_app_to_string(&harness.app, 140, 32);
    assert!(rendered.contains("Tasks (1/2)"), "{rendered}");
    assert!(rendered.contains("[x] Finished task"), "{rendered}");
    assert!(rendered.contains("[>] Pending task"), "{rendered}");
    assert!(
        harness
            .app
            .context
            .as_ref()
            .is_some_and(|context| context.max > 0),
        "context fields should arrive with message.complete: {:?}",
        harness.app.context
    );
    assert!(rendered.contains("256k"), "{rendered}");

    type_text(&mut harness.app, "/todo status");
    harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        harness.app.transcript.iter().any(|entry| entry
            .text
            .contains("Tasks (open): 1/2 completed · 1 pending")),
        "{:?}",
        harness.app.transcript
    );
    harness.client.close();
}

#[tokio::test]
async fn app_driver_skin_personality_quick_alias_and_skill_commands_against_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let skill_dir = root.join("skills/demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo-skill\ndescription: Demo skill\n---\n# Demo Body\nFollow the steps.\n",
    )
    .unwrap();
    std::fs::write(
        root.join("config.yaml"),
        "quick_commands:\n  hi:\n    type: alias\n    target: status\n",
    )
    .unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[{"reply": {"type": "text", "chunks": ["Skill done"]}}]"#,
    );
    let server = RpcServer::with_fixture(root.clone(), fixture);
    let (client, incoming) = stdio_client(server);
    let mut harness = Harness::new(client, incoming);
    harness.start(1_000);
    harness
        .pump_until(Duration::from_secs(10), |app| app.session_id.is_some())
        .await;

    type_text(&mut harness.app, "/personality concise");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.transcript
                .iter()
                .any(|entry| entry.text.contains("Personality set to concise"))
        })
        .await;
    let personality = harness
        .client
        .request("config.get", json!({"key": "personality"}))
        .await
        .unwrap();
    assert_eq!(personality["value"], "concise");

    type_text(&mut harness.app, "/personality");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.transcript
                .iter()
                .any(|entry| entry.text.contains("Personality: concise"))
        })
        .await;

    type_text(&mut harness.app, "/skin solar");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.notice.as_deref() == Some("Skin → solar")
        })
        .await;
    let skin = harness
        .client
        .request("config.get", json!({"key": "skin"}))
        .await
        .unwrap();
    assert_eq!(skin["value"], "solar");

    // Quick alias directives re-dispatch the target slash command locally.
    type_text(&mut harness.app, "/hi");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.transcript
                .iter()
                .any(|entry| entry.text.contains("Session:"))
        })
        .await;

    // Skill directives send the expanded scaffold while showing the projected slash line.
    type_text(&mut harness.app, "/demo-skill check");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            !app.running
                && app
                    .transcript
                    .iter()
                    .any(|entry| entry.text == "Skill done")
        })
        .await;
    assert!(
        harness
            .app
            .transcript
            .iter()
            .any(|entry| entry.role == hermes_tui::Role::User && entry.text == "/demo-skill check"),
        "{:?}",
        harness.app.transcript
    );
    assert!(
        harness
            .app
            .transcript
            .iter()
            .any(|entry| entry.text.contains("Using skill demo-skill"))
    );
    harness.client.close();
}

struct FixtureBattery;

impl BatteryBackend for FixtureBattery {
    fn read(&self) -> BatteryReading {
        BatteryReading {
            available: true,
            percent: Some(44),
            plugged: Some(false),
        }
    }
}

#[tokio::test]
async fn app_driver_battery_status_and_save_formats_against_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "text", "chunks": ["saved reply"]}}
        ]"#,
    );
    let state_dir = dir.path().join("state");
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture)
        .with_battery_backend(Arc::new(FixtureBattery));
    let (client, incoming) = stdio_client(server);
    let app = App::with_options(hermes_tui::AppOptions {
        state_dir: Some(state_dir.clone()),
        ..hermes_tui::AppOptions::interactive()
    });
    let mut harness = Harness::with_app(app, client, incoming);
    harness.start(1_000);
    harness
        .pump_until(Duration::from_secs(10), |app| app.session_id.is_some())
        .await;
    let sid = harness.app.session_id.clone().unwrap();

    // Battery preference toggles, polls the injected system.battery seam live.
    type_text(&mut harness.app, "/statusbar battery on");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| app.battery.is_some())
        .await;
    let rendered = render_app_to_string(&harness.app, 140, 24);
    assert!(
        rendered.contains("🔋") && rendered.contains("44%"),
        "{rendered}"
    );
    assert_eq!(
        harness
            .client
            .request("config.get", json!({"key": "battery"}))
            .await
            .unwrap()["value"],
        "on"
    );
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.notice.as_deref() == Some("battery indicator on")
        })
        .await;

    type_text(&mut harness.app, "/statusbar battery status");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.transcript.iter().any(|entry| {
                entry
                    .text
                    .contains("battery indicator on — currently 🔋 44%")
            })
        })
        .await;

    // Indicator preference syncs through config.set/get too.
    type_text(&mut harness.app, "/statusbar indicator kaomoji");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.indicator_style == hermes_tui::dock::IndicatorStyle::Kaomoji
        })
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let indicator = harness
            .client
            .request("config.get", json!({"key": "indicator"}))
            .await
            .unwrap();
        if indicator["value"] == "kaomoji" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "indicator config never synced: {indicator}"
        );
        tokio::task::yield_now().await;
    }

    // Persist a turn so the session has a stored export snapshot.
    type_text(&mut harness.app, "hello");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            !app.running
                && app
                    .transcript
                    .iter()
                    .any(|entry| entry.text.contains("saved reply"))
        })
        .await;

    // /save renders through session.export on the gateway and writes locally.
    type_text(&mut harness.app, "/save json");
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.transcript
                .iter()
                .any(|entry| entry.text.starts_with("conversation saved to:"))
        })
        .await;
    let json_save = harness
        .local
        .iter()
        .find_map(|action| match action {
            LocalAction::WriteSaveFile { path, content } => Some((path.clone(), content.clone())),
            _ => None,
        })
        .expect("json save action");
    assert!(
        json_save.0.starts_with(
            &state_dir
                .join("sessions")
                .join("saved")
                .to_string_lossy()
                .into_owned()
        ),
        "{:?}",
        json_save.0
    );
    let parsed: Value = serde_json::from_str(&json_save.1).expect("valid saved json");
    assert_eq!(parsed["id"], sid);

    let html_path = dir.path().join("custom.html");
    type_text(
        &mut harness.app,
        &format!("/save html {} redact", html_path.display()),
    );
    let effects = harness
        .app
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    harness.dispatch(effects);
    harness
        .pump_until(Duration::from_secs(10), |app| {
            app.transcript.iter().any(|entry| {
                entry
                    .text
                    .contains(&format!("conversation saved to: {}", html_path.display()))
            })
        })
        .await;
    let html_save = harness
        .local
        .iter()
        .find_map(|action| match action {
            LocalAction::WriteSaveFile { path, content }
                if path == &html_path.to_string_lossy() =>
            {
                Some(content.clone())
            }
            _ => None,
        })
        .expect("html save content");
    assert!(html_save.contains("<html"), "{html_save}");
    harness.client.close();
}
