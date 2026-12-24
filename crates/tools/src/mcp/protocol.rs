//! Injectable JSON-RPC frame transport seam and an in-memory fake MCP server transport.
//!
//! `FrameTransport` is the byte-frame boundary used by [`super::client::McpClient`] for
//! stdio and for embedders/tests that supply an in-memory or scripted server. `InMemoryTransport`
//! pairs a client transport with an `InMemoryServer` using bounded unbounded channels, so
//! session initialization, notifications, sampling/elicitation server requests and shutdown
//! can be driven deterministically without spawning a child process.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use super::client::McpError;

/// Byte-oriented MCP JSON-RPC frame transport (`\n`-delimited frames).
#[async_trait]
pub trait FrameTransport: Send + Sync {
    /// Send one complete frame (including its trailing newline, when the transport uses one).
    async fn send_frame(&self, frame: Vec<u8>) -> Result<(), McpError>;
    /// Receive the next frame, or `None` when the peer closed the connection.
    async fn recv_frame(&self) -> Result<Option<Vec<u8>>, McpError>;
    /// Close the transport; idempotent.
    async fn close(&self) {}
}

struct InMemoryClientSide {
    to_server: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    from_server: AsyncMutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    closed: AtomicBool,
}

/// Client side of the in-memory transport. Created by [`InMemoryTransport::pair`].
pub struct InMemoryTransport {
    inner: InMemoryClientSide,
}

/// Fake server side of the in-memory transport: receives client frames and pushes server
/// frames/notifications. Supports scripted session/server-request tests.
pub struct InMemoryServer {
    from_client: AsyncMutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    to_client: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    closed: AtomicBool,
}

impl InMemoryTransport {
    /// Create a connected `(client transport, fake server)` pair.
    pub fn pair() -> (Arc<dyn FrameTransport>, Arc<InMemoryServer>) {
        let (to_server_tx, to_server_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (to_client_tx, to_client_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let client = Arc::new(Self {
            inner: InMemoryClientSide {
                to_server: Mutex::new(Some(to_server_tx)),
                from_server: AsyncMutex::new(to_client_rx),
                closed: AtomicBool::new(false),
            },
        });
        let server = Arc::new(InMemoryServer {
            from_client: AsyncMutex::new(to_server_rx),
            to_client: Mutex::new(Some(to_client_tx)),
            closed: AtomicBool::new(false),
        });
        (client, server)
    }
}

#[async_trait]
impl FrameTransport for InMemoryTransport {
    async fn send_frame(&self, frame: Vec<u8>) -> Result<(), McpError> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(McpError::Closed(
                "in-memory MCP transport is closed".to_owned(),
            ));
        }
        let guard = self
            .inner
            .to_server
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(sender) = guard.as_ref() else {
            return Err(McpError::Closed(
                "in-memory MCP transport is closed".to_owned(),
            ));
        };
        sender
            .send(frame)
            .map_err(|_| McpError::Closed("in-memory MCP server closed".to_owned()))
    }

    async fn recv_frame(&self) -> Result<Option<Vec<u8>>, McpError> {
        let mut receiver = self.inner.from_server.lock().await;
        Ok(receiver.recv().await)
    }

    async fn close(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        let _ = self
            .inner
            .to_server
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

impl InMemoryServer {
    /// Receive the next raw client frame, or `None` when the client closed/disconnected.
    pub async fn recv_raw(&self) -> Option<Vec<u8>> {
        let mut receiver = self.from_client.lock().await;
        receiver.recv().await
    }

    /// Receive and parse the next JSON-RPC message from the client.
    pub async fn recv_json(&self) -> Option<Value> {
        loop {
            let frame = self.recv_raw().await?;
            let Ok(text) = std::str::from_utf8(&frame) else {
                continue;
            };
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(text) {
                return Some(value);
            }
        }
    }

    /// Send a raw server frame (appends a newline when missing).
    pub fn send_raw(&self, mut frame: Vec<u8>) {
        if !frame.ends_with(b"\n") {
            frame.push(b'\n');
        }
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let guard = self
            .to_client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(sender) = guard.as_ref() {
            let _ = sender.send(frame);
        }
    }

    /// Send one JSON-RPC value to the client.
    pub fn send_json(&self, value: &Value) {
        if let Ok(mut bytes) = serde_json::to_vec(value) {
            bytes.push(b'\n');
            self.send_raw(bytes);
        }
    }

    /// Close the server side (client's receive loop sees EOF).
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self
            .to_client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}
