//! Bundled blocking WebSocket transport for streaming speech providers.
//!
//! `tokio-tungstenite` owns one connection on a dedicated worker thread running a
//! current-thread Tokio runtime, while callers get a synchronous send/receive facade with
//! bounded inbound/outbound queues, handshake/close timeouts and explicit terminal error
//! propagation. Provider wire modules (`speech_tts_streaming`, `speech_streaming`) adapt this
//! transport to their injectable seams; the worker never blocks the caller's async runtime.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::mpsc;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Notify, mpsc as tokio_mpsc};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
pub const DEFAULT_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum queued inbound frames before the worker stops reading the socket (backpressure).
pub const MAX_QUEUED_FRAMES: usize = 64;
const OUTBOUND_QUEUE: usize = 64;

/// Timeouts and size ceilings for one bundled WebSocket connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockingWebSocketConfig {
    pub connect_timeout: Duration,
    pub close_timeout: Duration,
    pub max_message_bytes: usize,
}

impl Default for BlockingWebSocketConfig {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            close_timeout: DEFAULT_CLOSE_TIMEOUT,
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
        }
    }
}

/// One received WebSocket data frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebSocketFrame {
    Text(String),
    Binary(Vec<u8>),
}

/// Non-blocking/timeout-bounded receive outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebSocketRecv {
    Frame(WebSocketFrame),
    Empty,
    Closed,
    Error(String),
}

enum Outbound {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

struct InboundState {
    frames: VecDeque<WebSocketFrame>,
    closed: bool,
    error: Option<String>,
}

struct InboundQueue {
    state: Mutex<InboundState>,
    ready: Condvar,
    space: Notify,
}

impl InboundQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(InboundState {
                frames: VecDeque::new(),
                closed: false,
                error: None,
            }),
            ready: Condvar::new(),
            space: Notify::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, InboundState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn is_full(&self) -> bool {
        self.lock().frames.len() >= MAX_QUEUED_FRAMES
    }

    fn push_frame(&self, frame: WebSocketFrame) {
        let mut state = self.lock();
        state.frames.push_back(frame);
        drop(state);
        self.ready.notify_one();
    }

    fn mark_closed(&self, error: Option<String>) {
        let mut state = self.lock();
        state.closed = true;
        if error.is_some() {
            state.error = error;
        }
        drop(state);
        self.ready.notify_all();
    }

    fn recv_timeout(&self, timeout: Duration) -> WebSocketRecv {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if let Some(frame) = state.frames.pop_front() {
                drop(state);
                self.space.notify_one();
                return WebSocketRecv::Frame(frame);
            }
            if state.closed {
                return match state.error.take() {
                    Some(error) => WebSocketRecv::Error(error),
                    None => WebSocketRecv::Closed,
                };
            }
            let now = Instant::now();
            if timeout.is_zero() || now >= deadline {
                return WebSocketRecv::Empty;
            }
            let wait = deadline.saturating_duration_since(now);
            let (guard, result) = self
                .ready
                .wait_timeout(state, wait)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = guard;
            if result.timed_out() && state.frames.is_empty() && !state.closed {
                return WebSocketRecv::Empty;
            }
        }
    }
}

/// Synchronous handle for one bundled WebSocket connection. Dropping it asks the worker to
/// close the socket and shut down.
pub struct BlockingWebSocket {
    outbound: tokio_mpsc::Sender<Outbound>,
    inbound: Arc<InboundQueue>,
}

impl std::fmt::Debug for BlockingWebSocket {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BlockingWebSocket")
            .finish_non_exhaustive()
    }
}

impl Drop for BlockingWebSocket {
    fn drop(&mut self) {
        let _ = self.outbound.try_send(Outbound::Close);
    }
}

fn build_request(
    url: &str,
    headers: &BTreeMap<String, String>,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, String> {
    let mut request = url
        .into_client_request()
        .map_err(|error| format!("invalid websocket URL: {error}"))?;
    if !matches!(request.uri().scheme_str(), Some("ws" | "wss")) {
        return Err("invalid websocket URL: unsupported scheme".to_owned());
    }
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| format!("invalid websocket header name: {error}"))?;
        let header_value = HeaderValue::from_str(value)
            .map_err(|error| format!("invalid websocket header value: {error}"))?;
        request.headers_mut().insert(header_name, header_value);
    }
    Ok(request)
}

async fn run_socket(
    socket: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    mut outbound_rx: tokio_mpsc::Receiver<Outbound>,
    queue: Arc<InboundQueue>,
    close_timeout: Duration,
) {
    let (mut sink, mut stream) = socket.split();
    let mut error: Option<String> = None;
    loop {
        if queue.is_full() {
            tokio::select! {
                outbound = outbound_rx.recv() => {
                    match outbound {
                        Some(Outbound::Text(text)) => {
                            if let Err(failure) = sink.send(Message::Text(text.into())).await {
                                error = Some(failure.to_string());
                                break;
                            }
                        }
                        Some(Outbound::Binary(bytes)) => {
                            if let Err(failure) = sink.send(Message::Binary(bytes.into())).await {
                                error = Some(failure.to_string());
                                break;
                            }
                        }
                        Some(Outbound::Close) | None => {
                            let _ = tokio::time::timeout(close_timeout, sink.close()).await;
                            break;
                        }
                    }
                }
                _ = queue.space.notified() => {}
            }
            continue;
        }
        tokio::select! {
            outbound = outbound_rx.recv() => {
                match outbound {
                    Some(Outbound::Text(text)) => {
                        if let Err(failure) = sink.send(Message::Text(text.into())).await {
                            error = Some(failure.to_string());
                            break;
                        }
                    }
                    Some(Outbound::Binary(bytes)) => {
                        if let Err(failure) = sink.send(Message::Binary(bytes.into())).await {
                            error = Some(failure.to_string());
                            break;
                        }
                    }
                    Some(Outbound::Close) | None => {
                        let _ = tokio::time::timeout(close_timeout, sink.close()).await;
                        break;
                    }
                }
            }
            message = stream.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        queue.push_frame(WebSocketFrame::Text(text.as_str().to_owned()));
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        queue.push_frame(WebSocketFrame::Binary(bytes.to_vec()));
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if let Err(failure) = sink.send(Message::Pong(payload)).await {
                            error = Some(failure.to_string());
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(failure)) => {
                        error = Some(failure.to_string());
                        break;
                    }
                }
            }
        }
    }
    queue.mark_closed(error);
}

impl BlockingWebSocket {
    /// Open one WebSocket connection with an optional per-request header map. Blocks until the
    /// handshake succeeds, fails, or exceeds `config.connect_timeout`.
    pub fn connect(
        url: &str,
        headers: &BTreeMap<String, String>,
        config: BlockingWebSocketConfig,
    ) -> Result<Self, String> {
        let request = build_request(url, headers)?;
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let (outbound_tx, outbound_rx) = tokio_mpsc::channel::<Outbound>(OUTBOUND_QUEUE);
        let queue = Arc::new(InboundQueue::new());
        let worker_queue = Arc::clone(&queue);
        let connect_timeout = config.connect_timeout;
        let close_timeout = config.close_timeout;
        let max_message = config.max_message_bytes.max(1);
        let thread = std::thread::Builder::new()
            .name("hermes-streaming-ws".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(failure) => {
                        let message = format!("websocket runtime failed: {failure}");
                        let _ = ready_tx.send(Err(message.clone()));
                        worker_queue.mark_closed(Some(message));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let protocol_config =
                        tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
                            .max_message_size(Some(max_message))
                            .max_frame_size(Some(max_message));
                    let connected = tokio::time::timeout(
                        connect_timeout,
                        tokio_tungstenite::connect_async_with_config(
                            request,
                            Some(protocol_config),
                            false,
                        ),
                    )
                    .await;
                    let stream = match connected {
                        Ok(Ok((stream, _response))) => {
                            let _ = ready_tx.send(Ok(()));
                            stream
                        }
                        Ok(Err(failure)) => {
                            let message = format!("websocket connect failed: {failure}");
                            let _ = ready_tx.send(Err(message.clone()));
                            worker_queue.mark_closed(Some(message));
                            return;
                        }
                        Err(_) => {
                            let message = "websocket connect timed out".to_owned();
                            let _ = ready_tx.send(Err(message.clone()));
                            worker_queue.mark_closed(Some(message));
                            return;
                        }
                    };
                    run_socket(stream, outbound_rx, worker_queue, close_timeout).await;
                });
            })
            .map_err(|failure| format!("failed to start websocket worker: {failure}"))?;
        let ready = ready_rx
            .recv_timeout(connect_timeout.saturating_add(Duration::from_secs(1)))
            .map_err(|_| "websocket connect timed out".to_owned())?;
        match ready {
            Ok(()) => {
                drop(thread);
                Ok(Self {
                    outbound: outbound_tx,
                    inbound: queue,
                })
            }
            Err(message) => {
                let _ = thread.join();
                Err(message)
            }
        }
    }

    pub fn send_text(&self, message: &str) -> Result<(), String> {
        self.send(Outbound::Text(message.to_owned()))
    }

    pub fn send_binary(&self, bytes: &[u8]) -> Result<(), String> {
        self.send(Outbound::Binary(bytes.to_vec()))
    }

    fn send(&self, outbound: Outbound) -> Result<(), String> {
        self.outbound
            .try_send(outbound)
            .map_err(|failure| match failure {
                tokio::sync::mpsc::error::TrySendError::Full(_) => {
                    "streaming websocket outbound queue is full".to_owned()
                }
                tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                    "streaming websocket is closed".to_owned()
                }
            })
    }

    /// Wait up to `timeout` for the next frame. A zero timeout polls without blocking.
    pub fn recv_timeout(&self, timeout: Duration) -> WebSocketRecv {
        self.inbound.recv_timeout(timeout)
    }

    /// Non-blocking poll for the next already-delivered frame/terminal state.
    pub fn poll(&self) -> WebSocketRecv {
        self.inbound.recv_timeout(Duration::ZERO)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    type CapturedRequest = Arc<Mutex<Option<(String, BTreeMap<String, String>)>>>;

    /// Deterministic loopback WebSocket server on its own thread so the synchronous client can
    /// block while the server accepts/frames independently of the test runtime.
    fn spawn_server<F>(handler: F) -> (String, std::thread::JoinHandle<()>, CapturedRequest)
    where
        F: FnOnce(
                tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            + Send
            + 'static,
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let captured: CapturedRequest = Arc::new(Mutex::new(None));
        let captured_for_server = Arc::clone(&captured);
        let handle = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                let (stream, _) = listener.accept().await.unwrap();
                let slot = Arc::clone(&captured_for_server);
                let callback = move |request: &Request,
                                     response: Response|
                      -> Result<Response, ErrorResponse> {
                    let mut headers = BTreeMap::new();
                    for (name, value) in request.headers() {
                        if let Ok(text) = value.to_str() {
                            headers.insert(name.as_str().to_ascii_lowercase(), text.to_owned());
                        }
                    }
                    *slot.lock().unwrap() = Some((request.uri().to_string(), headers));
                    Ok(response)
                };
                let ws = tokio_tungstenite::accept_hdr_async(stream, callback)
                    .await
                    .unwrap();
                handler(ws).await;
            });
        });
        (format!("ws://{address}/tts"), handle, captured)
    }

    fn headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn blocking_client_connects_sends_receives_and_propagates_close() {
        let (url, server, captured) = spawn_server(|ws| {
            Box::pin(async move {
                let (mut sink, mut stream) = ws.split();
                let first = stream.next().await.unwrap().unwrap();
                let second = stream.next().await.unwrap().unwrap();
                assert_eq!(first.to_text().unwrap(), "hello");
                assert_eq!(second.to_text().unwrap(), "{\"type\":\"text.done\"}");
                sink.send(Message::Text(
                    json!({"type": "audio.delta", "delta": "AA=="})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                sink.send(Message::Binary(vec![1, 2, 3].into()))
                    .await
                    .unwrap();
                let _ = sink.close().await;
            })
        });
        let socket = BlockingWebSocket::connect(
            &url,
            &headers(&[("Authorization", "Bearer token"), ("X-Test", "1")]),
            BlockingWebSocketConfig::default(),
        )
        .unwrap();
        socket.send_text("hello").unwrap();
        socket
            .send_text(&json!({"type": "text.done"}).to_string())
            .unwrap();
        let mut frames = Vec::new();
        loop {
            match socket.recv_timeout(Duration::from_secs(5)) {
                WebSocketRecv::Frame(frame) => frames.push(frame),
                WebSocketRecv::Closed => break,
                WebSocketRecv::Error(error) => panic!("unexpected error: {error}"),
                WebSocketRecv::Empty => panic!("server stalled"),
            }
        }
        assert_eq!(
            frames,
            vec![
                WebSocketFrame::Text(json!({"type": "audio.delta", "delta": "AA=="}).to_string()),
                WebSocketFrame::Binary(vec![1, 2, 3]),
            ]
        );
        server.join().unwrap();
        let (uri, seen) = captured.lock().unwrap().clone().unwrap();
        assert!(uri.starts_with("/tts"), "{uri}");
        assert_eq!(seen["authorization"], "Bearer token");
        assert_eq!(seen["x-test"], "1");
    }

    #[test]
    fn connect_failure_header_validation_and_poll_outcomes() {
        let error = BlockingWebSocket::connect(
            "not-a-url",
            &BTreeMap::new(),
            BlockingWebSocketConfig::default(),
        )
        .unwrap_err();
        assert!(error.contains("invalid websocket URL"), "{error}");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                drop(stream);
            }
        });
        let error = BlockingWebSocket::connect(
            &format!("ws://{address}/down"),
            &BTreeMap::new(),
            BlockingWebSocketConfig::default(),
        )
        .unwrap_err();
        assert!(error.contains("websocket connect failed"), "{error}");
        server.join().unwrap();

        // A quiet server yields Empty on a zero-timeout poll, then Closed after the client drops.
        let (url, server, _) = spawn_server(|ws| {
            Box::pin(async move {
                let (_sink, mut stream) = ws.split();
                while let Some(message) = stream.next().await {
                    if matches!(message, Ok(Message::Close(_)) | Err(_)) {
                        break;
                    }
                }
            })
        });
        let socket =
            BlockingWebSocket::connect(&url, &BTreeMap::new(), BlockingWebSocketConfig::default())
                .unwrap();
        assert_eq!(socket.poll(), WebSocketRecv::Empty);
        assert!(socket.send_text("queued").is_ok());
        drop(socket);
        server.join().unwrap();
    }
}
