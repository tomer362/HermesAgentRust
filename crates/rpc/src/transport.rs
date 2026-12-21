//! Newline-delimited stdio and WebSocket transports for the JSON-RPC dispatcher.
//!
//! Both transports speak the exact same wire protocol: one JSON frame per line
//! (a WebSocket text message carries one frame), with `gateway.ready` sent as the
//! first frame and a bounded per-connection outbound mailbox. A slow peer that
//! fills its mailbox loses its subscription and is closed so it reconnects and
//! replays history instead of stalling other subscribers.

use std::io;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;

use crate::protocol::{error_frame, parse_error_frame, success_response};
use crate::server::RpcServer;

/// Upper bound on one inbound JSON frame (stdio line or WebSocket message).
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Bounded per-connection outbound frame mailbox.
pub const OUTBOUND_CAPACITY: usize = 1024;

#[derive(Clone, Debug)]
pub struct Peer {
    pub(crate) id: u64,
    pub(crate) tx: tokio::sync::mpsc::Sender<Value>,
    pub(crate) closed: CancellationToken,
}

impl Peer {
    pub(crate) fn new(id: u64, tx: tokio::sync::mpsc::Sender<Value>) -> Self {
        Self {
            id,
            tx,
            closed: CancellationToken::new(),
        }
    }

    pub(crate) async fn send_frame(&self, frame: Value) -> bool {
        self.tx.send(frame).await.is_ok()
    }
}

/// Serve one connection over newline-delimited JSON on any async reader/writer.
pub async fn serve_stdio<R, W>(server: RpcServer, reader: R, writer: W) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (peer, rx) = server.open_peer(OUTBOUND_CAPACITY);
    let writer_peer = peer.clone();
    let writer_task = tokio::spawn(stdio_writer(writer, rx, writer_peer.closed.clone()));
    if !peer.send_frame(server.ready_frame(false)).await {
        peer.closed.cancel();
    }
    let mut reader = BufReader::new(reader);
    loop {
        let line = tokio::select! {
            biased;
            () = peer.closed.cancelled() => break,
            line = read_bounded_line(&mut reader, MAX_FRAME_BYTES) => match line {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => {
                    let _ = peer
                        .send_frame(error_frame(
                            Value::Null,
                            -32700,
                            format!("frame error: {error}"),
                        ))
                        .await;
                    break;
                }
            },
        };
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        if !handle_inbound(&server, &peer, text).await {
            break;
        }
    }
    peer.closed.cancel();
    server.close_peer(peer.id);
    drop(peer);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer_task).await;
    Ok(())
}

/// Serve one connection on the process's stdin/stdout.
pub async fn run_stdio(server: RpcServer) -> io::Result<()> {
    serve_stdio(server, tokio::io::stdin(), tokio::io::stdout()).await
}

async fn stdio_writer<W>(
    mut writer: W,
    mut rx: tokio::sync::mpsc::Receiver<Value>,
    closed: CancellationToken,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    while let Some(frame) = rx.recv().await {
        let mut line = serde_json::to_string(&frame)
            .unwrap_or_else(|error| {
                format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{{\"code\":-32603,\"message\":\"response serialization error: {error}\"}}}}"
                )
            });
        line.push('\n');
        if writer.write_all(line.as_bytes()).await.is_err() {
            break;
        }
        if writer.flush().await.is_err() {
            break;
        }
    }
    closed.cancel();
    let _ = writer.shutdown().await;
    Ok(())
}

async fn read_bounded_line<R>(reader: &mut R, max_bytes: usize) -> io::Result<Option<Vec<u8>>>
where
    R: AsyncBufRead + Unpin,
{
    let mut out = Vec::new();
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok((!out.is_empty()).then_some(out));
        }
        if let Some(position) = buf.iter().position(|byte| *byte == b'\n') {
            if out.len().saturating_add(position) > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "frame exceeds maximum size",
                ));
            }
            out.extend_from_slice(&buf[..position]);
            reader.consume(position + 1);
            if out.ends_with(b"\r") {
                out.pop();
            }
            return Ok(Some(out));
        }
        let length = buf.len();
        if out.len().saturating_add(length) > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "frame exceeds maximum size",
            ));
        }
        out.extend_from_slice(buf);
        reader.consume(length);
    }
}

/// Accept one WebSocket connection and serve the shared JSON-RPC dispatcher.
pub async fn accept_websocket<S>(server: RpcServer, stream: S) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(MAX_FRAME_BYTES);
    config.max_frame_size = Some(MAX_FRAME_BYTES);
    let websocket = tokio_tungstenite::accept_async_with_config(stream, Some(config)).await?;
    let (peer, mut rx) = server.open_peer(OUTBOUND_CAPACITY);
    let (mut sink, mut incoming) = websocket.split();
    let closed_for_writer = peer.closed.clone();
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            let text = match serde_json::to_string(&frame) {
                Ok(text) => text,
                Err(error) => format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{{\"code\":-32603,\"message\":\"response serialization error: {error}\"}}}}"
                ),
            };
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
        closed_for_writer.cancel();
        let _ = sink.close().await;
    });
    if !peer.send_frame(server.ready_frame(true)).await {
        peer.closed.cancel();
    }
    loop {
        let next = tokio::select! {
            biased;
            () = peer.closed.cancelled() => break,
            next = incoming.next() => next,
        };
        let Some(message) = next else {
            break;
        };
        let message = match message {
            Ok(message) => message,
            Err(_) => break,
        };
        match message {
            Message::Text(text) => {
                let text = text.as_str().trim();
                if text.is_empty() {
                    continue;
                }
                if !handle_inbound(&server, &peer, text).await {
                    break;
                }
            }
            Message::Binary(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                if !handle_inbound(&server, &peer, text).await {
                    break;
                }
            }
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
    peer.closed.cancel();
    server.close_peer(peer.id);
    drop(peer);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer_task).await;
    Ok(())
}

/// Accept loop for a WebSocket listener. Failures on one connection do not stop
/// the listener.
pub async fn serve_websocket(listener: TcpListener, server: RpcServer) -> io::Result<()> {
    loop {
        let (stream, _address) = listener.accept().await?;
        let server = server.clone();
        tokio::spawn(async move {
            let _ = accept_websocket(server, stream).await;
        });
    }
}

async fn handle_inbound(server: &RpcServer, peer: &Peer, text: &str) -> bool {
    let frame: Value = match serde_json::from_str(text) {
        Ok(frame) => frame,
        Err(_) => {
            return peer.send_frame(parse_error_frame("parse error")).await;
        }
    };
    // Upstream answers the WebSocket heartbeat inline, before the serial
    // dispatcher, so a busy handler never starves liveness.
    if let Value::Object(object) = &frame
        && object.get("method").and_then(Value::as_str) == Some("gateway.ping")
    {
        let id = object.get("id").cloned().unwrap_or(Value::Null);
        return peer
            .send_frame(success_response(id, serde_json::json!({ "ok": true })))
            .await;
    }
    let outcome = server.dispatch_for_peer(frame, peer).await;
    if let Some(response) = outcome.response
        && !peer.send_frame(response).await
    {
        return false;
    }
    if let Some(action) = outcome.action {
        tokio::spawn(action);
    }
    true
}
