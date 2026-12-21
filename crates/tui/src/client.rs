//! Asynchronous JSON-RPC client loop over a [`FrameIo`] transport.
//!
//! One background task owns the transport, correlates client request IDs with
//! responses, and forwards gateway `event` notifications and server→client
//! requests over an unbounded UI-facing channel. The terminal loop applies a
//! bounded request timeout and closes the connection on exit, so the queue is
//! bounded by the protocol's own frame limits in practice.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hermes_rpc::{RpcError, error_response, success_response};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::transport::{BoxedFrameIo, TransportError};

/// Local JSON-RPC code used when a connection drops while a request is pending.
pub const CLIENT_DISCONNECTED: i32 = -32000;

#[derive(Debug, Clone)]
pub enum ClientIncoming {
    /// An `event` notification frame's `params` object
    /// (`type`, optional `session_id`, `payload`, `seq`).
    Event(Value),
    /// A server→client JSON-RPC request: the client must send a response with
    /// the same `id` (or decline unsupported methods with `-32601`).
    ServerRequest {
        id: Value,
        method: String,
        params: Value,
    },
    /// A malformed frame was skipped; the connection remains usable.
    ProtocolError(String),
    /// The transport ended. Pending requests resolve with an error first.
    Disconnected(String),
}

pub struct RpcConnection {
    pub client: RpcClient,
    pub incoming: mpsc::UnboundedReceiver<ClientIncoming>,
}

#[derive(Clone)]
pub struct RpcClient {
    next_id: Arc<AtomicU64>,
    outbox: mpsc::UnboundedSender<Outbound>,
}

enum Outbound {
    Request {
        key: String,
        frame: Value,
        pending: oneshot::Sender<Result<Value, RpcError>>,
    },
    Frame(Value),
    Close,
}

type Pending = HashMap<String, oneshot::Sender<Result<Value, RpcError>>>;

fn id_key(id: &Value) -> String {
    id.to_string()
}

fn error_from_value(error: &Value) -> RpcError {
    let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603) as i32;
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("rpc error")
        .to_owned();
    let mut rpc_error = RpcError::new(code, message);
    if let Some(data) = error.get("data") {
        rpc_error = rpc_error.with_data(data.clone());
    }
    rpc_error
}

fn resolve_all(pending: &mut Pending, message: &str) {
    for (_, tx) in pending.drain() {
        let _ = tx.send(Err(RpcError::new(CLIENT_DISCONNECTED, message.to_owned())));
    }
}

async fn send_or_fail(io: &mut BoxedFrameIo, frame: Value) -> Result<(), String> {
    io.send_frame(frame)
        .await
        .map_err(|error| error.to_string())
}

/// Start the client loop around an already-connected transport.
pub fn spawn_client(io: BoxedFrameIo) -> RpcConnection {
    let (outbox, mut outbox_rx) = mpsc::unbounded_channel::<Outbound>();
    let (incoming_tx, incoming_rx) = mpsc::unbounded_channel::<ClientIncoming>();
    let client = RpcClient {
        next_id: Arc::new(AtomicU64::new(1)),
        outbox,
    };
    tokio::spawn(async move {
        let mut io = io;
        let mut pending: Pending = HashMap::new();
        loop {
            tokio::select! {
                biased;
                outbound = outbox_rx.recv() => {
                    match outbound {
                        None => {
                            resolve_all(&mut pending, "connection closed");
                            let _ = incoming_tx.send(ClientIncoming::Disconnected(
                                "connection closed".to_owned(),
                            ));
                            break;
                        }
                        Some(Outbound::Close) => {
                            let _ = io.close().await;
                            resolve_all(&mut pending, "connection closed");
                            break;
                        }
                        Some(Outbound::Frame(frame)) => {
                            if let Err(error) = send_or_fail(&mut io, frame).await {
                                resolve_all(&mut pending, &error);
                                let _ = incoming_tx.send(ClientIncoming::Disconnected(error));
                                break;
                            }
                        }
                        Some(Outbound::Request { key, frame, pending: tx }) => {
                            if let Err(error) = send_or_fail(&mut io, frame).await {
                                let _ = tx.send(Err(RpcError::new(
                                    CLIENT_DISCONNECTED,
                                    error.clone(),
                                )));
                                resolve_all(&mut pending, &error);
                                let _ = incoming_tx.send(ClientIncoming::Disconnected(error));
                                break;
                            }
                            pending.insert(key, tx);
                        }
                    }
                }
                received = io.recv_frame() => {
                    match received {
                        Ok(Some(frame)) => {
                            if frame.get("method").and_then(Value::as_str) == Some("event") {
                                let params = frame.get("params").cloned().unwrap_or(Value::Null);
                                let _ = incoming_tx.send(ClientIncoming::Event(params));
                                continue;
                            }
                            if let Some(method) = frame.get("method").and_then(Value::as_str) {
                                let id = frame.get("id").cloned().unwrap_or(Value::Null);
                                let params = frame.get("params").cloned().unwrap_or(Value::Null);
                                let _ = incoming_tx.send(ClientIncoming::ServerRequest {
                                    id,
                                    method: method.to_owned(),
                                    params,
                                });
                                continue;
                            }
                            if let Some(id) = frame.get("id") {
                                let key = id_key(id);
                                if let Some(tx) = pending.remove(&key) {
                                    let outcome = if let Some(error) = frame.get("error") {
                                        Err(error_from_value(error))
                                    } else {
                                        Ok(frame.get("result").cloned().unwrap_or(Value::Null))
                                    };
                                    let _ = tx.send(outcome);
                                }
                                continue;
                            }
                            let _ = incoming_tx.send(ClientIncoming::ProtocolError(
                                "frame is neither an event, request, nor response".to_owned(),
                            ));
                        }
                        Ok(None) => {
                            let reason = "connection closed";
                            resolve_all(&mut pending, reason);
                            let _ = incoming_tx.send(ClientIncoming::Disconnected(
                                reason.to_owned(),
                            ));
                            break;
                        }
                        Err(TransportError::Protocol(message)) => {
                            let _ = incoming_tx.send(ClientIncoming::ProtocolError(message));
                        }
                        Err(TransportError::Closed) => {
                            let reason = "connection closed";
                            resolve_all(&mut pending, reason);
                            let _ = incoming_tx.send(ClientIncoming::Disconnected(
                                reason.to_owned(),
                            ));
                            break;
                        }
                        Err(TransportError::Io(message)) => {
                            resolve_all(&mut pending, &message);
                            let _ = incoming_tx.send(ClientIncoming::Disconnected(message));
                            break;
                        }
                    }
                }
            }
        }
        resolve_all(&mut pending, "connection closed");
    });
    RpcConnection {
        client,
        incoming: incoming_rx,
    }
}

impl RpcClient {
    /// Send one JSON-RPC request and await its response. The client loop keeps
    /// delivering events and server requests while this waits.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let id_value = Value::from(id);
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id_value,
            "method": method,
            "params": params,
        });
        if self
            .outbox
            .send(Outbound::Request {
                key: id_key(&id_value),
                frame,
                pending: tx,
            })
            .is_err()
        {
            return Err(RpcError::new(CLIENT_DISCONNECTED, "connection closed"));
        }
        rx.await
            .unwrap_or_else(|_| Err(RpcError::new(CLIENT_DISCONNECTED, "connection closed")))
    }

    /// Send a JSON-RPC response frame for a server→client request.
    pub fn respond(&self, id: Value, result: Value) -> bool {
        self.outbox
            .send(Outbound::Frame(success_response(id, result)))
            .is_ok()
    }

    /// Send an error response frame for a server→client request.
    pub fn respond_error(&self, id: Value, code: i32, message: impl Into<String>) -> bool {
        self.outbox
            .send(Outbound::Frame(error_response(
                id,
                &RpcError::new(code, message),
            )))
            .is_ok()
    }

    pub fn notify(&self, method: &str, params: Value) -> bool {
        self.outbox
            .send(Outbound::Frame(json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
            })))
            .is_ok()
    }

    /// Close the underlying transport.
    pub fn close(&self) {
        let _ = self.outbox.send(Outbound::Close);
    }
}
