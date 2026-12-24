//! Best-effort sidecar event publisher for the dashboard `/api/pub` relay.
//!
//! Mirrors upstream `ui-tui/src/gatewayClient.ts` (and `tui_gateway/event_publisher.py`):
//! when `HERMES_TUI_SIDECAR_URL` is set, every gateway `event` frame is mirrored to that
//! WebSocket as the same JSON-RPC envelope (`/api/pub` rebroadcasts text verbatim to
//! `/api/events` subscribers on its channel). Bounded queue, drop on full, silent on failure
//! so the agent loop never blocks on the sidebar transport and URL credentials never log.

use futures_util::SinkExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

pub const SIDECAR_QUEUE_BYTES: usize = 256;

/// Non-blocking publisher handle. A disabled handle drops publishes.
pub struct SidecarPublisher {
    tx: Option<mpsc::Sender<Value>>,
}

impl SidecarPublisher {
    /// Disabled publisher (no sidecar URL configured).
    pub fn disabled() -> Self {
        Self { tx: None }
    }

    /// Parse `HERMES_TUI_SIDECAR_URL` from the environment. Empty/unset disables publishing.
    pub fn from_env() -> Self {
        match std::env::var("HERMES_TUI_SIDECAR_URL") {
            Ok(url) if !url.trim().is_empty() => Self::connect(url.trim().to_owned()),
            _ => Self::disabled(),
        }
    }

    /// Connect in a background task and publish queued event frames. A failed connect is
    /// silent (best-effort sidebar feed).
    pub fn connect(url: String) -> Self {
        let (tx, mut rx) = mpsc::channel::<Value>(SIDECAR_QUEUE_BYTES);
        tokio::spawn(async move {
            let Ok((mut socket, _response)) = tokio_tungstenite::connect_async(url.as_str()).await
            else {
                return;
            };
            while let Some(frame) = rx.recv().await {
                let Ok(text) = serde_json::to_string(&frame) else {
                    continue;
                };
                if socket.send(Message::Text(text.into())).await.is_err() {
                    return;
                }
            }
            let _ = socket.close(None).await;
        });
        Self { tx: Some(tx) }
    }

    /// Mirror one gateway `event` params object as a raw JSON-RPC event frame. Never blocks;
    /// a full queue drops the frame.
    pub fn publish_event(&self, params: &Value) {
        let Some(tx) = self.tx.as_ref() else {
            return;
        };
        let frame = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": params,
        });
        let _ = tx.try_send(frame);
    }

    pub fn is_enabled(&self) -> bool {
        self.tx.is_some()
    }
}

impl Default for SidecarPublisher {
    fn default() -> Self {
        Self::disabled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use std::time::Duration;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn mirrors_event_frame_to_sidecar_websocket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.next().await.unwrap().unwrap()
        });
        let publisher = SidecarPublisher::connect(format!("ws://{address}/api/pub?channel=test"));
        assert!(publisher.is_enabled());
        publisher.publish_event(&json!({"type": "tool.start", "payload": {"tool_id": "t1"}}));
        let message = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("timed out waiting for sidecar frame")
            .unwrap();
        let Message::Text(text) = message else {
            panic!("expected text event frame, got {message:?}");
        };
        let frame: Value = serde_json::from_str(text.as_str()).unwrap();
        assert_eq!(frame["jsonrpc"], "2.0");
        assert_eq!(frame["method"], "event");
        assert_eq!(frame["params"]["type"], "tool.start");
        assert_eq!(frame["params"]["payload"]["tool_id"], "t1");
    }

    #[test]
    fn disabled_publisher_ignores_events() {
        let publisher = SidecarPublisher::disabled();
        assert!(!publisher.is_enabled());
        publisher.publish_event(&json!({"type": "message.delta"}));
    }
}
