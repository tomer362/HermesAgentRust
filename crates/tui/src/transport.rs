//! Bounded JSON-RPC frame transports used by the terminal client.
//!
//! Both transports carry the same newline-delimited JSON-RPC wire as
//! `hermes-rpc`'s server transports: one JSON value per stdio line or per
//! WebSocket text message. Frames are capped at [`MAX_FRAME_BYTES`] (the same
//! 16 MiB bound as the gateway server).

use std::fmt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// Upper bound on one inbound or outbound JSON frame.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// The peer closed the connection cleanly at a frame boundary.
    Closed,
    /// The peer sent a frame that was not valid JSON.
    Protocol(String),
    /// The underlying pipe/socket failed or exceeded the frame bound.
    Io(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(formatter, "connection closed"),
            Self::Protocol(message) => write!(formatter, "protocol error: {message}"),
            Self::Io(message) => write!(formatter, "transport error: {message}"),
        }
    }
}

impl std::error::Error for TransportError {}

/// Frame-oriented client transport. Implementations are owned by the
/// background client task and never shared.
#[async_trait]
pub trait FrameIo: Send {
    async fn send_frame(&mut self, frame: Value) -> Result<(), TransportError>;

    /// Receive the next frame. `Ok(None)` and [`TransportError::Closed`] both
    /// mean EOF; [`TransportError::Protocol`] is recoverable at the client loop
    /// (the malformed line is skipped), while [`TransportError::Io`] ends the
    /// connection.
    async fn recv_frame(&mut self) -> Result<Option<Value>, TransportError>;

    async fn close(&mut self) -> Result<(), TransportError> {
        Ok(())
    }
}

pub type BoxedFrameIo = Box<dyn FrameIo>;

/// Newline-delimited JSON over any async reader/writer pair.
pub struct StdioFrameIo<R, W> {
    reader: BufReader<R>,
    writer: W,
}

impl<R, W> StdioFrameIo<R, W>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader: BufReader::new(reader),
            writer,
        }
    }
}

#[async_trait]
impl<R, W> FrameIo for StdioFrameIo<R, W>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send,
{
    async fn send_frame(&mut self, frame: Value) -> Result<(), TransportError> {
        let mut line = serde_json::to_string(&frame)
            .map_err(|error| TransportError::Protocol(error.to_string()))?;
        if line.len() > MAX_FRAME_BYTES {
            return Err(TransportError::Io(
                "outbound frame exceeds maximum size".to_owned(),
            ));
        }
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .map_err(|error| TransportError::Io(error.to_string()))?;
        self.writer
            .flush()
            .await
            .map_err(|error| TransportError::Io(error.to_string()))
    }

    async fn recv_frame(&mut self) -> Result<Option<Value>, TransportError> {
        let line = match read_bounded_line(&mut self.reader, MAX_FRAME_BYTES).await {
            Ok(Some(line)) => line,
            Ok(None) => return Ok(None),
            Err(error) => return Err(TransportError::Io(error.to_string())),
        };
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text.is_empty() {
            return Err(TransportError::Protocol("empty frame".to_owned()));
        }
        serde_json::from_str(text)
            .map(Some)
            .map_err(|error| TransportError::Protocol(error.to_string()))
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        let _ = self.writer.shutdown().await;
        Ok(())
    }
}

async fn read_bounded_line<R>(reader: &mut R, max_bytes: usize) -> std::io::Result<Option<Vec<u8>>>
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
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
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
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "frame exceeds maximum size",
            ));
        }
        out.extend_from_slice(buf);
        reader.consume(length);
    }
}

/// A child process speaking newline-delimited JSON-RPC on its stdin/stdout.
/// Stderr is inherited so gateway diagnostics stay visible outside the
/// alternate screen (or on the parent's captured log).
pub struct ChildStdioIo {
    inner: StdioFrameIo<ChildStdout, ChildStdin>,
    child: Child,
}

impl ChildStdioIo {
    pub fn spawn(program: &str, args: &[String]) -> anyhow::Result<Self> {
        Self::spawn_in(program, args, None)
    }

    pub fn spawn_in(program: &str, args: &[String], cwd: Option<PathBuf>) -> anyhow::Result<Self> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let mut child = command
            .spawn()
            .map_err(|error| anyhow::anyhow!("spawn {program}: {error}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("child stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("child stdout unavailable"))?;
        Ok(Self {
            inner: StdioFrameIo::new(stdout, stdin),
            child,
        })
    }

    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }
}

#[async_trait]
impl FrameIo for ChildStdioIo {
    async fn send_frame(&mut self, frame: Value) -> Result<(), TransportError> {
        self.inner.send_frame(frame).await
    }

    async fn recv_frame(&mut self) -> Result<Option<Value>, TransportError> {
        self.inner.recv_frame().await
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        let _ = self.inner.close().await;
        let _ = self.child.kill().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        Ok(())
    }
}

/// WebSocket transport carrying one JSON-RPC frame per text message.
pub struct WebSocketFrameIo<S> {
    stream: WebSocketStream<S>,
}

impl WebSocketFrameIo<MaybeTlsStream<TcpStream>> {
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        let mut config = WebSocketConfig::default();
        config.max_message_size = Some(MAX_FRAME_BYTES);
        config.max_frame_size = Some(MAX_FRAME_BYTES);
        let (stream, _response) =
            tokio_tungstenite::connect_async_with_config(url, Some(config), false)
                .await
                .map_err(|error| anyhow::anyhow!("websocket connect {url}: {error}"))?;
        Ok(Self { stream })
    }
}

/// Connect to a WebSocket gateway endpoint and return it as a boxed transport.
pub async fn connect_websocket(url: &str) -> anyhow::Result<BoxedFrameIo> {
    Ok(Box::new(WebSocketFrameIo::connect(url).await?))
}

#[async_trait]
impl<S> FrameIo for WebSocketFrameIo<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    async fn send_frame(&mut self, frame: Value) -> Result<(), TransportError> {
        let text = serde_json::to_string(&frame)
            .map_err(|error| TransportError::Protocol(error.to_string()))?;
        if text.len() > MAX_FRAME_BYTES {
            return Err(TransportError::Io(
                "outbound frame exceeds maximum size".to_owned(),
            ));
        }
        self.stream
            .send(Message::Text(text.into()))
            .await
            .map_err(|error| TransportError::Io(error.to_string()))
    }

    async fn recv_frame(&mut self) -> Result<Option<Value>, TransportError> {
        loop {
            let Some(message) = self.stream.next().await else {
                return Ok(None);
            };
            let message = message.map_err(|error| TransportError::Io(error.to_string()))?;
            match message {
                Message::Text(text) => {
                    let text = text.as_str().trim();
                    if text.is_empty() {
                        return Err(TransportError::Protocol("empty frame".to_owned()));
                    }
                    return serde_json::from_str(text)
                        .map(Some)
                        .map_err(|error| TransportError::Protocol(error.to_string()));
                }
                Message::Binary(bytes) => {
                    return serde_json::from_slice(&bytes)
                        .map(Some)
                        .map_err(|error| TransportError::Protocol(error.to_string()));
                }
                Message::Ping(payload) => {
                    let _ = self.stream.send(Message::Pong(payload)).await;
                }
                Message::Pong(_) | Message::Frame(_) => {}
                Message::Close(_) => return Ok(None),
            }
        }
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        let _ = self.stream.close(None).await;
        Ok(())
    }
}
