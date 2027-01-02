//! POSIX pseudo-terminal support for the local backend (upstream
//! `terminal_backends/process_registry.py::_spawn_local_pty` and
//! `terminal_backends/pty_query_responder.py`).
//!
//! A PTY session is a session leader with the slave as its controlling terminal (`portable-pty`),
//! spawned at upstream's 30x120 dimensions. The master reader is drained on a blocking thread and
//! fed to async callers through a channel; writes, EOF and resize share the master through a
//! [`PtyControl`] handle.

use std::io::{self, Read, Write};
use std::pin::Pin;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

use downcast_rs::Downcast;
use portable_pty::{Child, CommandBuilder, MasterPty, PtyPair, PtySize, native_pty_system};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::mpsc;

use crate::backend::{CommandSpec, PtyControl, Signal, Spawned};

/// Default PTY dimensions, matching upstream's `dimensions=(30, 120)`.
pub const PTY_ROWS: u16 = 30;
pub const PTY_COLS: u16 = 120;

const _ESC: u8 = 0x1b;
const MAX_MODE_DIGITS: usize = 10;
const MAX_QUERY_BYTES: usize = MAX_MODE_DIGITS + 5;

/// Incremental scanner for terminal queries in a PTY output stream (upstream
/// `PtyQueryResponder`): answers the bounded set a real terminal would answer, strips those
/// queries from captured output and passes everything else through unchanged.
pub struct PtyQueryResponder {
    rows: Arc<AtomicU16>,
    cols: Arc<AtomicU16>,
    pending: Vec<u8>,
}

impl PtyQueryResponder {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self::with_dimensions(
            Arc::new(AtomicU16::new(rows)),
            Arc::new(AtomicU16::new(cols)),
        )
    }

    pub fn with_dimensions(rows: Arc<AtomicU16>, cols: Arc<AtomicU16>) -> Self {
        Self {
            rows,
            cols,
            pending: Vec::new(),
        }
    }

    /// Scan `data`; return `(output_bytes, response_bytes)`.
    pub fn process(&mut self, data: &[u8]) -> (Vec<u8>, Vec<u8>) {
        if self.pending.is_empty() && !data.contains(&_ESC) {
            return (data.to_vec(), Vec::new());
        }
        let mut output = Vec::new();
        let mut responses = Vec::new();
        for &byte in data {
            if self.pending.is_empty() && byte != _ESC {
                output.push(byte);
                continue;
            }
            if byte == _ESC {
                output.append(&mut self.pending);
            }
            self.pending.push(byte);
            if self.pending.len() == 1
                || self.pending.as_slice() == b"\x1b["
                || (self.pending.len() >= 2
                    && self.pending[1] == b'['
                    && !(0x40..=0x7e).contains(&byte)
                    && self.pending.len() < MAX_QUERY_BYTES)
            {
                continue;
            }
            let seq = std::mem::take(&mut self.pending);
            if seq == b"\x1b[5n" {
                responses.extend_from_slice(b"\x1b[0n");
            } else if seq == b"\x1b[18t" {
                let rows = self.rows.load(Ordering::Relaxed);
                let cols = self.cols.load(Ordering::Relaxed);
                responses.extend_from_slice(format!("\x1b[8;{rows};{cols}t").as_bytes());
            } else if seq == b"\x1b[6n" {
                responses.extend_from_slice(b"\x1b[1;1R");
            } else if seq.starts_with(b"\x1b[?") && seq.ends_with(b"$p") && seq.len() >= 5 {
                let mode = &seq[3..seq.len() - 2];
                if !mode.is_empty()
                    && mode.len() <= MAX_MODE_DIGITS
                    && mode.iter().all(u8::is_ascii_digit)
                {
                    responses.extend_from_slice(b"\x1b[?");
                    responses.extend_from_slice(mode);
                    responses.extend_from_slice(b";0$y");
                } else {
                    output.extend_from_slice(&seq);
                }
            } else {
                output.extend_from_slice(&seq);
            }
        }
        (output, responses)
    }

    /// Return any incomplete trailing sequence held back by the scanner.
    pub fn flush(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
}

/// The master-side handle: shared stdin writer, EOF and window-size updates.
struct PtyHandle {
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    rows: Arc<AtomicU16>,
    cols: Arc<AtomicU16>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl PtyControl for PtyHandle {
    fn write(&self, data: &[u8]) -> io::Result<()> {
        let mut writer = lock(&self.writer);
        writer.write_all(data)?;
        writer.flush()
    }

    fn send_eof(&self) -> io::Result<()> {
        // ptyprocess sends its EOF character (VEOF, Ctrl-D) on the master without closing it.
        self.write(&[0x04])
    }

    fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
        let rows = rows.max(1);
        let cols = cols.max(1);
        let master = lock(&self.master);
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| io::Error::other(error.to_string()))?;
        self.rows.store(rows, Ordering::Relaxed);
        self.cols.store(cols, Ordering::Relaxed);
        Ok(())
    }
}

/// Async reader fed by the blocking PTY reader thread.
struct ChannelReader {
    receiver: mpsc::Receiver<Vec<u8>>,
    pending: Vec<u8>,
    offset: usize,
}

impl AsyncRead for ChannelReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if self.offset < self.pending.len() {
                let available = &self.pending[self.offset..];
                let count = available.len().min(buf.remaining());
                buf.put_slice(&available[..count]);
                self.offset += count;
                if self.offset >= self.pending.len() {
                    self.pending.clear();
                    self.offset = 0;
                }
                return Poll::Ready(Ok(()));
            }
            match self.receiver.poll_recv(cx) {
                Poll::Ready(Some(chunk)) => {
                    self.pending = chunk;
                    self.offset = 0;
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

fn shell() -> &'static str {
    if std::path::Path::new("/bin/bash").exists() {
        "/bin/bash"
    } else {
        "/bin/sh"
    }
}

fn exit_code(status: std::process::ExitStatus) -> i64 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .map(i64::from)
        .or_else(|| status.signal().map(|signal| -i64::from(signal)))
        .unwrap_or(-1)
}

fn wait_child(mut child: Box<dyn Child + Send + Sync>) -> i64 {
    if let Some(process) = child.as_any_mut().downcast_mut::<std::process::Child>() {
        return match process.wait() {
            Ok(status) => exit_code(status),
            Err(_) => -1,
        };
    }
    match child.wait() {
        Ok(status) => {
            let code = i64::from(status.exit_code());
            let signal = status.signal().map(|name| match name {
                "Terminated" => -15,
                "Interrupt" => -2,
                "Killed" => -9,
                "Hangup" => -1,
                "Quit" => -3,
                "Segmentation fault" => -11,
                _ => code,
            });
            signal.unwrap_or(code)
        }
        Err(_) => -1,
    }
}

/// Spawn `spec` on a fresh PTY. Errors happen before a child is started, so the caller can fall
/// back to pipe mode without risking duplicate execution.
pub fn spawn(spec: &CommandSpec) -> io::Result<Spawned> {
    let pty_system = native_pty_system();
    let PtyPair { slave, master } = pty_system
        .openpty(PtySize {
            rows: PTY_ROWS,
            cols: PTY_COLS,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|error| io::Error::other(format!("PTY open failed: {error:#}")))?;
    let reader = master
        .try_clone_reader()
        .map_err(|error| io::Error::other(format!("PTY reader failed: {error:#}")))?;
    let writer = master
        .take_writer()
        .map_err(|error| io::Error::other(format!("PTY writer failed: {error:#}")))?;
    let rows = Arc::new(AtomicU16::new(PTY_ROWS));
    let cols = Arc::new(AtomicU16::new(PTY_COLS));

    let mut builder = CommandBuilder::new(shell());
    builder.arg("-c");
    builder.arg(&spec.command);
    builder.cwd(&spec.cwd);
    for (key, value) in &spec.env {
        builder.env(key, value);
    }
    for key in &spec.env_remove {
        builder.env_remove(key);
    }
    // A PTY is a real terminal, so pager-happy tools would hang waiting for `q`.
    if builder.get_env("GIT_PAGER").is_none() {
        builder.env("GIT_PAGER", "cat");
    }
    if builder.get_env("PAGER").is_none() {
        builder.env("PAGER", "cat");
    }
    let mut child = slave
        .spawn_command(builder)
        .map_err(|error| io::Error::other(format!("PTY spawn failed: {error:#}")))?;
    drop(slave);

    let pid = child.process_id().unwrap_or(0);
    let control = Arc::new(PtyHandle {
        master: Mutex::new(master),
        writer: Mutex::new(writer),
        rows: Arc::clone(&rows),
        cols: Arc::clone(&cols),
    });
    let (sender, receiver) = mpsc::channel::<Vec<u8>>(128);
    let reader_control: Arc<dyn PtyControl> = Arc::clone(&control) as Arc<dyn PtyControl>;
    let reader_thread = std::thread::Builder::new()
        .name("hermes-pty-reader".into())
        .spawn(move || {
            let mut reader = reader;
            let mut responder = PtyQueryResponder::with_dimensions(rows, cols);
            let mut buffer = [0u8; 4096];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        let (output, replies) = responder.process(&buffer[..count]);
                        if !replies.is_empty() {
                            let _ = reader_control.write(&replies);
                        }
                        if !output.is_empty() && sender.blocking_send(output).is_err() {
                            break;
                        }
                    }
                }
            }
            let tail = responder.flush();
            if !tail.is_empty() {
                let _ = sender.blocking_send(tail);
            }
        });
    let reader_thread = match reader_thread {
        Ok(thread) => thread,
        Err(error) => {
            crate::local::signal_group(pid, Signal::Kill);
            let _ = child.wait();
            return Err(io::Error::other(format!(
                "PTY reader thread failed: {error}"
            )));
        }
    };
    let (exit_sender, exit_receiver) = tokio::sync::oneshot::channel();
    let waiter = std::thread::Builder::new()
        .name("hermes-pty-wait".into())
        .spawn(move || {
            let code = wait_child(child);
            let _ = exit_sender.send(code);
        });
    if let Err(error) = waiter {
        crate::local::signal_group(pid, Signal::Kill);
        let _ = reader_thread.join();
        return Err(io::Error::other(format!("PTY wait thread failed: {error}")));
    }

    Ok(Spawned {
        pid,
        stdout: Some(Box::new(ChannelReader {
            receiver,
            pending: Vec::new(),
            offset: 0,
        })),
        stderr: None,
        control: Some(control),
        pty: true,
        pty_fallback: None,
        exit: Box::pin(async move {
            match exit_receiver.await {
                Ok(code) => Ok(code),
                Err(_) => Ok(-1),
            }
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_output_passes_through() {
        let mut r = PtyQueryResponder::new(24, 80);
        let (out, resp) = r.process(b"hello world\n");
        assert_eq!(out, b"hello world\n");
        assert!(resp.is_empty());
    }

    #[test]
    fn answers_and_strips_handled_queries() {
        let mut r = PtyQueryResponder::new(30, 120);
        let (out1, resp1) = r.process(b"before\x1b[");
        let (out2, resp2) = r.process(b"5n\x1b[18t\x1b[6n\x1b[?1049$p\x1b[31mafter");
        let mut responses = resp1;
        responses.extend_from_slice(&resp2);
        assert_eq!(responses, b"\x1b[0n\x1b[8;30;120t\x1b[1;1R\x1b[?1049;0$y");
        let mut output = out1;
        output.extend_from_slice(&out2);
        output.extend_from_slice(&r.flush());
        assert_eq!(output, b"before\x1b[31mafter");
    }

    #[test]
    fn split_query_is_answered_after_flush_tail() {
        let mut r = PtyQueryResponder::new(24, 80);
        assert_eq!(r.process(b"\x1b").0, b"");
        assert_eq!(r.process(b"[6").0, b"");
        let (out, resp) = r.process(b"n");
        assert!(out.is_empty());
        assert_eq!(resp, b"\x1b[1;1R");
        assert!(r.flush().is_empty());
        let (out, resp) = r.process(b"text\x1b[1");
        assert_eq!(out, b"text");
        assert!(resp.is_empty());
        assert_eq!(r.flush(), b"\x1b[1");
    }

    #[test]
    fn oversized_and_unhandled_queries_pass_through() {
        let mut r = PtyQueryResponder::new(24, 80);
        let seq = b"\x1b[?12345678901$p";
        let (out, resp) = r.process(seq);
        assert!(resp.is_empty());
        let mut output = out;
        output.extend_from_slice(&r.flush());
        assert_eq!(output, seq);
        let (out, resp) = r.process(b"\x1bMreverse");
        assert_eq!(out, b"\x1bMreverse");
        assert!(resp.is_empty());
    }
}
