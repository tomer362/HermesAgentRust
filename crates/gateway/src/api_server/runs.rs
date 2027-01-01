//! `/v1/runs` lifecycle: create, status, events, stop, steer, clarify and resolve-unknown.
//!
//! Mirrors the pinned `gateway/platforms/api_server_runs.py`: `POST /v1/runs` admits a
//! turn and answers 202 at once, `GET /v1/runs/{id}` polls a `hermes.run` record, and
//! `GET /v1/runs/{id}/events` replays and follows a sequenced SSE stream. Approvals
//! reuse the transport in `approval.rs`. Live runs and their event backlog sit in
//! memory; a run admitted under an `Idempotency-Key` also has its key and public
//! status and sequenced events persisted in the profile's SQLite store (upstream's
//! `RunIdempotencyStore`), so a replay, `GET /v1/runs/{id}` and
//! `GET /v1/runs/{id}/events` survive a restart and a run whose gateway died is
//! reported `interrupted`. Streamed `/api/sessions/{id}/chat/stream` runs share the
//! same durable status/event records and transcript termination payload. Without
//! upstream's session authority `clarify` and `resolve-unknown` answer its `not_found`
//! refusal. Admission is capped by `gateway.api_server.max_concurrent_runs`.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use hermes_contracts::{Message, TokenUsage, TurnEvent};
use hermes_runtime::{SteerQueue, TurnError, TurnInput, TurnLimits, run_turn_steered_with_policy};
use hermes_sqlite::{Lookup, RETENTION_SECONDS, Reservation, RunRecord, SqliteRunStore};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::approval::{RunGuard, openai_error};
use super::messages::{ChatTurn, normalize_chat_content};
use super::{
    GatewayState, RequestedSession, StreamSetup, TURN_TIMEOUT, echo_session_key, merge_usage,
    prepare_gateway_turn_with_surfaces, session_key_header, tool_progress, validate_session_id,
};
use hermes_tools::redact::{KeyLine, PRIVATE_KEY_MARKER, PrivateKeyBlocks};

/// Upstream `_RunStream.BACKLOG_LIMIT`.
const BACKLOG_LIMIT: usize = 1000;
/// Finished runs kept for polling before the oldest are forgotten.
const RETAINED_RUNS: usize = 256;
/// Upstream `CHAT_COMPLETIONS_SSE_KEEPALIVE_SECONDS`.
const KEEPALIVE: Duration = Duration::from_secs(30);
const TERMINAL: [&str; 4] = ["completed", "failed", "cancelled", "interrupted"];
/// Upstream `_TOOL_COMPLETED_PREVIEW_MAX_CHARS`.
const TOOL_PREVIEW_MAX_CHARS: usize = 500;

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// Upstream `_run_event`: `event`, `run_id` and `timestamp` lead the payload.
fn run_event(run_id: &str, name: &str, fields: Map<String, Value>) -> Value {
    let mut event = Map::new();
    event.insert("event".to_owned(), json!(name));
    event.insert("run_id".to_owned(), json!(run_id));
    event.insert("timestamp".to_owned(), json!(now()));
    event.extend(fields);
    Value::Object(event)
}

fn fields<const N: usize>(pairs: [(&str, Value); N]) -> Map<String, Value> {
    pairs
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

/// Upstream `_set_run_status`: status fields whose change is persisted even when the
/// status word itself stays the same.
const PERSISTED_FIELDS: [&str; 6] = [
    "output",
    "error",
    "usage",
    "pending_steer",
    "session_id",
    "shutdown_requested_at",
];

/// Work for the thread that owns the SQLite writes of run statuses and events.
enum Write {
    Status(String, Value),
    Reserve(String, String, Value),
    Event(String, u64, Option<Value>),
    /// Acknowledge once every earlier write has landed.
    Flush(Sender<()>),
}

/// The durable half of the run store: upstream's `RunIdempotencyStore` plus the owner
/// identity stamped on each reservation.
struct Durable {
    store: Arc<SqliteRunStore>,
    writes: Sender<Write>,
    owner_pid: i64,
    owner_started: String,
}

/// Start-time fingerprint of a process, `None` when it does not exist. Upstream reads
/// the platform's process start time; `ps` supplies it without unsafe code.
fn process_fingerprint(pid: i64) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !text.is_empty()).then_some(text)
}

impl Durable {
    fn open(profile_root: PathBuf) -> Result<Self, hermes_runtime::AdapterError> {
        let store = Arc::new(SqliteRunStore::open(profile_root, RETENTION_SECONDS)?);
        let owner_pid = i64::from(std::process::id());
        let owner_started = process_fingerprint(owner_pid).unwrap_or_default();
        let writer_owner_started = owner_started.clone();
        let (writes, queue) = channel::<Write>();
        let writer = Arc::clone(&store);
        // One thread keeps a run's status writes in order and off the async executor.
        std::thread::Builder::new()
            .name("run-status-writer".to_owned())
            .spawn(move || {
                for write in queue {
                    match write {
                        Write::Status(run_id, status) => {
                            if let Err(error) = writer.update_status(&run_id, &status, now()) {
                                eprintln!(
                                    "[api_server] failed to persist idempotent run status {run_id}: {error}"
                                );
                            }
                        }
                        Write::Reserve(scope, run_id, status) => {
                            if let Err(error) = writer.save_stream_status(
                                &scope,
                                &run_id,
                                &status,
                                (owner_pid, &writer_owner_started),
                                now(),
                            ) {
                                eprintln!(
                                    "[api_server] failed to persist session stream status {run_id}: {error}"
                                );
                            }
                        }
                        Write::Event(run_id, seq, event) => {
                            if let Err(error) = writer.append_event(
                                &run_id,
                                seq,
                                event.as_ref(),
                                now(),
                            ) {
                                eprintln!(
                                    "[api_server] failed to persist run event {run_id}/{seq}: {error}"
                                );
                            }
                        }
                        Write::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })?;
        Ok(Self {
            store,
            writes,
            owner_pid,
            owner_started,
        })
    }

    /// Upstream `_owner_alive`: the recorded pid exists and is the same incarnation.
    fn owner_alive(&self, pid: i64, started: &str) -> bool {
        if pid <= 0 {
            return false;
        }
        let current = if pid == self.owner_pid {
            Some(self.owner_started.clone())
        } else {
            process_fingerprint(pid)
        };
        current
            .is_some_and(|current| started.is_empty() || current.is_empty() || current == started)
    }

    /// Upstream `_durable_run_status`: a stored run whose owner is gone settles as
    /// `interrupted`.
    fn recover(&self, scope: &str, run_id: &str) -> Option<Map<String, Value>> {
        let mut record = None;
        for attempt in 0..25 {
            match self.store.status_for_run(scope, run_id) {
                Ok(found) => {
                    record = found;
                    break;
                }
                Err(_) if attempt < 24 => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(_) => return None,
            }
        }
        let record = record?;
        let Value::Object(mut status) = record.status else {
            return None;
        };
        let terminal = status
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| TERMINAL.contains(&status));
        let already_unknown = status.get("status").and_then(Value::as_str) == Some("unknown");
        if !terminal
            && !already_unknown
            && !self.owner_alive(record.owner_pid, &record.owner_started)
        {
            status.insert("status".to_owned(), json!("interrupted"));
            status.insert(
                "error".to_owned(),
                json!("The gateway restarted before this run settled."),
            );
            status.insert("last_event".to_owned(), json!("run.interrupted"));
            status.insert("updated_at".to_owned(), json!(now()));
            status.remove("approval");
            if let Err(error) =
                self.store
                    .update_status(run_id, &Value::Object(status.clone()), now())
            {
                eprintln!("[api_server] failed to persist interrupted run {run_id}: {error}");
            }
        }
        Some(status)
    }
}

struct Run {
    owner: Arc<str>,
    status: Map<String, Value>,
    backlog: VecDeque<(u64, Option<Value>)>,
    next_seq: u64,
    terminal: bool,
    version: watch::Sender<u64>,
    cancel: CancellationToken,
    steer: SteerQueue,
    /// Status writes of a run admitted under an `Idempotency-Key`.
    persist: Option<Sender<Write>>,
    /// Loaded from the durable store: it has no live event stream or turn here.
    hydrated: bool,
    /// Session-authority identity for clarify / resolve-unknown fencing.
    admission_id: String,
    execution_generation: i64,
    session_id: String,
    /// A recovered turn whose outcome is unknown until resolve-unknown acknowledges it.
    unknown: bool,
    /// Committed idempotent resolve-unknown receipt.
    resolution: Option<Value>,
}

impl Run {
    fn new(owner: Arc<str>, status: Map<String, Value>) -> Self {
        let admission_id = status
            .get("admission_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let execution_generation = status
            .get("execution_generation")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let session_id = status
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let unknown = status.get("status").and_then(Value::as_str) == Some("unknown");
        Self {
            owner,
            status,
            backlog: VecDeque::new(),
            next_seq: 0,
            terminal: false,
            version: watch::channel(0).0,
            cancel: CancellationToken::new(),
            steer: SteerQueue::default(),
            persist: None,
            hydrated: false,
            admission_id,
            execution_generation,
            session_id,
            unknown,
            resolution: None,
        }
    }

    fn finished(&self) -> bool {
        self.status
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| TERMINAL.contains(&status))
    }

    fn settled(&self) -> bool {
        self.status
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| TERMINAL.contains(&status) || status == "stopping")
    }

    fn push(&mut self, event: Option<Value>) {
        if self.terminal {
            return;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.terminal = event.is_none();
        if let Some(writes) = &self.persist
            && let Some(run_id) = self.status.get("run_id").and_then(Value::as_str)
        {
            let _ = writes.send(Write::Event(run_id.to_owned(), seq, event.clone()));
        }
        self.backlog.push_back((seq, event));
        while self.backlog.len() > BACKLOG_LIMIT {
            self.backlog.pop_front();
        }
        self.version.send_replace(self.next_seq);
    }

    fn set_status(&mut self, status: &str, extra: Map<String, Value>) {
        let previous = self.status.get("status").and_then(Value::as_str);
        let persist = previous != Some(status)
            || TERMINAL.contains(&status)
            || PERSISTED_FIELDS.iter().any(|key| extra.contains_key(*key));
        self.status.insert("status".to_owned(), json!(status));
        self.status.insert("updated_at".to_owned(), json!(now()));
        self.status.extend(extra);
        if status != "waiting_for_approval" {
            self.status.remove("approval");
        }
        if persist
            && let Some(writes) = &self.persist
            && let Some(run_id) = self.status.get("run_id").and_then(Value::as_str)
        {
            let _ = writes.send(Write::Status(
                run_id.to_owned(),
                Value::Object(self.status.clone()),
            ));
        }
    }
}

#[derive(Default)]
struct Inner {
    runs: HashMap<String, Run>,
    order: VecDeque<String>,
    /// Live chat completions turns counted toward the same cap as runs.
    turns: usize,
    /// Per-session monotonic execution generations for authority fencing.
    generations: HashMap<String, i64>,
}

impl Inner {
    /// Forget the oldest finished runs beyond the retained count.
    fn trim(&mut self) {
        while self.order.len() > RETAINED_RUNS {
            let Some(oldest) = self.order.front().cloned() else {
                break;
            };
            if self.runs.get(&oldest).is_some_and(|run| !run.terminal) {
                break;
            }
            self.order.pop_front();
            self.runs.remove(&oldest);
        }
    }

    fn insert(&mut self, run_id: &str, run: Run) {
        self.runs.insert(run_id.to_owned(), run);
        self.order.push_back(run_id.to_owned());
        self.trim();
    }

    fn forget(&mut self, run_id: &str) {
        self.runs.remove(run_id);
        self.order.retain(|id| id != run_id);
    }
}

/// What a keyed `POST /v1/runs` found.
enum Admission {
    Created(CancellationToken),
    Replay(String, Value),
    Conflict,
    /// The concurrent-run cap is reached; carries the cap.
    Limited(usize),
    /// The durable store could not answer.
    Unavailable,
}

/// One frame of a run's event stream after a cursor.
enum Next {
    Event {
        seq: u64,
        event: Option<Value>,
        oldest: u64,
    },
    Waiting,
    Closed,
}

pub(super) struct RunRegistry {
    inner: Mutex<Inner>,
    /// `gateway.api_server.max_concurrent_runs`; `0` disables the cap.
    limit: usize,
    durable: Option<Arc<Durable>>,
}

impl Default for RunRegistry {
    fn default() -> Self {
        Self::with_limit(hermes_config::gateway::DEFAULT_MAX_CONCURRENT_RUNS)
    }
}

impl RunRegistry {
    /// A registry whose keyed runs live in memory only.
    pub(super) fn with_limit(limit: usize) -> Self {
        Self {
            inner: Mutex::default(),
            limit,
            durable: None,
        }
    }

    /// A registry that persists keyed runs in the profile's SQLite store. Blocks on
    /// SQLite and `ps`: call from `spawn_blocking`.
    pub(super) fn durable(
        limit: usize,
        profile_root: PathBuf,
    ) -> Result<Self, hermes_runtime::AdapterError> {
        Ok(Self {
            inner: Mutex::default(),
            limit,
            durable: Some(Arc::new(Durable::open(profile_root)?)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn limit(&self) -> usize {
        self.limit
    }

    /// `(live_work, stored_runs)` for `/health/detailed`: queued/running/approval/stopping
    /// runs plus in-flight chat turns, and all retained run statuses.
    pub(super) fn counts(&self) -> (usize, usize) {
        let inner = self.lock();
        let live = inner.runs.values().filter(|run| !run.finished()).count() + inner.turns;
        (live, inner.runs.len())
    }

    pub(super) fn is_durable(&self) -> bool {
        self.durable.is_some()
    }

    /// Load a run this process no longer (or never) held from the durable store, so
    /// status, stop and replay answer after a restart.
    pub(super) async fn hydrate(&self, run_id: &str, scope: &str) {
        let Some(durable) = self.durable.clone() else {
            return;
        };
        if self.lock().runs.contains_key(run_id) {
            return;
        }
        let writes = durable.writes.clone();
        let (id, owner) = (run_id.to_owned(), scope.to_owned());
        let Ok((Some(status), events)) = tokio::task::spawn_blocking(move || {
            let status = durable.recover(&owner, &id);
            let events = if status.is_some() {
                durable
                    .store
                    .events_for_run(&id)
                    .unwrap_or_else(|_| Vec::new())
            } else {
                Vec::new()
            };
            (status, events)
        })
        .await
        else {
            return;
        };
        let mut run = Run::new(Arc::from(scope), status);
        if !events.is_empty() {
            run.next_seq = events
                .last()
                .and_then(|(seq, _)| seq.checked_add(1))
                .unwrap_or(0);
            run.backlog = VecDeque::from(events);
            while run.backlog.len() > BACKLOG_LIMIT {
                run.backlog.pop_front();
            }
        }
        run.hydrated = true;
        run.terminal = true;
        run.persist = Some(writes);
        let mut inner = self.lock();
        if !inner.runs.contains_key(run_id) {
            inner.insert(run_id, run);
        }
    }

    /// Reserve a run, or resolve its `Idempotency-Key` to the run already admitted.
    async fn admit(
        &self,
        owner: &Arc<str>,
        run_id: &str,
        session_id: &str,
        model: &str,
        key: Option<(&str, String)>,
    ) -> Admission {
        let durable = self.durable.clone().zip(key);
        // A lost-acceptance replay resolves even while the original run holds the last
        // slot; this read reserves nothing.
        if let Some((durable, (key, fingerprint))) = &durable {
            let (store, scope, key, fingerprint) = (
                Arc::clone(&durable.store),
                owner.to_string(),
                (*key).to_owned(),
                fingerprint.clone(),
            );
            let found = tokio::task::spawn_blocking(move || {
                store.lookup(&scope, &key, &fingerprint, now())
            })
            .await;
            match found {
                Ok(Ok(Lookup::Reused(record))) => return self.replay(owner, record).await,
                Ok(Ok(Lookup::Conflict(_))) => return Admission::Conflict,
                Ok(Ok(Lookup::Missing)) => {}
                _ => return Admission::Unavailable,
            }
        }
        let created = now();
        let admission_id = format!("adm_{}", uuid_hex());
        let (cancel, status) = {
            let mut inner = self.lock();
            if self.at_limit(&inner) {
                return Admission::Limited(self.limit);
            }
            let generation = {
                let entry = inner.generations.entry(session_id.to_owned()).or_insert(0);
                *entry += 1;
                *entry
            };
            let status = fields([
                ("object", json!("hermes.run")),
                ("run_id", json!(run_id)),
                ("status", json!("queued")),
                ("updated_at", json!(created)),
                ("created_at", json!(created)),
                ("session_id", json!(session_id)),
                ("model", json!(model)),
                ("admission_id", json!(admission_id)),
                ("execution_generation", json!(generation)),
            ]);
            let mut run = Run::new(Arc::clone(owner), status.clone());
            run.admission_id = admission_id;
            run.execution_generation = generation;
            run.session_id = session_id.to_owned();
            if let Some((durable, _)) = &durable {
                run.persist = Some(durable.writes.clone());
            }
            let cancel = run.cancel.clone();
            inner.insert(run_id, run);
            (cancel, status)
        };
        let Some((durable, (key, fingerprint))) = durable else {
            return Admission::Created(cancel);
        };
        let (store, scope, run, key, owner_started) = (
            Arc::clone(&durable.store),
            owner.to_string(),
            run_id.to_owned(),
            key.to_owned(),
            durable.owner_started.clone(),
        );
        let pid = durable.owner_pid;
        let reserved = tokio::task::spawn_blocking(move || {
            store.reserve(
                (&scope, &key, &fingerprint),
                &run,
                &Value::Object(status),
                (pid, &owner_started),
                now(),
            )
        })
        .await;
        match reserved {
            Ok(Ok(Reservation::Created)) => Admission::Created(cancel),
            Ok(Ok(Reservation::Reused(record))) => {
                self.lock().forget(run_id);
                self.replay(owner, record).await
            }
            Ok(Ok(Reservation::Conflict(_))) => {
                self.lock().forget(run_id);
                Admission::Conflict
            }
            _ => {
                self.lock().forget(run_id);
                Admission::Unavailable
            }
        }
    }

    /// Upstream `_replay_or_conflict`: the admitted run's current status, hydrated from
    /// the store when this process does not hold it.
    async fn replay(&self, owner: &str, record: RunRecord) -> Admission {
        self.hydrate(&record.run_id, owner).await;
        let status = self
            .lock()
            .runs
            .get(&record.run_id)
            .map_or(record.status, |run| Value::Object(run.status.clone()));
        Admission::Replay(record.run_id, status)
    }

    /// Upstream counts `queued`, `running`, `waiting_for_approval` and `stopping` runs as
    /// live work: a stopping run still holds its slot until the turn notices.
    fn at_limit(&self, inner: &Inner) -> bool {
        self.limit > 0
            && inner.runs.values().filter(|run| !run.finished()).count() + inner.turns >= self.limit
    }

    /// Reserve a slot for a chat-completions turn under the shared agent-work cap.
    pub(super) fn begin_turn(self: &Arc<Self>) -> Option<TurnSlot> {
        let mut inner = self.lock();
        if self.at_limit(&inner) {
            return None;
        }
        inner.turns += 1;
        Some(TurnSlot {
            registry: Arc::clone(self),
        })
    }

    /// Register an ephemeral `/api/sessions/{id}/chat/stream` run so it is pollable through
    /// `GET /v1/runs/{run_id}` while the SSE turn is alive and after it settles.
    pub(super) fn register_session_stream(
        &self,
        owner: &Arc<str>,
        run_id: &str,
        session_id: &str,
        model: &str,
    ) -> CancellationToken {
        let created = now();
        let admission_id = format!("adm_{}", uuid_hex());
        let mut inner = self.lock();
        let generation = {
            let entry = inner.generations.entry(session_id.to_owned()).or_insert(0);
            *entry += 1;
            *entry
        };
        let status = fields([
            ("object", json!("hermes.run")),
            ("run_id", json!(run_id)),
            ("status", json!("queued")),
            ("updated_at", json!(created)),
            ("created_at", json!(created)),
            ("session_id", json!(session_id)),
            ("model", json!(model)),
            ("admission_id", json!(admission_id)),
            ("execution_generation", json!(generation)),
        ]);
        let mut run = Run::new(Arc::clone(owner), status);
        run.admission_id = admission_id;
        run.execution_generation = generation;
        run.session_id = session_id.to_owned();
        let cancel = run.cancel.clone();
        if let Some(durable) = &self.durable {
            run.persist = Some(durable.writes.clone());
            let _ = durable.writes.send(Write::Reserve(
                owner.to_string(),
                run_id.to_owned(),
                Value::Object(run.status.clone()),
            ));
        }
        inner.insert(run_id, run);
        cancel
    }

    /// Back to `running` unless the run is stopping or settled.
    pub(super) fn mark_running(&self, run_id: &str) {
        if let Some(run) = self.lock().runs.get_mut(run_id)
            && !run.settled()
        {
            run.set_status("running", Map::new());
        }
    }

    /// Publish one event; anything but a delta is also the status's `last_event`.
    pub(super) fn emit(&self, run_id: &str, event: Value) {
        let mut inner = self.lock();
        let Some(run) = inner.runs.get_mut(run_id) else {
            return;
        };
        if let Some(name) = event["event"].as_str().filter(|name| {
            !matches!(
                *name,
                "message.delta" | "assistant.delta" | "reasoning.delta"
            )
        }) {
            let name = name.to_owned();
            run.status.insert("last_event".to_owned(), json!(name));
            run.status.insert("updated_at".to_owned(), json!(now()));
        }
        run.push(Some(event));
    }

    /// Publish one named event through the keyed `/v1/runs` event shape.
    pub(super) fn emit_named(&self, run_id: &str, name: &str, fields: Map<String, Value>) {
        self.emit(run_id, run_event(run_id, name, fields));
    }

    /// An approval prompt parks the run until it is answered.
    pub(super) fn waiting_for_approval(&self, run_id: &str, event: Value) {
        if let Some(run) = self.lock().runs.get_mut(run_id)
            && !run.settled()
        {
            run.set_status(
                "waiting_for_approval",
                fields([
                    ("last_event", json!("approval.request")),
                    ("approval", event.clone()),
                ]),
            );
            run.push(Some(event));
        }
    }

    /// Upstream `_mark_run_event` for an answered approval.
    pub(super) fn approval_responded(&self, run_id: &str, response: &Value) {
        let mut inner = self.lock();
        let Some(run) = inner.runs.get_mut(run_id) else {
            return;
        };
        if !run.settled() {
            run.set_status(
                "running",
                fields([("last_event", json!("approval.responded"))]),
            );
        }
        let mut extra = Map::new();
        for key in ["choice", "request_id", "resolved"] {
            if let Some(value) = response.get(key) {
                extra.insert(key.to_owned(), value.clone());
            }
        }
        run.push(Some(run_event(run_id, "approval.responded", extra)));
    }

    /// Publish the terminal event and status, then close the stream.
    pub(super) fn finish(&self, run_id: &str, status: &str, terminal: Map<String, Value>) {
        let event_name = format!("run.{status}");
        let mut inner = self.lock();
        let Some(run) = inner.runs.get_mut(run_id).filter(|run| !run.finished()) else {
            return;
        };
        let mut terminal = terminal;
        // Undelivered steer text rides on the terminal event and status for client replay.
        if let Some(pending) = run.steer.drain() {
            terminal.insert("pending_steer".to_owned(), json!(pending));
        }
        let mut status_fields = terminal.clone();
        status_fields.insert("last_event".to_owned(), json!(event_name));
        run.set_status(status, status_fields);
        run.push(Some(run_event(run_id, &event_name, terminal)));
        run.push(None);
    }

    /// Upstream `_mark_shutdown_interrupted_runs`: every unfinished run settles as
    /// `interrupted`, its stream closes, and the durable record is flushed before the
    /// process exits.
    pub(super) async fn interrupt_all(&self) {
        {
            let mut inner = self.lock();
            for (run_id, run) in &mut inner.runs {
                if run.finished() || run.hydrated {
                    continue;
                }
                let mut terminal = terminal_fields("interrupted");
                terminal.insert("interrupted".to_owned(), json!(true));
                terminal.insert(
                    "error".to_owned(),
                    json!("Gateway shutdown interrupted the run."),
                );
                let mut status_fields = terminal.clone();
                status_fields.insert("last_event".to_owned(), json!("run.interrupted"));
                run.set_status("interrupted", status_fields);
                run.push(Some(run_event(run_id, "run.interrupted", terminal)));
                run.push(None);
                run.cancel.cancel();
            }
        }
        self.flush().await;
    }

    /// Wait for every queued durable status write to land.
    pub(super) async fn flush(&self) {
        let Some(durable) = &self.durable else {
            return;
        };
        let (done, landed) = channel();
        if durable.writes.send(Write::Flush(done)).is_ok() {
            let _ = tokio::task::spawn_blocking(move || landed.recv()).await;
        }
    }

    fn owned_status(&self, run_id: &str, owner: &str) -> Option<Value> {
        self.lock()
            .runs
            .get(run_id)
            .filter(|run| run.owner.as_ref() == owner)
            .map(|run| Value::Object(run.status.clone()))
    }

    fn subscribe(&self, run_id: &str, owner: &str) -> Option<watch::Receiver<u64>> {
        self.lock()
            .runs
            .get(run_id)
            .filter(|run| run.owner.as_ref() == owner && (!run.hydrated || !run.backlog.is_empty()))
            .map(|run| run.version.subscribe())
    }

    fn next_after(&self, run_id: &str, last_seq: i64) -> Next {
        let inner = self.lock();
        let Some(run) = inner.runs.get(run_id) else {
            return Next::Closed;
        };
        let oldest = run.backlog.front().map_or(0, |(seq, _)| *seq);
        let found = run
            .backlog
            .iter()
            .find(|(seq, _)| i64::try_from(*seq).is_ok_and(|seq| seq > last_seq));
        match found {
            Some((seq, event)) => Next::Event {
                seq: *seq,
                event: event.clone(),
                oldest,
            },
            None if run.terminal => Next::Closed,
            None => Next::Waiting,
        }
    }

    /// Upstream `_handle_stop_run` for a run owned by this process. A hydrated run's turn belongs
    /// to another process, so it is not active here and must not be marked stopping.
    fn stop(&self, run_id: &str, owner: &str) -> Stop {
        let mut inner = self.lock();
        let Some(run) = inner
            .runs
            .get_mut(run_id)
            .filter(|run| run.owner.as_ref() == owner)
        else {
            return Stop::NotFound;
        };
        let current = run.status.get("status").and_then(Value::as_str);
        if current.is_some_and(|status| TERMINAL.contains(&status)) {
            return Stop::Settled(Value::Object(run.status.clone()));
        }
        if run.hydrated {
            return Stop::NotActive;
        }
        run.set_status("stopping", fields([("last_event", json!("run.stopping"))]));
        run.cancel.cancel();
        Stop::Stopping(json!({"run_id": run_id, "status": "stopping"}))
    }
}

/// Holds one chat-completions turn against `max_concurrent_runs` until dropped.
pub(super) struct TurnSlot {
    registry: Arc<RunRegistry>,
}

impl Drop for TurnSlot {
    fn drop(&mut self) {
        let mut inner = self.registry.lock();
        inner.turns = inner.turns.saturating_sub(1);
    }
}

/// The outcome of a stop request.
enum Stop {
    NotFound,
    /// The run exists durably but no live turn is owned by this process.
    NotActive,
    Settled(Value),
    Stopping(Value),
}

/// Why a steer was not queued.
enum Steer {
    NotFound,
    /// The run is not `running` (queued, parked on approval, stopping or settled).
    Refused,
    Queued,
}

impl RunRegistry {
    fn steer_queue(&self, run_id: &str) -> Option<SteerQueue> {
        self.lock().runs.get(run_id).map(|run| run.steer.clone())
    }

    fn steerable(&self, run_id: &str, owner: &str) -> Steer {
        match self.lock().runs.get(run_id) {
            Some(run) if run.owner.as_ref() == owner => {
                if run.hydrated {
                    Steer::Refused
                } else if run.status.get("status").and_then(Value::as_str) == Some("running") {
                    Steer::Queued
                } else {
                    Steer::Refused
                }
            }
            _ => Steer::NotFound,
        }
    }

    /// Upstream `agent.steer` plus `_mark_run_event(.., "run.steered", accepted=True)`.
    fn steer(&self, run_id: &str, owner: &str, text: &str) -> Steer {
        let mut inner = self.lock();
        let Some(run) = inner
            .runs
            .get_mut(run_id)
            .filter(|run| run.owner.as_ref() == owner)
        else {
            return Steer::NotFound;
        };
        if run.hydrated
            || run.status.get("status").and_then(Value::as_str) != Some("running")
            || !run.steer.push(text)
        {
            return Steer::Refused;
        }
        run.set_status("running", fields([("last_event", json!("run.steered"))]));
        run.push(Some(run_event(
            run_id,
            "run.steered",
            fields([("accepted", json!(true))]),
        )));
        Steer::Queued
    }

    pub(super) fn owns(&self, run_id: &str, owner: &str) -> bool {
        self.lock()
            .runs
            .get(run_id)
            .is_some_and(|run| run.owner.as_ref() == owner)
    }

    /// Execution generation for one owned run, when the run carries authority identity.
    pub(super) fn execution_generation(&self, run_id: &str, owner: &str) -> Option<i64> {
        self.lock()
            .runs
            .get(run_id)
            .filter(|run| run.owner.as_ref() == owner && run.execution_generation >= 1)
            .map(|run| run.execution_generation)
    }

    /// Test/authority seam: mark one owned non-terminal run's outcome unknown after a lost
    /// owner epoch. The HTTP endpoint then resolves it exactly once by admission/generation.
    #[allow(dead_code)]
    pub(super) fn mark_unknown(&self, run_id: &str, owner: &str) -> bool {
        let mut inner = self.lock();
        let Some(run) = inner
            .runs
            .get_mut(run_id)
            .filter(|run| run.owner.as_ref() == owner && !run.finished())
        else {
            return false;
        };
        run.unknown = true;
        run.set_status(
            "unknown",
            fields([
                ("last_event", json!("run.unknown")),
                ("unknown_execution", json!(true)),
            ]),
        );
        true
    }

    /// Committed resolve-unknown receipt, when the run is (or was) unknown.
    pub(super) fn unresolved_unknown(&self, run_id: &str, owner: &str) -> Option<bool> {
        let inner = self.lock();
        let run = inner
            .runs
            .get(run_id)
            .filter(|run| run.owner.as_ref() == owner)?;
        Some(run.unknown || run.resolution.is_some())
    }

    /// Resolve one exact unknown admission. Returns the committed receipt (idempotent on retry),
    /// `None` when the run is not unknown, or an authority refusal code.
    pub(super) fn resolve_unknown(
        &self,
        run_id: &str,
        owner: &str,
        admission_id: &str,
        execution_generation: i64,
    ) -> Result<Option<Value>, &'static str> {
        let mut inner = self.lock();
        let Some(run) = inner
            .runs
            .get_mut(run_id)
            .filter(|run| run.owner.as_ref() == owner)
        else {
            return Ok(None);
        };
        if let Some(receipt) = &run.resolution {
            return Ok(Some(receipt.clone()));
        }
        if !run.unknown {
            return Ok(None);
        }
        if run.admission_id != admission_id {
            return Err("not_found");
        }
        if run.execution_generation != execution_generation {
            return Err("stale_generation");
        }
        let receipt = json!({
            "run_id": run_id,
            "admission_id": run.admission_id,
            "status": "terminal",
            "outcome": "interrupted",
        });
        let mut terminal = terminal_fields("interrupted");
        terminal.insert("interrupted".to_owned(), json!(true));
        terminal.insert(
            "error".to_owned(),
            json!("The lost turn was acknowledged as interrupted."),
        );
        terminal.insert("admission_id".to_owned(), json!(run.admission_id));
        terminal.insert(
            "execution_generation".to_owned(),
            json!(run.execution_generation),
        );
        run.unknown = false;
        run.resolution = Some(receipt.clone());
        run.set_status("cancelled", terminal.clone());
        run.push(Some(run_event(run_id, "run.cancelled", terminal)));
        run.push(None);
        Ok(Some(receipt))
    }
}

fn run_not_found(run_id: &str) -> Response {
    openai_error(
        StatusCode::NOT_FOUND,
        &format!("Run not found: {run_id}"),
        Some("run_not_found"),
    )
}

/// `GET /v1/runs/{run_id}`.
pub(super) async fn status(
    State(state): State<GatewayState>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let owner = match super::rooms::authorize_run_request(
        &state,
        &headers,
        Some("status"),
        &Method::GET,
        &uri,
    ) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    state.runs.hydrate(&run_id, &owner).await;
    match state.runs.owned_status(&run_id, &owner) {
        Some(status) => Json(status).into_response(),
        None => run_not_found(&run_id),
    }
}

/// `POST /v1/runs/{run_id}/stop`.
pub(super) async fn stop(
    State(state): State<GatewayState>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let owner = match super::rooms::authorize_run_request(
        &state,
        &headers,
        Some("stop"),
        &Method::POST,
        &uri,
    ) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    state.runs.hydrate(&run_id, &owner).await;
    match state.runs.stop(&run_id, &owner) {
        Stop::NotFound => run_not_found(&run_id),
        Stop::NotActive => openai_error(
            StatusCode::CONFLICT,
            &format!("Run is not active in this gateway process: {run_id}"),
            Some("run_not_active"),
        ),
        Stop::Settled(body) | Stop::Stopping(body) => Json(body).into_response(),
    }
}

fn json_object(body: &Bytes) -> Result<Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(openai_error(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
            None,
        )),
        Err(_) => Err(openai_error(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
            None,
        )),
    }
}

/// `POST /v1/runs/{run_id}/steer`: inject guidance into a running turn.
pub(super) async fn steer(
    State(state): State<GatewayState>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let owner =
        match super::rooms::authorize_run_request(&state, &headers, None, &Method::POST, &uri) {
            Ok(owner) => owner,
            Err(response) => return response,
        };
    let owner = owner.as_str();
    state.runs.hydrate(&run_id, owner).await;
    let refused = || {
        openai_error(
            StatusCode::CONFLICT,
            &format!("Run is not currently accepting steer input: {run_id}"),
            Some("run_not_accepting_steer"),
        )
    };
    match state.runs.steerable(&run_id, owner) {
        Steer::NotFound => return run_not_found(&run_id),
        Steer::Refused => return refused(),
        Steer::Queued => {}
    }
    let body = match json_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let raw = ["input", "message", "text"]
        .iter()
        .filter_map(|key| body.get(*key))
        .find(|value| truthy(Some(value)))
        .cloned()
        .unwrap_or(Value::Null);
    let text = normalize_chat_content(&raw, 0);
    let text = text.trim();
    if text.is_empty() {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "Missing non-empty steer text; expected 'input', 'message', or 'text'.",
            Some("invalid_steer_input"),
        );
    }
    match state.runs.steer(&run_id, owner, text) {
        Steer::NotFound => run_not_found(&run_id),
        Steer::Refused => refused(),
        Steer::Queued => {
            Json(json!({"object": "hermes.run.steer", "run_id": run_id, "accepted": true}))
                .into_response()
        }
    }
}

/// Upstream `store_error_response` for the `not_found` refusal `respond_run` and
/// `resolve_unknown_run` raise when no session authority owns the run.
fn authority_not_found() -> Response {
    openai_error(StatusCode::CONFLICT, "not_found", Some("not_found"))
}

/// `POST /v1/runs/{run_id}/resolve-unknown`: acknowledge one lost owner epoch by exact
/// admission identity and execution generation. A normal/settled run keeps the documented
/// `409 not_found`; an unknown run resolves once and replays its committed receipt.
pub(super) async fn resolve_unknown(
    State(state): State<GatewayState>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let owner = match super::rooms::authorize_run_request(
        &state,
        &headers,
        Some("stop"),
        &Method::POST,
        &uri,
    ) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    state.runs.hydrate(&run_id, &owner).await;
    if !state.runs.owns(&run_id, &owner) {
        return run_not_found(&run_id);
    }
    if state.runs.unresolved_unknown(&run_id, &owner) != Some(true) {
        return authority_not_found();
    }
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&body) else {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_params",
            Some("invalid_params"),
        );
    };
    let keys: Vec<&str> = map.keys().map(String::as_str).collect();
    let admission_id = map.get("admission_id").and_then(Value::as_str);
    let generation = map
        .get("execution_generation")
        .and_then(Value::as_i64)
        .filter(|_| {
            !map.get("execution_generation")
                .is_some_and(Value::is_boolean)
        });
    let (Some(admission_id), Some(generation)) = (admission_id, generation) else {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_params",
            Some("invalid_params"),
        );
    };
    if keys.len() != 2
        || !map.contains_key("admission_id")
        || !map.contains_key("execution_generation")
    {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_params",
            Some("invalid_params"),
        );
    }
    match state
        .runs
        .resolve_unknown(&run_id, &owner, admission_id, generation)
    {
        Ok(Some(receipt)) => Json(receipt).into_response(),
        Ok(None) => authority_not_found(),
        Err("stale_generation") => openai_error(
            StatusCode::CONFLICT,
            "stale_generation",
            Some("stale_generation"),
        ),
        Err(reason) => openai_error(StatusCode::CONFLICT, reason, Some(reason)),
    }
}

#[derive(Deserialize)]
pub(super) struct EventsQuery {
    last_seq: Option<String>,
}

struct EventStream {
    registry: Arc<RunRegistry>,
    run_id: String,
    version: watch::Receiver<u64>,
    last_seq: i64,
    /// The raw resume cursor, echoed as `requested_seq` on a truncated replay.
    requested: Option<i64>,
    opened: bool,
    checked_gap: bool,
    done: bool,
}

impl EventStream {
    async fn next_event(&mut self) -> Option<Event> {
        if !self.opened {
            self.opened = true;
            return Some(Event::default().comment("open"));
        }
        loop {
            if self.done {
                return None;
            }
            // Mark the current version seen so a later push wakes `changed`.
            self.version.borrow_and_update();
            match self.registry.next_after(&self.run_id, self.last_seq) {
                Next::Closed => {
                    self.done = true;
                    return Some(Event::default().comment("stream closed"));
                }
                Next::Waiting => {
                    if self.version.changed().await.is_err() {
                        self.done = true;
                        return Some(Event::default().comment("stream closed"));
                    }
                }
                Next::Event { seq, event, oldest } => {
                    if !self.checked_gap {
                        self.checked_gap = true;
                        if i64::try_from(oldest).is_ok_and(|oldest| oldest > self.last_seq + 1) {
                            let mut truncation = fields([("oldest_retained_seq", json!(oldest))]);
                            if let Some(requested) = self.requested {
                                truncation.insert("requested_seq".to_owned(), json!(requested));
                            }
                            return Some(Event::default().data(
                                run_event(&self.run_id, "replay.truncated", truncation).to_string(),
                            ));
                        }
                    }
                    let Some(mut event) = event else {
                        self.done = true;
                        return Some(Event::default().comment("stream closed"));
                    };
                    self.last_seq = i64::try_from(seq).unwrap_or(i64::MAX);
                    event["seq"] = json!(seq);
                    return Some(Event::default().id(seq.to_string()).data(event.to_string()));
                }
            }
        }
    }
}

/// `GET /v1/runs/{run_id}/events`.
pub(super) async fn events(
    State(state): State<GatewayState>,
    Path(run_id): Path<String>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let owner = match super::rooms::authorize_run_request(
        &state,
        &headers,
        Some("status"),
        &Method::GET,
        &uri,
    ) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    state.runs.hydrate(&run_id, &owner).await;
    let Some(version) = state.runs.subscribe(&run_id, &owner) else {
        return run_not_found(&run_id);
    };
    let raw = headers
        .get("Last-Event-ID")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or(query.last_seq);
    let requested = raw
        .as_deref()
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .map(|seq| seq.max(-1));
    let stream = EventStream {
        registry: Arc::clone(&state.runs),
        run_id,
        version,
        last_seq: requested.unwrap_or(-1),
        requested: raw.is_some().then(|| requested.unwrap_or(-1)),
        opened: false,
        checked_gap: false,
        done: false,
    };
    let body = stream::unfold(stream, |mut stream| async move {
        stream
            .next_event()
            .await
            .map(|event| (Ok::<_, Infallible>(event), stream))
    });
    let mut response = Sse::new(body)
        .keep_alive(KeepAlive::new().interval(KEEPALIVE).text("keepalive"))
        .into_response();
    let headers = response.headers_mut();
    headers.insert("Cache-Control", HeaderValue::from_static("no-cache"));
    headers.insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    response
}

/// Upstream `_run_user_message` over `input`.
fn user_message(input: &Value) -> Result<String, &'static str> {
    let empty = match input {
        Value::Null => true,
        Value::Bool(flag) => !flag,
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
    };
    if empty {
        return Err("Missing 'input' field");
    }
    let message = match input {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .last()
            .and_then(|item| item.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    };
    if message.is_empty() {
        return Err("No user message found in input");
    }
    Ok(message)
}

/// Upstream `_resolve_conversation_history` minus the response-store chain:
/// `conversation_history` wins over the earlier `input` messages.
fn history(body: &Value, input: &Value) -> Result<Vec<Message>, String> {
    let mut entries: Vec<(String, String)> = Vec::new();
    match body.get("conversation_history") {
        Some(Value::Null) | None => {}
        Some(Value::Array(items)) if items.is_empty() => {}
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                let (Some(role), Some(content)) = (item.get("role"), item.get("content")) else {
                    return Err(format!(
                        "conversation_history[{index}] must have 'role' and 'content' fields"
                    ));
                };
                entries.push((display(role), display(content)));
            }
        }
        Some(Value::String(text)) if text.is_empty() => {}
        Some(Value::Bool(false)) => {}
        Some(_) => {
            return Err("'conversation_history' must be an array of message objects".to_owned());
        }
    }
    if entries.is_empty()
        && let Some(items) = input.as_array().filter(|items| items.len() > 1)
    {
        for item in &items[..items.len() - 1] {
            let role = item.get("role").and_then(Value::as_str).unwrap_or("");
            let content = match item.get("content") {
                Some(Value::Array(parts)) => parts
                    .iter()
                    .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                    .map(|part| part.get("text").and_then(Value::as_str).unwrap_or(""))
                    .collect::<Vec<_>>()
                    .join(" "),
                Some(Value::String(text)) => text.clone(),
                _ => String::new(),
            };
            if !role.is_empty() && !content.is_empty() {
                entries.push((role.to_owned(), content));
            }
        }
    }
    Ok(entries
        .into_iter()
        .filter_map(|(role, content)| match role.as_str() {
            "user" => Some(Message::User { content }),
            "assistant" => Some(Message::Assistant {
                reasoning: Vec::new(),
                content,
            }),
            _ => None,
        })
        .collect())
}

fn display(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn fingerprint(body: &Value, session_key: Option<&HeaderValue>) -> String {
    let key = session_key
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let digest = Sha256::digest(json!({"body": body, "gateway_session_key": key}).to_string());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn accepted(
    run_id: &str,
    status: &str,
    session_key: Option<HeaderValue>,
    replayed: bool,
) -> Response {
    let mut response = (
        StatusCode::ACCEPTED,
        Json(json!({"run_id": run_id, "status": status, "replayed": replayed})),
    )
        .into_response();
    if replayed {
        response
            .headers_mut()
            .insert("Idempotency-Replayed", HeaderValue::from_static("true"));
    }
    echo_session_key(&mut response, session_key);
    response
}

/// `POST /v1/runs`.
pub(super) async fn create(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let owner = match super::rooms::authorize_run(&state, &headers, Some("dispatch")) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    if let Some(response) = super::drain_refusal(&state.profile_root) {
        return response;
    }
    let owner: Arc<str> = Arc::from(owner);
    let session_key = match session_key_header(&headers) {
        Ok(key) => key,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, message, None),
    };
    let body = match serde_json::from_slice::<Value>(&body) {
        Ok(body) if body.is_object() => body,
        _ => return openai_error(StatusCode::BAD_REQUEST, "Invalid JSON", None),
    };
    let body = match super::rooms::normalize_run_dispatch(&state, &headers, body).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let idempotency_key = headers
        .get("Idempotency-Key")
        .map(|value| String::from_utf8_lossy(value.as_bytes()).trim().to_owned())
        .unwrap_or_default();
    if idempotency_key.len() > 255 || idempotency_key.chars().any(|ch| !('!'..='~').contains(&ch)) {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "Idempotency-Key must be 1-255 visible ASCII characters",
            Some("invalid_idempotency_key"),
        );
    }
    let input = body.get("input").unwrap_or(&Value::Null);
    let user_message = match user_message(input) {
        Ok(message) => message,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, message, None),
    };
    if body
        .get("author")
        .is_some_and(|author| !author.is_null() && !author.is_object())
    {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "author must be an object",
            Some("invalid_author"),
        );
    }
    let history = match history(&body, input) {
        Ok(history) => history,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message, None),
    };
    let instructions = body
        .get("instructions")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let run_id = format!("run_{}", uuid_hex());
    let session_id = match body.get("session_id").filter(|value| !value.is_null()) {
        Some(Value::String(text)) if !text.trim().is_empty() => {
            match validate_session_id(text.trim()) {
                Ok(id) => id,
                Err(message) => return openai_error(StatusCode::BAD_REQUEST, message, None),
            }
        }
        Some(Value::String(_)) | None => run_id
            .parse()
            .expect("generated run IDs are valid session IDs"),
        Some(_) => return openai_error(StatusCode::BAD_REQUEST, "Invalid session ID", None),
    };
    let requested_model = body.get("model").and_then(Value::as_str).map(str::to_owned);
    let model = requested_model
        .clone()
        .unwrap_or_else(|| state.model_name.to_string());
    let key = (!idempotency_key.is_empty()).then(|| {
        (
            idempotency_key.as_str(),
            fingerprint(&body, session_key.as_ref()),
        )
    });
    let cancel = match state
        .runs
        .admit(&owner, &run_id, session_id.as_str(), &model, key)
        .await
    {
        Admission::Created(cancel) => cancel,
        Admission::Conflict => {
            return openai_error(
                StatusCode::CONFLICT,
                "Idempotency-Key was already used with a different request payload",
                Some("idempotency_key_conflict"),
            );
        }
        Admission::Limited(limit) => return limited(limit),
        Admission::Unavailable => {
            return openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Run idempotency storage is unavailable",
                Some("store_unavailable"),
            );
        }
        Admission::Replay(original, status) => {
            let current = status["status"].as_str().unwrap_or("queued");
            return accepted(&original, current, session_key, true);
        }
    };
    state.approvals.register(&run_id, &owner);
    let turn = ChatTurn {
        system_prompt: instructions,
        history,
        user_message,
        first_user: String::new(),
    };
    tokio::spawn(execute(
        state,
        run_id.clone(),
        RequestedSession::Named(session_id),
        turn,
        cancel,
        requested_model,
    ));
    accepted(&run_id, "started", session_key, false)
}

/// Upstream `_concurrency_limited_response`: 429 with `Retry-After: 1`.
pub(super) fn limited(limit: usize) -> Response {
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({"error": {
            "message": format!("Too many concurrent runs (max {limit})"),
            "type": "rate_limit_error",
            "param": null,
            "code": "rate_limit_exceeded",
        }})),
    )
        .into_response();
    response
        .headers_mut()
        .insert("Retry-After", HeaderValue::from_static("1"));
    response
}

fn uuid_hex() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn usage_payload(usage: TokenUsage) -> Value {
    let input = usage.input_tokens;
    let total = input
        .saturating_add(usage.output_tokens)
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens);
    json!({
        "input_tokens": input,
        "output_tokens": usage.output_tokens,
        "total_tokens": total,
        "cache_read_tokens": usage.cache_read_tokens,
        "cache_write_tokens": usage.cache_write_tokens,
    })
}

/// Upstream `terminal_run_status` wire fields.
fn terminal_fields(status: &str) -> Map<String, Value> {
    fields([
        ("completed", json!(status == "completed")),
        ("partial", json!(false)),
        ("interrupted", json!(status == "cancelled")),
    ])
}

/// Drive one admitted run, publish its events and terminal status.
async fn execute(
    state: GatewayState,
    run_id: String,
    session: RequestedSession,
    turn: ChatTurn,
    cancel: CancellationToken,
    requested_model: Option<String>,
) {
    let runs = Arc::clone(&state.runs);
    let _approvals = RunGuard {
        registry: Arc::clone(&state.approvals),
        run_id: run_id.clone(),
    };
    if cancel.is_cancelled() {
        runs.finish(&run_id, "cancelled", terminal_fields("cancelled"));
        return;
    }
    runs.mark_running(&run_id);
    let (prompts, mut approval_events) = mpsc::unbounded_channel();
    let setup = StreamSetup {
        registry: Arc::clone(&state.approvals),
        clarify: Arc::clone(&state.clarify),
        run_id: run_id.clone(),
        events: prompts,
    };
    let mut prepared = match prepare_gateway_turn_with_surfaces(
        &state.profile_root,
        &state.processes,
        &state.reviews,
        state.memory_turn_context(),
        session,
        Some(setup),
        &turn,
        super::API_SERVER_PLATFORM,
        None,
        super::TurnSurfaces {
            subagents: Some(Arc::clone(&state.subagents)),
            ..Default::default()
        },
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(error) => {
            prepare_failed(&runs, &run_id, &error);
            return;
        }
    };
    let calls = Arc::clone(&prepared.tools.calls);
    let results = Arc::clone(&prepared.tools.results);
    let served_model = prepared.model_name.clone();
    let model_calls = prepared.max_model_calls;
    let show_reasoning = prepared.show_reasoning;
    let policy = super::gateway_reliability_policy(&prepared.profile_root);
    let (sender, mut receiver) = mpsc::channel(16);
    let task_cancel = cancel.clone();
    let content = turn.user_message;
    let steer = runs.steer_queue(&run_id).unwrap_or_default();
    let task = tokio::spawn(async move {
        let content = prepared.input_text(&content);
        let result = run_turn_steered_with_policy(
            &mut prepared.session,
            &mut prepared.model,
            &prepared.tools,
            TurnInput::New(content),
            sender,
            task_cancel,
            TurnLimits {
                max_model_calls: prepared.max_model_calls,
                timeout: TURN_TIMEOUT,
                compaction: Some(prepared.compaction.clone()),
                max_input_tokens: None,
            },
            Some(&steer),
            policy,
        )
        .await;
        if result.is_ok() {
            prepared.review_after_turn().await;
        }
        result
    });
    let mut usage = TokenUsage::default();
    let mut started: HashMap<String, Instant> = HashMap::new();
    loop {
        let received = tokio::select! {
            event = receiver.recv() => event,
            Some(prompt) = approval_events.recv() => {
                let name = prompt
                    .get("event")
                    .and_then(Value::as_str)
                    .unwrap_or("approval.request");
                if name == "clarify.request" {
                    runs.emit(
                        &run_id,
                        run_event(
                            &run_id,
                            "clarify.request",
                            fields([("clarify", prompt)]),
                        ),
                    );
                } else {
                    runs.waiting_for_approval(&run_id, prompt);
                }
                continue;
            }
        };
        let Some(event) = received else { break };
        let call = |id: &str| calls.lock().ok().and_then(|calls| calls.get(id).cloned());
        match event {
            TurnEvent::Text { delta } if !delta.is_empty() => {
                runs.emit(
                    &run_id,
                    run_event(&run_id, "message.delta", fields([("delta", json!(delta))])),
                );
            }
            TurnEvent::Reasoning { delta } if show_reasoning && !delta.is_empty() => {
                runs.emit(
                    &run_id,
                    run_event(&run_id, "reasoning.delta", fields([("text", json!(delta))])),
                );
            }
            TurnEvent::Reasoning { .. } => {}
            TurnEvent::Usage { counts } => usage = merge_usage(usage, counts),
            TurnEvent::ToolStarted { id, name } => {
                // Underscore tools stay off the wire, as in the chat stream.
                if name.starts_with('_') {
                    continue;
                }
                let arguments = call(&id).map_or(Value::Null, |call| call.arguments);
                let preview = tool_progress::preview(&name, &arguments).unwrap_or_default();
                started.insert(id.clone(), Instant::now());
                // The turn is past any prompt once its next tool runs.
                runs.mark_running(&run_id);
                runs.emit(
                    &run_id,
                    run_event(
                        &run_id,
                        "tool.started",
                        fields([
                            ("tool", json!(name)),
                            ("preview", json!(preview)),
                            ("tool_call_id", json!(id)),
                        ]),
                    ),
                );
            }
            TurnEvent::ToolFinished { id } | TurnEvent::ToolBlocked { id } => {
                let Some(began) = started.remove(&id) else {
                    continue;
                };
                let name = call(&id).map(|call| call.name).unwrap_or_default();
                let result = results
                    .lock()
                    .ok()
                    .and_then(|mut results| results.remove(&id));
                let failed = result
                    .as_deref()
                    .is_some_and(|result| is_failure(&name, result));
                let preview = result
                    .as_deref()
                    .map(tool_result_preview)
                    .unwrap_or_default();
                let duration = (began.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
                runs.emit(
                    &run_id,
                    run_event(
                        &run_id,
                        "tool.completed",
                        fields([
                            ("tool", json!(name)),
                            ("duration", json!(duration)),
                            ("error", json!(failed)),
                            ("tool_call_id", json!(id)),
                            ("preview", json!(preview)),
                        ]),
                    ),
                );
            }
            _ => {}
        }
    }
    match task.await {
        Ok(Ok(committed)) => {
            let mut done = terminal_fields("completed");
            done.insert("output".to_owned(), json!(committed.response));
            done.insert("usage".to_owned(), usage_payload(usage));
            done.insert(
                "runtime".to_owned(),
                runtime_metadata(&served_model, requested_model.as_deref()),
            );
            runs.finish(&run_id, "completed", done);
        }
        Ok(Err(TurnError::Cancelled)) => {
            runs.finish(&run_id, "cancelled", terminal_fields("cancelled"));
        }
        // Upstream's non-finished results carry `turn_exit_reason` and no `error`.
        Ok(Err(TurnError::Budget)) => {
            let mut failed = terminal_fields("failed");
            failed.insert(
                "turn_exit_reason".to_owned(),
                json!(format!(
                    "max_iterations_reached({model_calls}/{model_calls})"
                )),
            );
            runs.finish(&run_id, "failed", failed);
        }
        Ok(Err(TurnError::Empty)) => {
            let mut failed = terminal_fields("failed");
            failed.insert(
                "turn_exit_reason".to_owned(),
                json!("empty_response_exhausted"),
            );
            runs.finish(&run_id, "failed", failed);
        }
        _ => fail(&runs, &run_id, "The configured model request failed"),
    }
}

/// Upstream `_sanitize_runtime_metadata`; the provider is not known to this port.
fn runtime_metadata(served: &str, requested: Option<&str>) -> Value {
    let mut runtime = fields([
        ("provider", json!("")),
        ("model", json!(served)),
        (
            "route_source",
            json!(if requested.is_some() {
                "raw_request"
            } else {
                "global"
            }),
        ),
    ]);
    if let Some(model) = requested {
        runtime.insert(
            "requested".to_owned(),
            json!({"provider": "", "model": model}),
        );
    }
    Value::Object(runtime)
}

/// Redact a block of text line by line, covering whole private-key blocks.
fn redact_text(text: &str) -> String {
    let mut blocks = PrivateKeyBlocks::default();
    let mut lines = Vec::new();
    for line in text.split('\n') {
        match blocks.observe(line) {
            KeyLine::Ordinary => lines.push(hermes_tools::redact::file_line(line).into_owned()),
            KeyLine::Beginning => lines.push(PRIVATE_KEY_MARKER.to_owned()),
            KeyLine::Covered => {}
        }
    }
    lines.join("\n")
}

/// Upstream `_tool_completed_preview`: redacted first, then cut so a secret's prefix
/// never survives truncation.
pub(super) fn tool_result_preview(result: &str) -> String {
    let redacted = redact_text(result);
    if redacted.chars().count() <= TOOL_PREVIEW_MAX_CHARS {
        return redacted;
    }
    let mut preview: String = redacted.chars().take(TOOL_PREVIEW_MAX_CHARS - 3).collect();
    preview.push_str("...");
    preview
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// The JSON-shape part of upstream `_detect_tool_failure`.
pub(super) fn is_failure(tool: &str, result: &str) -> bool {
    let Ok(Value::Object(data)) = serde_json::from_str::<Value>(result) else {
        return false;
    };
    if truthy(data.get("user_summary")) {
        return true;
    }
    if tool == "terminal" {
        return data
            .get("exit_code")
            .is_some_and(|code| !code.is_null() && code.as_f64() != Some(0.0));
    }
    let failed = data.get("success") == Some(&Value::Bool(false));
    let error = if truthy(data.get("error")) {
        data.get("error")
    } else {
        data.get("message")
    };
    truthy(error) && (failed || data.contains_key("error"))
}

fn prepare_failed(runs: &RunRegistry, run_id: &str, error: &anyhow::Error) {
    fail(runs, run_id, &redact_text(&format!("{error:#}")));
}

fn fail(runs: &RunRegistry, run_id: &str, message: &str) {
    let mut failed = terminal_fields("failed");
    failed.insert("error".to_owned(), json!(message));
    runs.finish(run_id, "failed", failed);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Map, json};

    use super::{Run, RunRegistry, Steer, Stop, is_failure, tool_result_preview};

    #[test]
    fn hydrated_runs_refuse_stop_and_steer() {
        let registry = RunRegistry::with_limit(0);
        let owner: Arc<str> = Arc::from("scope");
        let mut run = Run::new(Arc::clone(&owner), Map::new());
        run.status.insert("status".to_owned(), json!("running"));
        run.hydrated = true;
        registry.lock().insert("r", run);

        assert!(matches!(registry.stop("r", &owner), Stop::NotActive));
        assert!(matches!(registry.steerable("r", &owner), Steer::Refused));
        assert!(matches!(registry.steer("r", &owner, "hi"), Steer::Refused));
        let status = registry.owned_status("r", &owner).unwrap();
        assert_eq!(status["status"], "running");
        assert_eq!(status.get("last_event"), None);
    }

    #[test]
    fn chat_turns_hold_the_shared_agent_work_cap_until_released() {
        let registry = Arc::new(RunRegistry::with_limit(1));
        let slot = registry.begin_turn().expect("first turn fits");
        assert!(registry.begin_turn().is_none());
        drop(slot);
        assert!(registry.begin_turn().is_some());
        let disabled = Arc::new(RunRegistry::with_limit(0));
        assert!(disabled.begin_turn().is_some());
    }

    #[test]
    fn failure_follows_the_top_level_json_shape() {
        assert!(is_failure("read_file", r#"{"error": "No such file"}"#));
        assert!(is_failure("x", r#"{"success": false, "message": "nope"}"#));
        assert!(is_failure("x", r#"{"user_summary": "Denied"}"#));
        assert!(is_failure("terminal", r#"{"exit_code": 2}"#));
        assert!(!is_failure(
            "terminal",
            r#"{"exit_code": 0, "error": null}"#
        ));
        assert!(!is_failure("x", r#"{"success": false}"#));
        assert!(!is_failure("x", r#"{"result": {"error": "nested"}}"#));
        assert!(!is_failure("x", "plain text"));
        assert!(!is_failure("x", r#"{"error": ""}"#));
    }

    #[test]
    fn previews_are_redacted_then_bounded() {
        let long = "a".repeat(600);
        let preview = tool_result_preview(&long);
        assert_eq!(preview.chars().count(), 500);
        assert!(preview.ends_with("..."));
        assert_eq!(tool_result_preview("short"), "short");
        let masked = tool_result_preview(
            &json!({"auth": "Authorization: Bearer sk-secretsecretsecretsecret1234"}).to_string(),
        );
        assert!(!masked.contains("secretsecretsecret"), "{masked}");
        let key = "-----BEGIN PRIVATE KEY-----\nMIIabc\n-----END PRIVATE KEY-----";
        assert!(!tool_result_preview(key).contains("MIIabc"));
    }
}
