use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use hermes_contracts::{TokenUsage, TurnEvent};
use hermes_rpc::RpcServer;
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
use hermes_rpc::transport::{accept_websocket, serve_stdio};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

fn server_with_runner(root: &tempfile::TempDir, runner: Arc<dyn TurnRunner>) -> RpcServer {
    RpcServer::new(root.path().to_path_buf(), runner)
}

fn write_fixture(dir: &tempfile::TempDir, steps: &str) -> PathBuf {
    let path = dir.path().join("fixture.json");
    std::fs::write(&path, steps).expect("write fixture");
    path
}

struct ScriptedRunner;

#[async_trait]
impl TurnRunner for ScriptedRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
        }
    }

    async fn run(
        &self,
        request: TurnRunRequest,
        events: mpsc::Sender<TurnEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        if request.text == "slow" {
            let _ = events
                .send(TurnEvent::Text {
                    delta: "partial".to_owned(),
                })
                .await;
            cancel.cancelled().await;
            return Err(TurnFailure {
                cancelled: true,
                message: "turn cancelled".to_owned(),
                transcript: None,
            });
        }
        if request.text == "reason" {
            let _ = events
                .send(TurnEvent::Reasoning {
                    delta: "plan".to_owned(),
                })
                .await;
        }
        let _ = events
            .send(TurnEvent::Usage {
                counts: TokenUsage {
                    input_tokens: 3,
                    output_tokens: 2,
                    ..TokenUsage::default()
                },
            })
            .await;
        let _ = events
            .send(TurnEvent::Text {
                delta: "done".to_owned(),
            })
            .await;
        Ok(TurnOutcome {
            response: "done".to_owned(),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &Value) {
    writer
        .write_all(format!("{}\n", serde_json::to_string(frame).unwrap()).as_bytes())
        .await
        .unwrap();
    writer.flush().await.unwrap();
}

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Value {
    loop {
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("timed out waiting for frame")
            .expect("read frame");
        assert!(read > 0, "connection closed before a frame arrived");
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        return serde_json::from_str(line).expect("valid frame json");
    }
}

async fn ws_send<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>, frame: &Value) {
    let text = serde_json::to_string(frame).unwrap();
    tokio::time::timeout(Duration::from_secs(5), ws.send(Message::Text(text.into())))
        .await
        .expect("send timeout")
        .expect("send frame");
}

async fn ws_recv<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>) -> Value {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for ws frame")
            .expect("ws closed")
            .expect("ws frame error");
        match message {
            Message::Text(text) => {
                return serde_json::from_str(text.as_str()).expect("valid json frame");
            }
            Message::Binary(bytes) => {
                return serde_json::from_slice(&bytes).expect("valid json frame");
            }
            Message::Close(_) => panic!("ws closed before a frame arrived"),
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
}

async fn ws_connect(
    server: RpcServer,
) -> (
    WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        accept_websocket(server, stream).await.unwrap();
    });
    let (ws, _response) = tokio_tungstenite::connect_async(format!("ws://{address}"))
        .await
        .unwrap();
    (ws, task)
}

async fn ws_request<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    ws_send(
        ws,
        &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )
    .await;
    ws_recv(ws).await
}

#[tokio::test]
async fn stdio_framing_handshake_ping_notifications_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let server = RpcServer::with_profile_backend(dir.path().to_path_buf());
    let (client, server_io) = tokio::io::duplex(256 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let task = tokio::spawn(serve_stdio(server, server_read, server_write));
    let (client_read, mut client_write) = tokio::io::split(client);
    let mut client_reader = BufReader::new(client_read);

    let ready = read_frame(&mut client_reader).await;
    assert_eq!(ready["method"], "event");
    assert_eq!(ready["params"]["type"], "gateway.ready");
    assert!(ready["params"]["payload"]["skin"].is_object());
    assert_eq!(ready["params"]["payload"]["change_events"], true);
    assert!(ready["params"]["payload"]["replay_epoch"].is_string());
    assert!(ready["params"]["payload"].get("heartbeat").is_none());

    write_frame(
        &mut client_write,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
    )
    .await;
    let pong = read_frame(&mut client_reader).await;
    assert_eq!(pong["result"], json!({"pong": true}));
    assert_eq!(pong["id"], 1);

    // Two frames back-to-back, plus a notification that produces no frame.
    let two = format!(
        "{}\n{}\n{}\n",
        json!({"jsonrpc": "2.0", "id": 2, "method": "gateway.ping"}),
        json!({"jsonrpc": "2.0", "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "gateway.ping"}),
    );
    client_write.write_all(two.as_bytes()).await.unwrap();
    client_write.flush().await.unwrap();
    let first = read_frame(&mut client_reader).await;
    let second = read_frame(&mut client_reader).await;
    assert_eq!(first["id"], 2);
    assert_eq!(first["result"], json!({"ok": true}));
    assert_eq!(second["id"], 3);
    assert_eq!(second["result"], json!({"ok": true}));

    client_write.write_all(b"not-json\n").await.unwrap();
    client_write.flush().await.unwrap();
    let parse_error = read_frame(&mut client_reader).await;
    assert_eq!(parse_error["error"]["code"], -32700);
    assert_eq!(parse_error["error"]["message"], "parse error");
    assert_eq!(parse_error["id"], Value::Null);

    write_frame(
        &mut client_write,
        &json!({"jsonrpc": "2.0", "id": 4, "method": "bogus"}),
    )
    .await;
    let unknown = read_frame(&mut client_reader).await;
    assert_eq!(unknown["error"]["code"], -32601);
    assert_eq!(
        unknown["error"]["message"],
        "unknown method: bogus — not available on this Hermes backend"
    );

    write_frame(
        &mut client_write,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "session.status",
            "params": {"session_id": "missing", "extra": 1}
        }),
    )
    .await;
    let extra = read_frame(&mut client_reader).await;
    assert_eq!(extra["error"]["code"], 4000);
    assert!(
        extra["error"]["message"].as_str().unwrap().starts_with(
            "invalid params for session.status: extra: Extra inputs are not permitted"
        )
    );

    client_write.shutdown().await.unwrap();
    drop(client_write);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("stdio task should finish on EOF")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn websocket_loopback_handshake_ping_and_notifications() {
    let dir = tempfile::tempdir().unwrap();
    let server = server_with_runner(&dir, Arc::new(ScriptedRunner));
    let (mut ws, task) = ws_connect(server).await;

    let ready = ws_recv(&mut ws).await;
    assert_eq!(ready["method"], "event");
    assert_eq!(ready["params"]["type"], "gateway.ready");
    assert_eq!(ready["params"]["payload"]["heartbeat"], true);
    assert!(ready["params"]["payload"]["replay_epoch"].is_string());

    let pong = ws_request(&mut ws, 1, "ping", json!({})).await;
    assert_eq!(pong["result"], json!({"pong": true}));

    let hb = ws_request(&mut ws, 2, "gateway.ping", json!({})).await;
    assert_eq!(hb["result"], json!({"ok": true}));

    ws_send(
        &mut ws,
        &json!({"jsonrpc": "2.0", "method": "gateway.capabilities"}),
    )
    .await;
    ws_send(
        &mut ws,
        &json!({"jsonrpc": "2.0", "id": 3, "method": "gateway.capabilities", "params": {}}),
    )
    .await;
    let caps = ws_recv(&mut ws).await;
    assert_eq!(caps["id"], 3);
    assert_eq!(caps["result"]["per_session_exclusive_submit"], true);

    let _ = tokio::time::timeout(Duration::from_secs(5), ws.close(None)).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn websocket_chat_streams_runtime_fixture_and_replays_events() {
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
    let (mut ws, task) = ws_connect(server).await;
    let ready = ws_recv(&mut ws).await;
    let ready_epoch = ready["params"]["payload"]["replay_epoch"]
        .as_str()
        .unwrap()
        .to_owned();

    let created = ws_request(&mut ws, 1, "session.create", json!({"title": "Test Chat"})).await;
    assert!(created.get("error").is_none(), "create failed: {created}");
    let sid = created["result"]["session_id"].as_str().unwrap().to_owned();
    assert_eq!(created["result"]["stored_session_id"], sid);
    assert_eq!(created["result"]["message_count"], 0);
    assert_eq!(created["result"]["messages"], json!([]));
    assert_eq!(created["result"]["info"]["title"], "Test Chat");
    assert!(created["result"]["info"]["cwd"].is_string());

    let bad_cwd = ws_request(
        &mut ws,
        2,
        "session.create",
        json!({"cwd": "/definitely/not/a/real/workspace/path"}),
    )
    .await;
    assert_eq!(bad_cwd["error"]["code"], 4017);
    assert!(
        bad_cwd["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("working directory does not exist:")
    );

    let status = ws_request(&mut ws, 3, "session.status", json!({"session_id": sid})).await;
    assert!(
        status["result"]["output"]
            .as_str()
            .unwrap()
            .contains(&format!("Session: {sid}"))
    );

    // Prompt returns first; the streaming turn follows as event frames.
    let submitted = ws_request(
        &mut ws,
        4,
        "prompt.submit",
        json!({"session_id": sid, "text": "hello"}),
    )
    .await;
    assert_eq!(submitted["result"], json!({"status": "streaming"}));

    let mut event_types = Vec::new();
    let mut deltas = String::new();
    let mut completion = None;
    while completion.is_none() {
        let frame = ws_recv(&mut ws).await;
        assert_eq!(frame["method"], "event");
        let event_type = frame["params"]["type"].as_str().unwrap().to_owned();
        assert!(frame["params"]["seq"].as_u64().is_some());
        if event_type == "message.delta" {
            deltas.push_str(frame["params"]["payload"]["text"].as_str().unwrap());
        }
        if event_type == "message.complete" {
            completion = Some(frame["params"]["payload"].clone());
        }
        event_types.push(event_type);
    }
    assert_eq!(
        event_types.first().map(String::as_str),
        Some("message.start")
    );
    assert_eq!(deltas, "Hello world");
    let completion = completion.unwrap();
    assert_eq!(completion["status"], "complete");
    assert_eq!(completion["text"], "Hello world");
    assert_eq!(completion["response_previewed"], true);
    assert!(completion["usage"]["total"].is_number());

    let replay = ws_request(
        &mut ws,
        5,
        "session.events.since",
        json!({"session_id": sid, "last_seen": 0}),
    )
    .await;
    let result = &replay["result"];
    assert_eq!(result["epoch"], ready_epoch);
    assert_eq!(result["truncated"], false);
    assert_eq!(result["open_requests"], json!([]));
    let events = result["events"].as_array().unwrap();
    assert!(!events.is_empty());
    assert_eq!(events.len() as u64, result["latest_seq"].as_u64().unwrap());
    assert_eq!(events.len() as u64, result["count"].as_u64().unwrap());
    let mut last_seq = 0;
    for event in events {
        let seq = event["seq"].as_u64().unwrap();
        assert!(seq > last_seq);
        last_seq = seq;
    }
    let replay_after = ws_request(
        &mut ws,
        6,
        "session.events.since",
        json!({"session_id": sid, "last_seen": last_seq}),
    )
    .await;
    assert_eq!(replay_after["result"]["events"], json!([]));
    assert_eq!(replay_after["result"]["count"], 0);

    let bad_since = ws_request(
        &mut ws,
        7,
        "session.events.since",
        json!({"session_id": sid, "last_seen": "nope"}),
    )
    .await;
    assert_eq!(bad_since["error"]["code"], -32602);
    assert_eq!(
        bad_since["error"]["message"],
        "invalid params: last_seen must be an integer"
    );

    let stats = ws_request(&mut ws, 8, "session.events.stats", json!({})).await;
    assert!(stats["result"]["sessions"].as_u64().unwrap() >= 1);
    assert_eq!(stats["result"]["max_per_session"], 512);

    let listed = ws_request(&mut ws, 9, "session.list", json!({})).await;
    let rows = listed["result"]["sessions"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|row| row["id"] == sid)
        .unwrap_or_else(|| panic!("session {sid} missing from {rows:?}"));
    assert_eq!(row["title"], "Test Chat");
    assert_eq!(row["message_count"], 2);
    assert_eq!(row["source"], "tui");
    assert_eq!(row["preview"], "hello");

    let resumed_live = ws_request(&mut ws, 10, "session.resume", json!({"session_id": sid})).await;
    assert_eq!(resumed_live["result"]["session_id"], sid);
    assert_eq!(resumed_live["result"]["resumed"], sid);
    assert_eq!(resumed_live["result"]["message_count"], 2);
    assert_eq!(resumed_live["result"]["messages"][0]["role"], "user");
    assert_eq!(resumed_live["result"]["messages"][0]["text"], "hello");
    assert_eq!(resumed_live["result"]["messages"][1]["role"], "assistant");
    assert_eq!(resumed_live["result"]["messages"][1]["text"], "Hello world");

    let active = ws_request(
        &mut ws,
        11,
        "session.active_list",
        json!({"current_session_id": sid}),
    )
    .await;
    let active_row = active["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == sid)
        .unwrap()
        .clone();
    assert_eq!(active_row["current"], true);
    assert_eq!(active_row["status"], "idle");
    assert_eq!(active_row["message_count"], 2);

    let closed = ws_request(&mut ws, 12, "session.close", json!({"session_id": sid})).await;
    assert_eq!(closed["result"]["closed"], true);

    let resumed_stored =
        ws_request(&mut ws, 13, "session.resume", json!({"session_id": sid})).await;
    assert_eq!(resumed_stored["result"]["session_id"], sid);
    assert_eq!(
        resumed_stored["result"]["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        resumed_stored["result"]["info"]["model"],
        "(scripted fixture)"
    );

    let omitted = ws_request(
        &mut ws,
        14,
        "session.resume",
        json!({"session_id": sid, "omit_messages": true}),
    )
    .await;
    assert_eq!(omitted["result"]["messages"], json!([]));
    assert_eq!(omitted["result"]["messages_omitted"], true);
    assert_eq!(omitted["result"]["message_count"], 2);

    let closed = ws_request(&mut ws, 15, "session.close", json!({"session_id": sid})).await;
    assert_eq!(closed["result"]["closed"], true);
    let deleted = ws_request(&mut ws, 16, "session.delete", json!({"session_id": sid})).await;
    assert_eq!(deleted["result"], json!({"deleted": sid}));
    let missing = ws_request(&mut ws, 17, "session.resume", json!({"session_id": sid})).await;
    assert_eq!(missing["error"]["code"], 4007);
    assert_eq!(missing["error"]["message"], "session not found");

    let _ = tokio::time::timeout(Duration::from_secs(5), ws.close(None)).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn websocket_chat_stop_steer_busy_and_idempotency() {
    let dir = tempfile::tempdir().unwrap();
    let server = server_with_runner(&dir, Arc::new(ScriptedRunner));
    let (mut ws, task) = ws_connect(server).await;
    let _ready = ws_recv(&mut ws).await;

    let created = ws_request(
        &mut ws,
        1,
        "session.create",
        json!({"idempotency_key": "retry-key"}),
    )
    .await;
    let sid = created["result"]["session_id"].as_str().unwrap().to_owned();
    let created_again = ws_request(
        &mut ws,
        2,
        "session.create",
        json!({"idempotency_key": "retry-key"}),
    )
    .await;
    assert_eq!(created_again["result"]["session_id"], sid);

    let submitted = ws_request(
        &mut ws,
        3,
        "prompt.submit",
        json!({"session_id": sid, "text": "slow"}),
    )
    .await;
    assert_eq!(submitted["result"], json!({"status": "streaming"}));

    let start = ws_recv(&mut ws).await;
    assert_eq!(start["params"]["type"], "message.start");
    let delta = ws_recv(&mut ws).await;
    assert_eq!(delta["params"]["type"], "message.delta");
    assert_eq!(delta["params"]["payload"]["text"], "partial");

    let busy = ws_request(
        &mut ws,
        4,
        "prompt.submit",
        json!({"session_id": sid, "text": "second"}),
    )
    .await;
    assert_eq!(busy["error"]["code"], 4009);
    assert_eq!(busy["error"]["message"], "session busy");

    let steered = ws_request(
        &mut ws,
        5,
        "session.steer",
        json!({"session_id": sid, "text": "hint"}),
    )
    .await;
    assert_eq!(
        steered["result"],
        json!({"status": "queued", "text": "hint"})
    );

    let stopped = ws_request(&mut ws, 6, "session.interrupt", json!({"session_id": sid})).await;
    assert_eq!(stopped["result"], json!({"status": "interrupted"}));

    let completion = loop {
        let frame = ws_recv(&mut ws).await;
        if frame["params"]["type"] == "message.complete" {
            break frame;
        }
    };
    assert_eq!(completion["params"]["payload"]["status"], "interrupted");
    assert_eq!(completion["params"]["payload"]["text"], "");
    assert!(completion["params"]["payload"].get("error").is_none());

    let status = ws_request(&mut ws, 7, "session.status", json!({"session_id": sid})).await;
    assert!(
        status["result"]["output"]
            .as_str()
            .unwrap()
            .contains("Status: idle")
    );

    let idle_steer = ws_request(
        &mut ws,
        8,
        "session.steer",
        json!({"session_id": sid, "text": "late"}),
    )
    .await;
    assert_eq!(idle_steer["result"]["status"], "rejected");

    let submitted = ws_request(
        &mut ws,
        9,
        "prompt.submit",
        json!({"session_id": sid, "text": "fast"}),
    )
    .await;
    assert_eq!(submitted["result"], json!({"status": "streaming"}));
    let completion = loop {
        let frame = ws_recv(&mut ws).await;
        if frame["params"]["type"] == "message.complete" {
            break frame;
        }
    };
    assert_eq!(completion["params"]["payload"]["status"], "complete");
    assert_eq!(completion["params"]["payload"]["text"], "done");
    assert_eq!(completion["params"]["payload"]["usage"]["total"], 5);

    let empty_text = ws_request(
        &mut ws,
        10,
        "prompt.submit",
        json!({"session_id": sid, "text": "   "}),
    )
    .await;
    assert_eq!(empty_text["error"]["code"], 4002);
    assert_eq!(empty_text["error"]["message"], "text is required");

    let delete_active = ws_request(&mut ws, 11, "session.delete", json!({"session_id": sid})).await;
    assert_eq!(delete_active["error"]["code"], 4023);
    assert_eq!(
        delete_active["error"]["message"],
        "cannot delete an active session"
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), ws.close(None)).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn direct_dispatch_errors_and_fixture_turn_replay() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {
                "expected_messages": [{"role": "user", "content": "ping me"}],
                "reply": {"type": "text", "chunks": ["pong"]}
            }
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);

    let invalid = server.dispatch(json!([])).await.unwrap();
    assert_eq!(invalid["error"]["code"], -32600);
    assert_eq!(
        invalid["error"]["message"],
        "invalid request: expected an object"
    );

    let unknown = server
        .dispatch(json!({"id": 1, "method": "not.a.method"}))
        .await
        .unwrap();
    assert_eq!(unknown["error"]["code"], -32601);

    assert!(
        server
            .dispatch(json!({"jsonrpc": "2.0", "method": "ping"}))
            .await
            .is_none()
    );

    let extra = server
        .dispatch(json!({"id": 2, "method": "ping", "params": {"extra": true}}))
        .await
        .unwrap();
    assert_eq!(extra["error"]["code"], 4000);

    let missing_session = server
        .dispatch(json!({"id": 3, "method": "session.status", "params": {"session_id": "nope"}}))
        .await
        .unwrap();
    assert_eq!(missing_session["error"]["code"], 4001);

    let missing_id = server
        .dispatch(json!({"id": 4, "method": "session.resume", "params": {}}))
        .await
        .unwrap();
    assert_eq!(missing_id["error"]["code"], 4006);
    assert_eq!(missing_id["error"]["message"], "session_id required");

    let missing_stored = server
        .dispatch(json!({"id": 5, "method": "session.resume", "params": {"session_id": "missing"}}))
        .await
        .unwrap();
    assert_eq!(missing_stored["error"]["code"], 4007);

    let missing_prompt = server
        .dispatch(json!({"id": 6, "method": "prompt.submit", "params": {"session_id": "missing", "text": "hi"}}))
        .await
        .unwrap();
    assert_eq!(missing_prompt["error"]["code"], 4001);

    let seeds = server
        .dispatch(json!({"id": 7, "method": "session.create", "params": {"messages": [{"role": "user", "content": "x"}]}}))
        .await
        .unwrap();
    assert!(seeds.get("error").is_none(), "{seeds}");
    assert_eq!(seeds["result"]["message_count"], 1);
    assert_eq!(seeds["result"]["messages"][0]["text"], "x");

    let close_unknown = server
        .dispatch(json!({"id": 8, "method": "session.close", "params": {"session_id": "nope"}}))
        .await
        .unwrap();
    assert_eq!(
        close_unknown["result"],
        json!({"closed": false, "messages": []})
    );

    let delete_missing_id = server
        .dispatch(json!({"id": 9, "method": "session.delete", "params": {}}))
        .await
        .unwrap();
    assert_eq!(delete_missing_id["error"]["code"], 4006);

    let delete_missing = server
        .dispatch(json!({"id": 10, "method": "session.delete", "params": {"session_id": "ghost"}}))
        .await
        .unwrap();
    assert_eq!(delete_missing["error"]["code"], 4007);

    let created = server
        .dispatch(json!({"id": 11, "method": "session.create", "params": {}}))
        .await
        .unwrap();
    let sid = created["result"]["session_id"].as_str().unwrap().to_owned();

    let submitted = server
        .dispatch(json!({"id": 12, "method": "prompt.submit", "params": {"session_id": sid, "text": "ping me"}}))
        .await
        .unwrap();
    assert_eq!(submitted["result"], json!({"status": "streaming"}));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let completion = loop {
        let replay = server
            .dispatch(json!({"id": 13, "method": "session.events.since", "params": {"session_id": sid, "last_seen": 0}}))
            .await
            .unwrap();
        if let Some(complete) = replay["result"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["type"] == "message.complete")
        {
            break complete["payload"].clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "fixture turn did not complete"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(completion["status"], "complete");
    assert_eq!(completion["text"], "pong");
}

#[tokio::test]
async fn reasoning_delta_and_show_reasoning_config_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {
                "reply": {"type": "text", "chunks": ["done"],
                    "reasoning": [{"type": "thinking", "thinking": "plan"}]}
            },
            {
                "reply": {"type": "text", "chunks": ["done"],
                    "reasoning": [{"type": "thinking", "thinking": "plan"}]}
            }
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let created = server
        .dispatch(json!({"id": 1, "method": "session.create", "params": {}}))
        .await
        .unwrap();
    let sid = created["result"]["session_id"].as_str().unwrap().to_owned();

    let first = server
        .dispatch(json!({
            "id": 2, "method": "prompt.submit",
            "params": {"session_id": sid, "text": "first"}
        }))
        .await
        .unwrap();
    assert_eq!(first["result"], json!({"status": "streaming"}));
    let events = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let replay = server
                .dispatch(json!({
                    "id": 3, "method": "session.events.since",
                    "params": {"session_id": sid, "last_seen": 0}
                }))
                .await
                .unwrap();
            let events = replay["result"]["events"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if events
                .iter()
                .any(|event| event["type"] == "message.complete")
            {
                return events;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("turn completes");
    let reasoning: String = events
        .iter()
        .filter(|event| event["type"] == "reasoning.delta")
        .filter_map(|event| event["payload"]["text"].as_str())
        .collect();
    assert_eq!(reasoning, "plan");

    let got = server
        .dispatch(json!({
            "id": 4, "method": "config.get",
            "params": {"session_id": sid, "key": "reasoning"}
        }))
        .await
        .unwrap();
    assert_eq!(got["result"]["display"], "show");
    let hidden = server
        .dispatch(json!({
            "id": 5, "method": "config.set",
            "params": {"session_id": sid, "key": "reasoning", "value": "hide"}
        }))
        .await
        .unwrap();
    assert_eq!(hidden["result"]["value"], "hide");
    assert_eq!(hidden["result"]["display"], "hide");
    let config = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
    assert!(config.contains("show_reasoning: false"), "{config}");
    let got = server
        .dispatch(json!({
            "id": 6, "method": "config.get",
            "params": {"session_id": sid, "key": "reasoning"}
        }))
        .await
        .unwrap();
    assert_eq!(got["result"]["display"], "hide");

    let second = server
        .dispatch(json!({
            "id": 7, "method": "prompt.submit",
            "params": {"session_id": sid, "text": "second"}
        }))
        .await
        .unwrap();
    assert_eq!(second["result"], json!({"status": "streaming"}));
    let events = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let replay = server
                .dispatch(json!({
                    "id": 8, "method": "session.events.since",
                    "params": {"session_id": sid, "last_seen": 0}
                }))
                .await
                .unwrap();
            let events = replay["result"]["events"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if events
                .iter()
                .filter(|event| event["type"] == "message.complete")
                .count()
                >= 2
            {
                return events;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("second turn completes");
    let completions = events
        .iter()
        .filter(|event| event["type"] == "message.complete")
        .count();
    let reasoning_count = events
        .iter()
        .filter(|event| event["type"] == "reasoning.delta")
        .count();
    assert_eq!(completions, 2);
    assert_eq!(reasoning_count, 1, "{events:?}");

    let shown = server
        .dispatch(json!({
            "id": 9, "method": "config.set",
            "params": {"key": "reasoning", "value": "show"}
        }))
        .await
        .unwrap();
    assert_eq!(shown["result"]["value"], "show");
    let config = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
    assert!(config.contains("show_reasoning: true"), "{config}");

    let got = server
        .dispatch(json!({
            "id": 10, "method": "config.get",
            "params": {"session_id": sid, "key": "reasoning"}
        }))
        .await
        .unwrap();
    assert_eq!(got["result"]["reasoning_full"], false, "{got}");
    let full = server
        .dispatch(json!({
            "id": 11, "method": "config.set",
            "params": {"key": "reasoning", "value": "full"}
        }))
        .await
        .unwrap();
    assert_eq!(full["result"]["value"], "full", "{full}");
    let config = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
    assert!(config.contains("reasoning_full: true"), "{config}");
    let got = server
        .dispatch(json!({
            "id": 12, "method": "config.get",
            "params": {"session_id": sid, "key": "reasoning"}
        }))
        .await
        .unwrap();
    assert_eq!(got["result"]["reasoning_full"], true, "{got}");
    let clamped = server
        .dispatch(json!({
            "id": 13, "method": "slash.exec",
            "params": {"session_id": sid, "command": "reasoning clamp"}
        }))
        .await
        .unwrap();
    assert_eq!(
        clamped["result"]["output"], "Reasoning display set to clamp",
        "{clamped}"
    );
    let config = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
    assert!(config.contains("reasoning_full: false"), "{config}");
}
