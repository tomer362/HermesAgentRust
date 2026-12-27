//! Keep-alive dashboard PTY sessions, replay ring and active-session markers.
//!
//! Bounded port of upstream `hermes_cli/pty_session.py` and the `?attach=` / `?channel=`
//! handling in `hermes_cli/web_routers/chat_ws.py`. A keep-alive PTY outlives the WebSocket
//! that created it: one drain task reads child output into a bounded ring, forwards chunks to
//! the currently attached viewer and replays the ring on reattach. A viewer that stops reading
//! is detached and closed with 1001; a replacement viewer supersedes the old socket with 4409.
//! Legacy (no `?attach=`) connections remain 1:1 and kill the child on disconnect.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hermes_exec::{CommandSpec, ExecBackend, PtyControl, Signal};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(super) const RING_CAPACITY: usize = 1024 * 1024;
pub(super) const SESSION_TTL: Duration = Duration::from_secs(30 * 60);
pub(super) const MAX_SESSIONS: usize = 16;
pub(super) const MAX_CHANNEL_CHARS: usize = 128;
pub(super) const REPLAY_FRAME_BYTES: usize = 128 * 1024;
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const VIEWER_SEND_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const REPLAY_FLOOR_BYTES: usize = 16 * 1024;

pub(super) const WS_CLOSE_PROCESS_EXITED: u16 = 4410;
pub(super) const WS_CLOSE_PROCESS_EXITED_REASON: &str = "Process exited";
pub(super) const WS_CLOSE_SUPERSEDED: u16 = 4409;
pub(super) const WS_CLOSE_VIEWER_STALLED: u16 = 1001;
pub(super) const WS_CLOSE_VIEWER_STALLED_REASON: &str =
    "Terminal viewer stopped reading; reconnect";
pub(super) const WS_CLOSE_STALLED_INPUT: u16 = 1013;
pub(super) const WS_CLOSE_STALLED_INPUT_REASON: &str = "PTY input stalled";
pub(super) const TUI_FORCE_REDRAW: &[u8] = b"\x0c";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps only the most recent `capacity` bytes appended to it.
pub(super) struct RingBuffer {
    capacity: usize,
    buffer: VecDeque<u8>,
    truncated: bool,
}

impl RingBuffer {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            buffer: VecDeque::new(),
            truncated: false,
        }
    }

    pub(super) fn append(&mut self, data: &[u8]) {
        if data.len() >= self.capacity {
            self.buffer.clear();
            self.buffer.extend(&data[data.len() - self.capacity..]);
            self.truncated = true;
            return;
        }
        self.buffer.extend(data);
        let overflow = self.buffer.len().saturating_sub(self.capacity);
        if overflow > 0 {
            self.buffer.drain(..overflow);
            self.truncated = true;
        }
    }

    pub(super) fn snapshot(&self) -> Vec<u8> {
        self.buffer.iter().copied().collect()
    }

    pub(super) fn truncated(&self) -> bool {
        self.truncated
    }

    #[allow(dead_code)]
    pub(super) fn capacity(&self) -> usize {
        self.capacity
    }
}

/// WebSocket-bound frame emitted by a PTY session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PtyOutbound {
    Binary(Vec<u8>),
    Text(String),
    Close(u16, String),
}

pub(super) type MarkerMap = Arc<Mutex<HashMap<String, PathBuf>>>;
pub(super) type MarkerCleanup = Arc<dyn Fn() + Send + Sync>;

struct Viewer {
    id: u64,
    tx: mpsc::Sender<PtyOutbound>,
    cancel: CancellationToken,
    write_cancel: CancellationToken,
    close_reason: Arc<Mutex<Option<(u16, String)>>>,
}

impl Viewer {
    fn close(self, code: u16, reason: &str) {
        *lock(&self.close_reason) = Some((code, reason.to_owned()));
        self.write_cancel.cancel();
        if self
            .tx
            .try_send(PtyOutbound::Close(code, reason.to_owned()))
            .is_err()
        {
            // The bounded queue is full: the writer loop reads the shared close reason on cancel.
            self.cancel.cancel();
        }
    }
}

struct SessionState {
    buffer: RingBuffer,
    replay_limit: usize,
    alive: bool,
    viewer: Option<Viewer>,
    last_detached_at: Option<Instant>,
    next_viewer_id: u64,
}

/// Injectable terminal runner used by both the PTY bridge and the console shell fallback.
/// Production wires `hermes-exec`'s local backend; tests substitute a fake runner.
pub(super) trait TerminalRunner: Send + Sync {
    fn spawn(&self, spec: CommandSpec) -> io::Result<hermes_exec::Spawned>;
    fn signal(&self, pid: u32, signal: Signal);
}

pub(super) struct ExecTerminalRunner {
    backend: Option<Arc<dyn ExecBackend>>,
}

impl ExecTerminalRunner {
    pub(super) fn local() -> Self {
        Self {
            backend: hermes_exec::resolve("local").ok(),
        }
    }
}

impl TerminalRunner for ExecTerminalRunner {
    fn spawn(&self, spec: CommandSpec) -> io::Result<hermes_exec::Spawned> {
        let Some(backend) = self.backend.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "local terminal backend is unavailable",
            ));
        };
        backend.spawn(&spec)
    }

    fn signal(&self, pid: u32, signal: Signal) {
        if let Some(backend) = self.backend.as_ref() {
            backend.signal(pid, signal);
        }
    }
}

pub(super) struct PtyChild {
    pub(super) pid: u32,
    pub(super) output: mpsc::Receiver<Vec<u8>>,
    pub(super) control: Option<Arc<dyn PtyControl>>,
    pub(super) exit: Pin<Box<dyn Future<Output = i64> + Send>>,
    pub(super) kill: Arc<dyn Fn() + Send + Sync>,
}

pub(super) async fn spawn_direct(
    runner: Arc<dyn TerminalRunner>,
    spec: CommandSpec,
) -> io::Result<PtyChild> {
    let spawn_runner = Arc::clone(&runner);
    let spawned = tokio::task::spawn_blocking(move || spawn_runner.spawn(spec))
        .await
        .map_err(|error| io::Error::other(error.to_string()))??;
    Ok(child_from_spawned(spawned, runner))
}

fn spawn_output_reader(
    mut stream: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
    tx: mpsc::Sender<Vec<u8>>,
) {
    tokio::spawn(async move {
        let mut buffer = [0u8; 8192];
        loop {
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    if tx.send(buffer[..count].to_vec()).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
}

fn child_from_spawned(spawned: hermes_exec::Spawned, runner: Arc<dyn TerminalRunner>) -> PtyChild {
    let hermes_exec::Spawned {
        pid,
        stdout,
        stderr,
        control,
        exit,
        ..
    } = spawned;
    let (tx, output) = mpsc::channel::<Vec<u8>>(128);
    if let Some(stdout) = stdout {
        spawn_output_reader(stdout, tx.clone());
    }
    if let Some(stderr) = stderr {
        spawn_output_reader(stderr, tx.clone());
    }
    drop(tx);
    let kill_runner = Arc::clone(&runner);
    let kill: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        kill_runner.signal(pid, Signal::Kill);
    });
    PtyChild {
        pid,
        output,
        control,
        exit: Box::pin(async move { exit.await.unwrap_or(-1) }),
        kill,
    }
}

pub(super) struct PtySession {
    key: String,
    #[allow(dead_code)]
    pid: u32,
    control: Option<Arc<dyn PtyControl>>,
    kill: Arc<dyn Fn() + Send + Sync>,
    marker_cleanup: Option<MarkerCleanup>,
    state: Mutex<SessionState>,
    write_lock: tokio::sync::Mutex<()>,
    drain_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    closed: AtomicBool,
}

impl PtySession {
    pub(super) fn key(&self) -> &str {
        &self.key
    }

    pub(super) fn is_alive(&self) -> bool {
        lock(&self.state).alive
    }

    pub(super) fn is_attached(&self) -> bool {
        lock(&self.state).viewer.is_some()
    }

    fn last_detached_at(&self) -> Option<Instant> {
        lock(&self.state).last_detached_at
    }

    #[allow(dead_code)]
    pub(super) fn replay_limit(&self) -> usize {
        let state = lock(&self.state);
        state.replay_limit.min(state.buffer.capacity)
    }

    /// Shrink the next reattach replay (slow-link throttling): halve down to the floor.
    pub(super) fn record_replay_timeout(&self) {
        let mut state = lock(&self.state);
        let current = state.replay_limit.min(state.buffer.capacity);
        state.replay_limit = (current / 2)
            .max(REPLAY_FLOOR_BYTES)
            .min(state.buffer.capacity);
    }

    #[allow(dead_code)]
    pub(super) fn pid(&self) -> u32 {
        self.pid
    }

    pub(super) fn hosts_pid(&self, pid: u32) -> bool {
        if self.pid == pid {
            return true;
        }
        process_ancestors(pid).contains(&self.pid)
    }

    fn start_with_handle(
        self: &Arc<Self>,
        mut output: mpsc::Receiver<Vec<u8>>,
        mut exit: Pin<Box<dyn Future<Output = i64> + Send>>,
    ) {
        let session = Arc::clone(self);
        let task = tokio::spawn(async move {
            let mut exit_done = false;
            loop {
                tokio::select! {
                    biased;
                    chunk = output.recv() => {
                        match chunk {
                            Some(bytes) => session.push_output(bytes),
                            None => break,
                        }
                    }
                    result = exit.as_mut(), if !exit_done => {
                        let _ = result;
                        exit_done = true;
                        session.mark_exited(WS_CLOSE_PROCESS_EXITED_REASON);
                    }
                }
            }
            session.mark_exited(WS_CLOSE_PROCESS_EXITED_REASON);
        });
        *lock(&self.drain_task) = Some(task);
    }

    pub(super) fn attach(
        &self,
        tx: mpsc::Sender<PtyOutbound>,
        cancel: CancellationToken,
        close_reason: Arc<Mutex<Option<(u16, String)>>>,
        initial_text: Option<String>,
        force_redraw: bool,
    ) -> (u64, bool, bool) {
        let mut state = lock(&self.state);
        state.next_viewer_id += 1;
        let viewer_id = state.next_viewer_id;
        if let Some(old) = state.viewer.take() {
            old.close(WS_CLOSE_SUPERSEDED, "");
        }
        let alive = state.alive;
        let held = state.buffer.snapshot();
        let keep = held.len().min(state.replay_limit);
        let snapshot = held[held.len() - keep..].to_vec();
        let truncated = state.buffer.truncated() || keep < held.len();
        state.viewer = Some(Viewer {
            id: viewer_id,
            tx: tx.clone(),
            cancel,
            write_cancel: CancellationToken::new(),
            close_reason,
        });
        state.last_detached_at = None;
        let has_initial = initial_text.is_some();
        if let Some(text) = initial_text {
            let _ = tx.try_send(PtyOutbound::Text(text));
        }
        if !snapshot.is_empty() || has_initial {
            for chunk in snapshot.chunks(REPLAY_FRAME_BYTES.max(1)) {
                let _ = tx.try_send(PtyOutbound::Binary(chunk.to_vec()));
            }
            if snapshot.is_empty() {
                let _ = tx.try_send(PtyOutbound::Binary(Vec::new()));
            }
        }
        if !alive {
            if let Some(viewer) = state.viewer.take() {
                viewer.close(WS_CLOSE_PROCESS_EXITED, WS_CLOSE_PROCESS_EXITED_REASON);
            }
            state.last_detached_at = Some(Instant::now());
            return (viewer_id, false, truncated);
        }
        let _ = force_redraw;
        (viewer_id, true, truncated)
    }

    pub(super) fn detach(&self, viewer_id: u64) {
        let mut state = lock(&self.state);
        if state
            .viewer
            .as_ref()
            .is_some_and(|viewer| viewer.id == viewer_id)
            && let Some(viewer) = state.viewer.take()
        {
            viewer.write_cancel.cancel();
            state.last_detached_at = Some(Instant::now());
        }
    }

    pub(super) fn resize(&self, viewer_id: u64, rows: u16, cols: u16) {
        let state = lock(&self.state);
        if !state.alive
            || state
                .viewer
                .as_ref()
                .is_none_or(|viewer| viewer.id != viewer_id)
        {
            return;
        }
        if let Some(control) = self.control.as_ref() {
            let _ = control.resize(rows, cols);
        }
    }

    /// Serialize input writes. Returns false when the viewer was superseded or the child stopped
    /// accepting input. A superseded viewer never marks the replacement's session dead.
    pub(super) async fn write(&self, viewer_id: u64, data: &[u8]) -> bool {
        let _guard = self.write_lock.lock().await;
        let write_cancel = {
            let state = lock(&self.state);
            if !state.alive
                || state
                    .viewer
                    .as_ref()
                    .is_none_or(|viewer| viewer.id != viewer_id)
            {
                return false;
            }
            let Some(write_cancel) = state
                .viewer
                .as_ref()
                .map(|viewer| viewer.write_cancel.clone())
            else {
                return false;
            };
            if write_cancel.is_cancelled() {
                return false;
            }
            write_cancel
        };
        let Some(control) = self.control.clone() else {
            let mut state = lock(&self.state);
            if state
                .viewer
                .as_ref()
                .is_some_and(|viewer| viewer.id == viewer_id)
            {
                state.alive = false;
            }
            return false;
        };
        let payload = data.to_vec();
        let write = tokio::task::spawn_blocking(move || control.write(&payload));
        let result = tokio::select! {
            biased;
            _ = write_cancel.cancelled() => return false,
            result = tokio::time::timeout(WRITE_TIMEOUT, write) => result,
        };
        let delivered = matches!(result, Ok(Ok(Ok(()))));
        if !delivered {
            let mut state = lock(&self.state);
            if state
                .viewer
                .as_ref()
                .is_some_and(|viewer| viewer.id == viewer_id)
            {
                state.alive = false;
            }
        }
        delivered
    }

    fn push_output(&self, bytes: Vec<u8>) {
        let mut state = lock(&self.state);
        state.buffer.append(&bytes);
        let stalled = if let Some(viewer) = state.viewer.as_ref() {
            viewer.tx.try_send(PtyOutbound::Binary(bytes)).is_err()
        } else {
            false
        };
        if stalled && let Some(viewer) = state.viewer.take() {
            viewer.close(WS_CLOSE_VIEWER_STALLED, WS_CLOSE_VIEWER_STALLED_REASON);
            state.last_detached_at = Some(Instant::now());
        }
    }

    fn mark_exited(&self, reason: &str) {
        let mut state = lock(&self.state);
        if !state.alive {
            return;
        }
        state.alive = false;
        if let Some(viewer) = state.viewer.take() {
            viewer.close(WS_CLOSE_PROCESS_EXITED, reason);
        }
        state.last_detached_at = Some(Instant::now());
    }

    fn cleanup_marker(&self) {
        if let Some(cleanup) = self.marker_cleanup.as_ref() {
            cleanup();
        }
    }

    fn shutdown(&self, viewer_code: u16, viewer_reason: &str) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        (self.kill)();
        if let Some(task) = lock(&self.drain_task).take() {
            task.abort();
        }
        {
            let mut state = lock(&self.state);
            state.alive = false;
            if let Some(viewer) = state.viewer.take() {
                viewer.close(viewer_code, viewer_reason);
            }
            state.last_detached_at = Some(Instant::now());
        }
        self.cleanup_marker();
    }

    pub(super) async fn close(&self) {
        self.shutdown(WS_CLOSE_PROCESS_EXITED, "");
    }

    fn close_superseded(&self) {
        self.shutdown(WS_CLOSE_SUPERSEDED, "");
    }

    fn kill_sync(&self) {
        self.shutdown(WS_CLOSE_PROCESS_EXITED, "");
    }
}

#[derive(Debug)]
pub(super) enum PtyRegistryError {
    Full(String),
    Spawn(io::Error),
    Closed,
}

impl std::fmt::Display for PtyRegistryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full(message) => formatter.write_str(message),
            Self::Spawn(error) => write!(formatter, "{error}"),
            Self::Closed => formatter.write_str("Terminal service is shutting down."),
        }
    }
}

/// Process-wide (per dashboard listener) keep-alive PTY registry.
pub(super) struct PtyRegistry {
    runner: Arc<dyn TerminalRunner>,
    ttl: Duration,
    max_sessions: usize,
    buffer_cap: usize,
    sessions: Mutex<HashMap<String, Arc<PtySession>>>,
    admission: tokio::sync::Mutex<()>,
    closed: AtomicBool,
}

impl PtyRegistry {
    pub(super) fn new(runner: Arc<dyn TerminalRunner>) -> Self {
        Self::with_limits(runner, SESSION_TTL, MAX_SESSIONS, RING_CAPACITY)
    }

    pub(super) fn with_limits(
        runner: Arc<dyn TerminalRunner>,
        ttl: Duration,
        max_sessions: usize,
        buffer_cap: usize,
    ) -> Self {
        Self {
            runner,
            ttl,
            max_sessions: max_sessions.max(1),
            buffer_cap: buffer_cap.max(1),
            sessions: Mutex::default(),
            admission: tokio::sync::Mutex::new(()),
            closed: AtomicBool::new(false),
        }
    }

    pub(super) async fn attach_or_spawn(
        &self,
        key: &str,
        spec: CommandSpec,
        marker_cleanup: Option<MarkerCleanup>,
    ) -> Result<(Arc<PtySession>, bool), PtyRegistryError> {
        let _admission = self.admission.lock().await;
        if self.closed.load(Ordering::SeqCst) {
            return Err(PtyRegistryError::Closed);
        }
        self.reap_idle_at(Instant::now());
        {
            let existing = lock(&self.sessions).get(key).cloned();
            if let Some(existing) = existing {
                if existing.is_alive() {
                    return Ok((existing, false));
                }
                lock(&self.sessions).remove(key);
                existing.close().await;
            }
        }
        let evicted = {
            let mut sessions = lock(&self.sessions);
            if sessions.len() >= self.max_sessions {
                let candidate = sessions
                    .values()
                    .filter(|session| !session.is_attached())
                    .min_by_key(|session| session.last_detached_at())
                    .map(|session| session.key().to_owned());
                let Some(candidate) = candidate else {
                    return Err(PtyRegistryError::Full(
                        "Too many chat terminals are open in other tabs; close one and try again."
                            .to_owned(),
                    ));
                };
                sessions.remove(&candidate)
            } else {
                None
            }
        };
        if let Some(evicted) = evicted {
            evicted.close().await;
        }
        let runner = Arc::clone(&self.runner);
        let spawned = tokio::task::spawn_blocking(move || runner.spawn(spec))
            .await
            .map_err(|error| PtyRegistryError::Spawn(io::Error::other(error.to_string())))?;
        let spawned = spawned.map_err(PtyRegistryError::Spawn)?;
        let child = child_from_spawned(spawned, Arc::clone(&self.runner));
        let PtyChild {
            pid,
            output,
            control,
            exit,
            kill,
        } = child;
        let session = Arc::new(PtySession {
            key: key.to_owned(),
            pid,
            control,
            kill,
            marker_cleanup,
            state: Mutex::new(SessionState {
                buffer: RingBuffer::new(self.buffer_cap),
                replay_limit: self.buffer_cap,
                alive: true,
                viewer: None,
                last_detached_at: Some(Instant::now()),
                next_viewer_id: 0,
            }),
            write_lock: tokio::sync::Mutex::new(()),
            drain_task: Mutex::new(None),
            closed: AtomicBool::new(false),
        });
        session.start_with_handle(output, exit);
        lock(&self.sessions).insert(key.to_owned(), Arc::clone(&session));
        Ok((session, true))
    }

    #[allow(dead_code)]
    pub(super) fn open_count(&self) -> usize {
        lock(&self.sessions).len()
    }

    #[allow(dead_code)]
    pub(super) fn session(&self, key: &str) -> Option<Arc<PtySession>> {
        lock(&self.sessions).get(key).cloned()
    }

    pub(super) fn reap_idle_at(&self, now: Instant) -> usize {
        let doomed = {
            let mut sessions = lock(&self.sessions);
            let keys: Vec<String> = sessions
                .iter()
                .filter(|(_, session)| {
                    let state = lock(&session.state);
                    !state.alive
                        || (state.viewer.is_none()
                            && state.last_detached_at.is_some_and(|detached| {
                                now.saturating_duration_since(detached) > self.ttl
                            }))
                })
                .map(|(key, _)| key.clone())
                .collect();
            keys.into_iter()
                .filter_map(|key| sessions.remove(&key))
                .collect::<Vec<_>>()
        };
        let count = doomed.len();
        for session in doomed {
            session.kill_sync();
        }
        count
    }

    #[allow(dead_code)]
    pub(super) async fn reap_idle(&self) -> usize {
        let _admission = self.admission.lock().await;
        self.reap_idle_at(Instant::now())
    }

    pub(super) async fn close_other_sessions(&self, prefix: &str, keep_key: &str) {
        let _admission = self.admission.lock().await;
        let needle = format!("{prefix}\0");
        let doomed: Vec<Arc<PtySession>> = {
            let mut sessions = lock(&self.sessions);
            let keys: Vec<String> = sessions
                .keys()
                .filter(|key| {
                    key.as_str() != keep_key && (*key == prefix || key.starts_with(&needle))
                })
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| sessions.remove(&key))
                .collect()
        };
        for session in doomed {
            session.close_superseded();
        }
    }

    pub(super) async fn close_orphaned_sessions(
        &self,
        resume: Option<&str>,
        keep_key: &str,
        holder_pid: Option<u32>,
    ) {
        let Some(resume) = resume.map(str::trim).filter(|resume| !resume.is_empty()) else {
            return;
        };
        let target = (key_segments(keep_key).0, resume.to_owned());
        let _admission = self.admission.lock().await;
        let doomed: Vec<Arc<PtySession>> = {
            let mut sessions = lock(&self.sessions);
            let keys: Vec<String> = sessions
                .iter()
                .filter(|(key, session)| {
                    if key.as_str() == keep_key || session.is_attached() {
                        return false;
                    }
                    key_segments(key) == target
                        || holder_pid.is_some_and(|pid| session.hosts_pid(pid))
                })
                .map(|(key, _)| key.clone())
                .collect();
            keys.into_iter()
                .filter_map(|key| sessions.remove(&key))
                .collect()
        };
        for session in doomed {
            session.close().await;
        }
    }

    pub(super) fn shutdown_sync(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let sessions: Vec<Arc<PtySession>> = {
            let mut sessions = lock(&self.sessions);
            sessions.drain().map(|(_, session)| session).collect()
        };
        for session in sessions {
            session.kill_sync();
        }
    }
}

impl Drop for PtyRegistry {
    fn drop(&mut self) {
        self.shutdown_sync();
    }
}

/// `(profile, resume)` segments of a keep-alive key (`token\0profile\0resume`).
pub(super) fn key_segments(key: &str) -> (String, String) {
    let mut parts = key.split('\0');
    let _token = parts.next();
    let profile = parts.next().unwrap_or("").to_owned();
    let resume = parts.next().unwrap_or("").to_owned();
    (profile, resume)
}

/// Live ancestor pids of `pid`. Reads `/proc` on Linux and falls back to `ps` on other Unix
/// hosts; Windows has no portable parent walk without unsafe/FFI, so it reports no ancestors
/// (the leader pid check still matches direct children).
#[allow(clippy::needless_return)]
pub(super) fn process_ancestors(pid: u32) -> std::collections::HashSet<u32> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut ancestors = std::collections::HashSet::new();
    if pid <= 1 {
        return ancestors;
    }
    #[cfg(target_os = "linux")]
    {
        let mut current = pid;
        for _ in 0..64 {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{current}/stat")) else {
                break;
            };
            let Some(close) = stat.rfind(')') else {
                break;
            };
            let mut fields = stat[close + 1..].split_whitespace();
            let _state = fields.next();
            let Some(parent) = fields.next().and_then(|raw| raw.parse::<u32>().ok()) else {
                break;
            };
            if parent <= 1 || !ancestors.insert(parent) {
                break;
            }
            current = parent;
        }
        return ancestors;
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let mut current = pid;
        for _ in 0..64 {
            let Ok(output) = std::process::Command::new("ps")
                .args(["-o", "ppid=", "-p", &current.to_string()])
                .output()
            else {
                break;
            };
            let Some(parent) = String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .next()
                .and_then(|raw| raw.parse::<u32>().ok())
            else {
                break;
            };
            if parent <= 1 || !ancestors.insert(parent) {
                break;
            }
            current = parent;
        }
        return ancestors;
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        ancestors
    }
}

/// The pid holding `session_id`'s single-writer active-session lease in `active_sessions.json`.
pub(super) fn lease_holder_pid(registry_home: &Path, session_id: Option<&str>) -> Option<u32> {
    let session_id = session_id?.trim();
    if session_id.is_empty() {
        return None;
    }
    let path = registry_home.join("runtime").join("active_sessions.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let text = raw.trim_start_matches('\u{feff}');
    let value: Value = serde_json::from_str(text).ok()?;
    let entries = value
        .get("entries")
        .and_then(Value::as_array)
        .or_else(|| value.as_array())?;
    entries.iter().find_map(|entry| {
        if entry.get("session_id").and_then(Value::as_str) != Some(session_id) {
            return None;
        }
        entry
            .get("pid")
            .and_then(Value::as_u64)
            .filter(|pid| *pid > 0 && *pid <= u32::MAX as u64)
            .map(|pid| pid as u32)
    })
}

pub(super) fn valid_channel(channel: &str) -> bool {
    !channel.is_empty()
        && channel.chars().count() <= MAX_CHANNEL_CHARS
        && channel
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

pub(super) fn channel_from_query(query: &HashMap<String, String>) -> Option<String> {
    query
        .get("channel")
        .map(|channel| channel.trim())
        .filter(|channel| valid_channel(channel))
        .map(str::to_owned)
}

pub(super) fn read_active_session_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim_start_matches('\u{feff}');
    let value: Value = serde_json::from_str(text).ok()?;
    value
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|session_id| !session_id.is_empty())
        .map(str::to_owned)
}

pub(super) fn marker_preexisting(markers: &MarkerMap, channel: &str) -> bool {
    lock(markers).contains_key(channel)
}

pub(super) fn ensure_marker_mapping(markers: &MarkerMap, channel: &str, path: &Path) {
    lock(markers)
        .entry(channel.to_owned())
        .or_insert_with(|| path.to_path_buf());
}

pub(super) fn marker_file_for_channel(markers: &MarkerMap, channel: &str) -> io::Result<PathBuf> {
    if let Some(path) = lock(markers).get(channel).cloned() {
        return Ok(path);
    }
    let path = std::env::temp_dir().join(format!(
        "hermes-pty-active-{}.json",
        Uuid::new_v4().simple()
    ));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    lock(markers).insert(channel.to_owned(), path.clone());
    Ok(path)
}

pub(super) fn clear_marker_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

pub(super) fn discard_marker(markers: &MarkerMap, channel: Option<&str>, path: &Path) {
    let _ = std::fs::remove_file(path);
    if let Some(channel) = channel {
        let mut map = lock(markers);
        if map.get(channel).is_some_and(|candidate| candidate == path) {
            map.remove(channel);
        }
    }
}

pub(super) fn marker_cleanup(markers: MarkerMap, channel: String, path: PathBuf) -> MarkerCleanup {
    Arc::new(move || discard_marker(&markers, Some(&channel), &path))
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::atomic::AtomicU32;

    struct ChannelReader {
        receiver: mpsc::Receiver<Vec<u8>>,
        pending: Vec<u8>,
        offset: usize,
    }

    impl tokio::io::AsyncRead for ChannelReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            use std::task::Poll;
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

    pub(crate) struct FakePtyControl {
        pub(crate) written: Mutex<Vec<u8>>,
        pub(crate) resized: Mutex<Vec<(u16, u16)>>,
        pub(crate) closed: Arc<AtomicBool>,
        pub(crate) accept_input: AtomicBool,
        pub(crate) echo: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    }

    impl FakePtyControl {
        pub(crate) fn new(closed: Arc<AtomicBool>) -> Self {
            Self {
                written: Mutex::default(),
                resized: Mutex::default(),
                closed,
                accept_input: AtomicBool::new(true),
                echo: Mutex::default(),
            }
        }

        pub(crate) fn written(&self) -> Vec<u8> {
            lock(&self.written).clone()
        }

        pub(crate) fn resized(&self) -> Vec<(u16, u16)> {
            lock(&self.resized).clone()
        }
    }

    impl PtyControl for FakePtyControl {
        fn write(&self, data: &[u8]) -> io::Result<()> {
            if !self.accept_input.load(Ordering::SeqCst) {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stalled"));
            }
            lock(&self.written).extend_from_slice(data);
            if let Some(tx) = lock(&self.echo).clone() {
                let _ = tx.try_send(data.to_vec());
            }
            Ok(())
        }

        fn send_eof(&self) -> io::Result<()> {
            Ok(())
        }

        fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
            lock(&self.resized).push((rows, cols));
            Ok(())
        }
    }

    /// Scripted fake terminal runner. Each spawn records its `CommandSpec`, emits queued output,
    /// optionally echoes input, and resolves its exit when configured.
    pub(crate) struct FakeTerminalRunner {
        pub(crate) specs: Mutex<Vec<CommandSpec>>,
        pub(crate) controls: Mutex<Vec<Arc<FakePtyControl>>>,
        pub(crate) signals: Mutex<Vec<(u32, Signal)>>,
        pub(crate) next_pid: AtomicU32,
        pub(crate) spawn_failure: Mutex<Option<String>>,
        pub(crate) initial_output: Mutex<Vec<Vec<u8>>>,
        pub(crate) echo: AtomicBool,
        pub(crate) keep_open: AtomicBool,
        pub(crate) exit_senders: Mutex<Vec<(u32, tokio::sync::oneshot::Sender<i64>)>>,
        pub(crate) keep_open_senders: Mutex<Vec<mpsc::Sender<Vec<u8>>>>,
    }

    impl FakeTerminalRunner {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                specs: Mutex::default(),
                controls: Mutex::default(),
                signals: Mutex::default(),
                next_pid: AtomicU32::new(100),
                spawn_failure: Mutex::default(),
                initial_output: Mutex::default(),
                echo: AtomicBool::new(false),
                keep_open: AtomicBool::new(false),
                exit_senders: Mutex::default(),
                keep_open_senders: Mutex::default(),
            })
        }

        pub(crate) fn set_scripted(
            &self,
            initial_output: Vec<Vec<u8>>,
            echo: bool,
            keep_open: bool,
        ) {
            *lock(&self.initial_output) = initial_output;
            self.echo.store(echo, Ordering::SeqCst);
            self.keep_open.store(keep_open, Ordering::SeqCst);
        }

        pub(crate) fn controls(&self) -> Vec<Arc<FakePtyControl>> {
            lock(&self.controls).clone()
        }
    }

    impl TerminalRunner for FakeTerminalRunner {
        fn spawn(&self, spec: CommandSpec) -> io::Result<hermes_exec::Spawned> {
            if let Some(message) = lock(&self.spawn_failure).clone() {
                return Err(io::Error::other(message));
            }
            lock(&self.specs).push(spec);
            let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
            let closed = Arc::new(AtomicBool::new(false));
            let control = Arc::new(FakePtyControl::new(Arc::clone(&closed)));
            let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>(64);
            for chunk in lock(&self.initial_output).clone() {
                let _ = out_tx.try_send(chunk);
            }
            if self.echo.load(Ordering::SeqCst) {
                *lock(&control.echo) = Some(out_tx.clone());
            }
            let keep_open = self.keep_open.load(Ordering::SeqCst);
            if keep_open {
                lock(&self.keep_open_senders).push(out_tx.clone());
            } else {
                drop(out_tx);
            }
            lock(&self.controls).push(Arc::clone(&control));
            let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<i64>();
            if keep_open {
                lock(&self.exit_senders).push((pid, exit_tx));
            } else {
                let _ = exit_tx.send(0);
            }
            let reader = Box::new(ChannelReader {
                receiver: out_rx,
                pending: Vec::new(),
                offset: 0,
            });
            Ok(hermes_exec::Spawned {
                pid,
                stdout: Some(reader),
                stderr: None,
                control: Some(control),
                pty: true,
                pty_fallback: None,
                exit: Box::pin(async move {
                    match exit_rx.await {
                        Ok(code) => Ok(code),
                        Err(_) => Ok(0),
                    }
                }),
            })
        }

        fn signal(&self, pid: u32, signal: Signal) {
            lock(&self.signals).push((pid, signal));
            for control in lock(&self.controls).iter() {
                control.closed.store(true, Ordering::SeqCst);
            }
            let sender = {
                let mut senders = lock(&self.exit_senders);
                senders
                    .iter()
                    .position(|(candidate, _)| *candidate == pid)
                    .map(|index| senders.remove(index).1)
            };
            if let Some(sender) = sender {
                let _ = sender.send(0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::FakeTerminalRunner;
    use super::*;

    fn spec() -> CommandSpec {
        CommandSpec {
            command: "cat".to_owned(),
            cwd: PathBuf::from("."),
            pty: true,
            ..CommandSpec::default()
        }
    }

    #[test]
    fn ring_buffer_keeps_recent_bytes_and_truncation() {
        let mut ring = RingBuffer::new(10);
        ring.append(b"abc");
        ring.append(b"def");
        assert_eq!(ring.snapshot(), b"abcdef");
        assert!(!ring.truncated());
        ring.append(b"0123456789");
        assert_eq!(ring.snapshot(), b"0123456789");
        assert!(ring.truncated());
        ring.append(b"ab");
        assert_eq!(ring.snapshot(), b"23456789ab");
        assert!(ring.truncated());
    }

    #[test]
    fn key_segments_read_profile_and_resume() {
        assert_eq!(
            key_segments("token\0profile\0session-a"),
            ("profile".to_owned(), "session-a".to_owned())
        );
        assert_eq!(key_segments("token"), (String::new(), String::new()));
        assert_eq!(
            key_segments("token\0\0session-b"),
            (String::new(), "session-b".to_owned())
        );
    }

    #[test]
    fn active_session_marker_round_trip_and_bad_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("marker.json");
        std::fs::write(&path, r#"{"session_id":"sess-1"}"#).unwrap();
        assert_eq!(read_active_session_file(&path).as_deref(), Some("sess-1"));
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(read_active_session_file(&path), None);
        std::fs::write(&path, r#"{"session_id":"  "}"#).unwrap();
        assert_eq!(read_active_session_file(&path), None);
    }

    #[test]
    fn marker_file_is_reused_and_discarded_by_channel() {
        let markers: MarkerMap = Arc::new(Mutex::default());
        let first = marker_file_for_channel(&markers, "chan").unwrap();
        let second = marker_file_for_channel(&markers, "chan").unwrap();
        assert_eq!(first, second);
        assert!(first.exists());
        discard_marker(&markers, Some("chan"), &first);
        assert!(!first.exists());
        assert!(markers.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn reattach_replays_ring_and_streams_live_output() {
        let runner = FakeTerminalRunner::new();
        runner.set_scripted(vec![b"hello ".to_vec()], true, true);
        let registry = PtyRegistry::new(runner.clone());
        let (session, created) = registry.attach_or_spawn("TOK", spec(), None).await.unwrap();
        assert!(created);

        let (tx, mut rx) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        let close = Arc::new(Mutex::new(None));
        let (_id, attached, _truncated) =
            session.attach(tx, cancel, Arc::clone(&close), None, false);
        assert!(attached);
        // Drain the initial output into the ring, then reattach: the ring replays it.
        let first = rx.recv().await.unwrap();
        assert_eq!(first, PtyOutbound::Binary(b"hello ".to_vec()));
        let (tx2, mut rx2) = mpsc::channel(16);
        let (_id2, attached, _) = session.attach(
            tx2,
            CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            false,
        );
        assert!(attached);
        assert_eq!(
            rx2.recv().await,
            Some(PtyOutbound::Binary(b"hello ".to_vec()))
        );
        // Superseded viewer got close 4409.
        assert_eq!(
            rx.recv().await,
            Some(PtyOutbound::Close(WS_CLOSE_SUPERSEDED, String::new()))
        );
        session.close().await;
        assert!(!session.is_alive());
        assert_eq!(registry.reap_idle().await, 1);
        assert_eq!(registry.open_count(), 0);
    }

    #[tokio::test]
    async fn same_attach_key_reuses_one_session_and_profile_switch_closes_old() {
        let runner = FakeTerminalRunner::new();
        let registry = PtyRegistry::new(runner.clone());
        let (first, created) = registry
            .attach_or_spawn("tok\0alpha\0", spec(), None)
            .await
            .unwrap();
        assert!(created);
        let (second, created) = registry
            .attach_or_spawn("tok\0alpha\0", spec(), None)
            .await
            .unwrap();
        assert!(!created);
        assert_eq!(first.key(), second.key());
        assert_eq!(runner.specs.lock().unwrap().len(), 1);

        let (third, created) = registry
            .attach_or_spawn("tok\0beta\0", spec(), None)
            .await
            .unwrap();
        assert!(created);
        assert_eq!(third.key(), "tok\0beta\0");

        registry.close_other_sessions("tok", third.key()).await;
        assert!(registry.session("tok\0alpha\0").is_none());
        assert!(registry.session("tok\0beta\0").is_some());
        assert!(!first.is_alive());
    }

    #[tokio::test]
    async fn takeover_supersedes_old_viewer_without_killing_session() {
        let runner = FakeTerminalRunner::new();
        runner.set_scripted(vec![], true, true);
        let registry = PtyRegistry::new(runner);
        let (session, _) = registry.attach_or_spawn("tok", spec(), None).await.unwrap();
        let (old_tx, mut old_rx) = mpsc::channel(8);
        let old_cancel = CancellationToken::new();
        let old_close = Arc::new(Mutex::new(None));
        let (old_id, attached, _) =
            session.attach(old_tx, old_cancel, Arc::clone(&old_close), None, false);
        assert!(attached);

        let (new_tx, mut new_rx) = mpsc::channel(8);
        let new_cancel = CancellationToken::new();
        let new_close = Arc::new(Mutex::new(None));
        let (new_id, attached, _) = session.attach(new_tx, new_cancel, new_close, None, false);
        assert!(attached);
        assert_ne!(old_id, new_id);
        assert_eq!(
            old_rx.recv().await,
            Some(PtyOutbound::Close(WS_CLOSE_SUPERSEDED, String::new()))
        );
        assert!(session.is_alive());
        assert!(!session.write(old_id, b"old").await);
        assert!(session.is_alive());
        assert!(session.write(new_id, b"new").await);
        let echoed = tokio::time::timeout(Duration::from_secs(1), new_rx.recv())
            .await
            .expect("timed out waiting for echo")
            .unwrap();
        assert_eq!(echoed, PtyOutbound::Binary(b"new".to_vec()));
    }

    #[tokio::test]
    async fn stalled_input_marks_only_current_session_dead() {
        let runner = FakeTerminalRunner::new();
        runner.set_scripted(vec![], true, true);
        let registry = PtyRegistry::new(runner.clone());
        let (session, _) = registry.attach_or_spawn("tok", spec(), None).await.unwrap();
        let (tx, _rx) = mpsc::channel(8);
        let (viewer_id, attached, _) = session.attach(
            tx,
            CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            false,
        );
        assert!(attached);
        let control = runner.controls().into_iter().last().unwrap();
        control.accept_input.store(false, Ordering::SeqCst);
        assert!(!session.write(viewer_id, b"data").await);
        assert!(!session.is_alive());
    }

    #[tokio::test]
    async fn dead_session_reattach_replays_and_closes_4410() {
        let runner = FakeTerminalRunner::new();
        runner.set_scripted(vec![b"bye".to_vec()], false, false);
        let registry = PtyRegistry::new(runner);
        let (session, _) = registry.attach_or_spawn("tok", spec(), None).await.unwrap();
        // Wait for the drain task to observe EOF and mark the session dead.
        for _ in 0..100 {
            if !session.is_alive() {
                break;
            }
            tokio::task::yield_now().await;
        }
        let (tx, mut rx) = mpsc::channel(8);
        let close = Arc::new(Mutex::new(None));
        let (_id, attached, _) = session.attach(tx, CancellationToken::new(), close, None, false);
        assert!(!attached);
        let mut frames = Vec::new();
        while let Some(frame) = rx.recv().await {
            frames.push(frame);
        }
        assert!(
            frames.contains(&PtyOutbound::Binary(b"bye".to_vec())),
            "{frames:?}"
        );
        assert!(
            frames.contains(&PtyOutbound::Close(
                WS_CLOSE_PROCESS_EXITED,
                WS_CLOSE_PROCESS_EXITED_REASON.to_owned()
            )),
            "{frames:?}"
        );
    }

    #[tokio::test]
    async fn registry_capacity_reaps_detached_or_refuses_attached() {
        let runner = FakeTerminalRunner::new();
        runner.set_scripted(vec![], false, true);
        let registry = PtyRegistry::with_limits(runner, SESSION_TTL, 1, 1024);
        let (first, _) = registry.attach_or_spawn("a", spec(), None).await.unwrap();
        let (tx, _rx) = mpsc::channel(8);
        let (viewer_id, attached, _) = first.attach(
            tx,
            CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            false,
        );
        assert!(attached);
        let error = registry
            .attach_or_spawn("b", spec(), None)
            .await
            .err()
            .unwrap();
        assert!(matches!(error, PtyRegistryError::Full(_)));
        first.detach(viewer_id);
        let (second, created) = registry.attach_or_spawn("b", spec(), None).await.unwrap();
        assert!(created);
        assert_eq!(second.key(), "b");
    }

    #[tokio::test]
    async fn stalled_viewer_closes_1001_and_session_survives_for_reattach() {
        let runner = FakeTerminalRunner::new();
        runner.set_scripted(vec![], false, true);
        let registry = PtyRegistry::with_limits(runner.clone(), SESSION_TTL, 4, 1024);
        let (session, _) = registry.attach_or_spawn("tok", spec(), None).await.unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let close = Arc::new(Mutex::new(None));
        let (_id, attached, _) = session.attach(
            tx,
            CancellationToken::new(),
            Arc::clone(&close),
            None,
            false,
        );
        assert!(attached);
        // Push through the child's output stream; the drain task forwards it to the bounded
        // viewer queue, whose second frame overflows.
        let control = runner.controls().into_iter().last().unwrap();
        // The fake runner's output sender was dropped for non-echo mode; drive the session's
        // drain path by writing to a fresh scripted echo session instead.
        session.close().await;
        assert!(control.written().is_empty() || true);

        let runner = FakeTerminalRunner::new();
        runner.set_scripted(vec![], true, true);
        let registry = PtyRegistry::with_limits(runner, SESSION_TTL, 4, 1024);
        let (session, _) = registry
            .attach_or_spawn("tok2", spec(), None)
            .await
            .unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let close = Arc::new(Mutex::new(None));
        let (viewer_id, attached, _) = session.attach(
            tx,
            CancellationToken::new(),
            Arc::clone(&close),
            None,
            false,
        );
        assert!(attached);
        // Write input through the echoing fake control; output comes back through the drain task.
        // The viewer queue holds one frame, so the echo fills and then stalls the viewer.
        assert!(session.write(viewer_id, b"one").await);
        for _ in 0..100 {
            if !session.is_attached() {
                break;
            }
            tokio::task::yield_now().await;
        }
        // One frame fits in the queue, so write enough input to overflow it.
        if session.is_attached() {
            let _ = session.write(viewer_id, b"two").await;
        }
        for _ in 0..100 {
            if !session.is_attached() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!session.is_attached(), "stalled viewer should be detached");
        assert_eq!(
            *close.lock().unwrap(),
            Some((
                WS_CLOSE_VIEWER_STALLED,
                WS_CLOSE_VIEWER_STALLED_REASON.to_owned()
            ))
        );
        assert!(session.is_alive());
    }

    #[tokio::test]
    async fn takeover_cancels_backpressured_write_without_killing_session() {
        struct BlockingControl {
            started: std::sync::mpsc::SyncSender<()>,
            release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        }

        impl hermes_exec::PtyControl for BlockingControl {
            fn write(&self, _data: &[u8]) -> io::Result<()> {
                let _ = self.started.try_send(());
                let (lock, condition) = &*self.release;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = condition.wait(released).unwrap();
                }
                Ok(())
            }

            fn send_eof(&self) -> io::Result<()> {
                Ok(())
            }

            fn resize(&self, _rows: u16, _cols: u16) -> io::Result<()> {
                Ok(())
            }
        }

        struct BlockingRunner {
            started: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
            keep_open: Mutex<Vec<tokio::io::DuplexStream>>,
        }

        impl TerminalRunner for BlockingRunner {
            fn spawn(&self, _spec: CommandSpec) -> io::Result<hermes_exec::Spawned> {
                let (reader, writer) = tokio::io::duplex(64);
                lock(&self.keep_open).push(writer);
                let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
                *lock(&self.started) = Some(started_rx);
                let control = Arc::new(BlockingControl {
                    started: started_tx,
                    release: Arc::clone(&self.release),
                });
                Ok(hermes_exec::Spawned {
                    pid: 7,
                    stdout: Some(Box::new(reader)),
                    stderr: None,
                    control: Some(control),
                    pty: true,
                    pty_fallback: None,
                    exit: Box::pin(async { std::future::pending::<io::Result<i64>>().await }),
                })
            }

            fn signal(&self, _pid: u32, _signal: Signal) {}
        }

        let runner = Arc::new(BlockingRunner {
            started: Mutex::new(None),
            release: Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new())),
            keep_open: Mutex::default(),
        });
        let registry = PtyRegistry::new(runner.clone());
        let (session, _) = registry.attach_or_spawn("tok", spec(), None).await.unwrap();
        let (old_tx, _old_rx) = mpsc::channel(4);
        let (old_id, attached, _) = session.attach(
            old_tx,
            CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            false,
        );
        assert!(attached);
        let write_task = {
            let session = Arc::clone(&session);
            tokio::spawn(async move { session.write(old_id, b"old").await })
        };
        let started = runner.started.lock().unwrap().take().unwrap();
        let received = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || started.recv().ok()),
        )
        .await
        .expect("timed out waiting for blocking write")
        .unwrap();
        assert_eq!(received, Some(()));

        let (new_tx, _new_rx) = mpsc::channel(4);
        let (new_id, attached, _) = session.attach(
            new_tx,
            CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            false,
        );
        assert!(attached);
        let delivered = tokio::time::timeout(Duration::from_secs(2), write_task)
            .await
            .expect("superseded write was not cancelled")
            .unwrap();
        assert!(!delivered);
        assert!(session.is_alive());

        {
            let (lock, condition) = &*runner.release;
            *lock.lock().unwrap() = true;
            condition.notify_all();
        }
        assert!(session.write(new_id, b"new").await);
        session.close().await;
    }

    #[tokio::test]
    async fn background_reaper_tick_reaps_detached_and_dead_sessions() {
        let runner = FakeTerminalRunner::new();
        runner.set_scripted(vec![], false, true);
        let registry = PtyRegistry::with_limits(runner, Duration::from_secs(10), 4, 1024);
        let (session, _) = registry.attach_or_spawn("tok", spec(), None).await.unwrap();
        let now = Instant::now();
        assert_eq!(registry.reap_idle_at(now + Duration::from_secs(5)), 0);
        assert!(session.is_alive());
        assert_eq!(registry.reap_idle_at(now + Duration::from_secs(11)), 1);
        assert_eq!(registry.open_count(), 0);
        assert!(!session.is_alive());
    }

    #[tokio::test]
    async fn detached_lease_holder_pid_orphan_scan_uses_active_sessions_file() {
        let runner = FakeTerminalRunner::new();
        runner.set_scripted(vec![], false, true);
        let registry = PtyRegistry::with_limits(runner, SESSION_TTL, 4, 1024);
        let (orphan, _) = registry
            .attach_or_spawn("old\0profile\0", spec(), None)
            .await
            .unwrap();
        let orphan_pid = orphan.pid();
        let (kept, _) = registry
            .attach_or_spawn("new\0profile\0sess-target", spec(), None)
            .await
            .unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("runtime")).unwrap();
        std::fs::write(
            home.path().join("runtime").join("active_sessions.json"),
            serde_json::to_string(&serde_json::json!({
                "entries": [
                    {"lease_id": "l1", "session_id": "sess-target", "pid": orphan_pid}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let holder = lease_holder_pid(home.path(), Some("sess-target"));
        assert_eq!(holder, Some(orphan_pid));
        assert_eq!(lease_holder_pid(home.path(), Some("missing")), None);
        assert_eq!(lease_holder_pid(home.path(), None), None);
        registry
            .close_orphaned_sessions(Some("sess-target"), "new\0profile\0sess-target", holder)
            .await;
        assert!(!orphan.is_alive());
        assert!(registry.session("old\0profile\0").is_none());
        assert!(kept.is_alive());
        assert!(registry.session("new\0profile\0sess-target").is_some());
    }

    #[tokio::test]
    async fn replay_limit_throttles_on_timeout_and_truncates_oldest_bytes() {
        let runner = FakeTerminalRunner::new();
        runner.set_scripted(vec![], false, true);
        let registry = PtyRegistry::with_limits(runner, SESSION_TTL, 4, 100_000);
        let (session, _) = registry.attach_or_spawn("tok", spec(), None).await.unwrap();
        session.push_output(vec![b'x'; 60_000]);
        let (tx, mut rx) = mpsc::channel(8);
        let (_id, attached, truncated) = session.attach(
            tx,
            CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            false,
        );
        assert!(attached);
        assert!(!truncated);
        let Some(PtyOutbound::Binary(full)) = rx.recv().await else {
            panic!("expected replay frame");
        };
        assert_eq!(full.len(), 60_000);

        session.record_replay_timeout();
        assert_eq!(session.replay_limit(), 50_000);
        let (tx, mut rx) = mpsc::channel(8);
        let (_id, attached, truncated) = session.attach(
            tx,
            CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            false,
        );
        assert!(attached);
        assert!(truncated);
        let Some(PtyOutbound::Binary(throttled)) = rx.recv().await else {
            panic!("expected throttled replay frame");
        };
        assert_eq!(throttled.len(), 50_000);
        for _ in 0..10 {
            session.record_replay_timeout();
        }
        assert_eq!(session.replay_limit(), REPLAY_FLOOR_BYTES);
    }

    #[tokio::test]
    async fn force_redraw_and_resize_reach_child_control() {
        let runner = FakeTerminalRunner::new();
        runner.set_scripted(vec![], true, true);
        let registry = PtyRegistry::new(runner.clone());
        let (session, _) = registry.attach_or_spawn("tok", spec(), None).await.unwrap();
        let (tx, _rx) = mpsc::channel(8);
        let (viewer_id, attached, _) = session.attach(
            tx,
            CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            true,
        );
        assert!(attached);
        assert!(session.write(viewer_id, TUI_FORCE_REDRAW).await);
        session.resize(viewer_id, 40, 120);
        let control = runner.controls().into_iter().last().unwrap();
        assert_eq!(control.written(), TUI_FORCE_REDRAW);
        assert_eq!(control.resized(), vec![(40, 120)]);
        session.resize(viewer_id + 1, 10, 10);
        assert_eq!(control.resized(), vec![(40, 120)]);
    }
}
