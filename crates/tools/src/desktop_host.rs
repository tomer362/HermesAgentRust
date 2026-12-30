//! In-process desktop backend host bridge.
//!
//! Upstream `gateway/local_desktop_ui.py` and `tui_gateway/session_notifications.py` install
//! a per-turn renderer emitter and blocking request callbacks (`terminal.read`, `preview.read`,
//! `preview.act`, `window.read`, `theme.*`, `tour`, `setup_beat`) plus a process `on_close`
//! sink that emits `terminal.close`. [`DesktopHost`] is the Rust host seam: a renderer/event
//! loop drains outbound events and requests with [`DesktopHost::take_event`] /
//! [`DesktopHost::next_request`] and settles request ids with [`DesktopHost::answer`] or
//! [`DesktopHost::decline`]. [`DesktopHostBackend`] adapts it to the model-facing
//! [`DesktopBackend`] trait without sleeps or network calls.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::desktop_ui::{DesktopBackend, WorkspaceMove};

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq)]
pub struct HostEvent {
    pub event: String,
    pub payload: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HostRequest {
    pub id: String,
    pub method: String,
    pub payload: Value,
}

#[derive(Default)]
struct HostState {
    attached: bool,
    next_id: u64,
    events: VecDeque<HostEvent>,
    requests: VecDeque<HostRequest>,
    pending: HashSet<String>,
    answers: HashMap<String, Value>,
    declined: HashSet<String>,
}

#[derive(Clone)]
pub struct DesktopHost {
    state: Arc<(Mutex<HostState>, Condvar)>,
    timeout: Duration,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Default for DesktopHost {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopHost {
    pub fn new() -> Self {
        Self {
            state: Arc::new((Mutex::new(HostState::default()), Condvar::new())),
            timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            state: Arc::new((Mutex::new(HostState::default()), Condvar::new())),
            timeout,
        }
    }

    pub fn attach(&self) {
        let (mutex, condvar) = &*self.state;
        lock(mutex).attached = true;
        condvar.notify_all();
    }

    pub fn detach(&self) {
        let (mutex, condvar) = &*self.state;
        let mut state = lock(mutex);
        state.attached = false;
        state.pending.clear();
        state.requests.clear();
        state.answers.clear();
        state.declined.clear();
        condvar.notify_all();
    }

    pub fn is_attached(&self) -> bool {
        lock(&self.state.0).attached
    }

    pub fn emit(&self, event: &str, payload: Value) -> Result<bool, String> {
        if !self.is_attached() {
            return Ok(false);
        }
        let (mutex, condvar) = &*self.state;
        lock(mutex).events.push_back(HostEvent {
            event: event.to_owned(),
            payload,
        });
        condvar.notify_all();
        Ok(true)
    }

    /// Push a renderer request and wait for [`Self::answer`] / [`Self::decline`] until the
    /// configured timeout (`Ok(None)` when timed out or no renderer is attached).
    pub fn request(&self, method: &str, payload: Value) -> Result<Option<Value>, String> {
        if !self.is_attached() {
            return Ok(None);
        }
        let id = {
            let (mutex, condvar) = &*self.state;
            let mut state = lock(mutex);
            state.next_id = state.next_id.saturating_add(1);
            let id = format!("host-req-{}", state.next_id);
            state.requests.push_back(HostRequest {
                id: id.clone(),
                method: method.to_owned(),
                payload,
            });
            state.pending.insert(id.clone());
            condvar.notify_all();
            id
        };
        let deadline = Instant::now() + self.timeout;
        let (mutex, condvar) = &*self.state;
        let mut state = lock(mutex);
        loop {
            if let Some(answer) = state.answers.remove(&id) {
                state.pending.remove(&id);
                return Ok(Some(answer));
            }
            if state.declined.remove(&id) {
                state.pending.remove(&id);
                return Err(format!("renderer declined request {method}"));
            }
            if !state.pending.contains(&id) || !state.attached {
                return Ok(None);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                state.pending.remove(&id);
                state.requests.retain(|request| request.id != id);
                return Ok(None);
            };
            let (guard, wait) = condvar
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
            if wait.timed_out() {
                state.pending.remove(&id);
                state.requests.retain(|request| request.id != id);
                return Ok(None);
            }
        }
    }

    /// Renderer side: pop the next unfired event.
    pub fn take_event(&self) -> Option<HostEvent> {
        lock(&self.state.0).events.pop_front()
    }

    pub fn events(&self) -> Vec<HostEvent> {
        lock(&self.state.0).events.iter().cloned().collect()
    }

    /// Renderer side: pop the next outbound request.
    pub fn next_request(&self) -> Option<HostRequest> {
        lock(&self.state.0).requests.pop_front()
    }

    /// Renderer side: block until an outbound request is queued (used by host loops/tests).
    pub fn wait_for_request(&self, timeout: Duration) -> Option<HostRequest> {
        let deadline = Instant::now() + timeout;
        let (mutex, condvar) = &*self.state;
        let mut state = lock(mutex);
        loop {
            if let Some(request) = state.requests.pop_front() {
                return Some(request);
            }
            let remaining = deadline.checked_duration_since(Instant::now())?;
            let (guard, wait) = condvar
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
            if wait.timed_out() && state.requests.is_empty() {
                return None;
            }
        }
    }

    /// Renderer side: settle a pending request with a JSON result.
    pub fn answer(&self, id: &str, result: Value) -> bool {
        let (mutex, condvar) = &*self.state;
        let mut state = lock(mutex);
        if !state.pending.contains(id) {
            return false;
        }
        state.answers.insert(id.to_owned(), result);
        condvar.notify_all();
        true
    }

    /// Renderer side: settle a pending request with an explicit error/decline.
    pub fn decline(&self, id: &str) -> bool {
        let (mutex, condvar) = &*self.state;
        let mut state = lock(mutex);
        if !state.pending.contains(id) {
            return false;
        }
        state.declined.insert(id.to_owned());
        condvar.notify_all();
        true
    }

    pub fn pending_requests(&self) -> usize {
        lock(&self.state.0).pending.len()
    }

    /// Adapter for the model-facing desktop tools.
    pub fn backend(&self) -> Arc<dyn DesktopBackend> {
        Arc::new(DesktopHostBackend { host: self.clone() })
    }
}

/// [`DesktopBackend`] over a [`DesktopHost`].
pub struct DesktopHostBackend {
    host: DesktopHost,
}

impl DesktopHostBackend {
    pub fn new(host: DesktopHost) -> Self {
        Self { host }
    }

    pub fn host(&self) -> &DesktopHost {
        &self.host
    }
}

impl DesktopBackend for DesktopHostBackend {
    fn available(&self) -> bool {
        self.host.is_attached()
    }

    fn request(&self, method: &str, payload: Value) -> Result<Option<Value>, String> {
        self.host.request(method, payload)
    }

    fn emit(&self, event: &str, payload: Value) -> Result<bool, String> {
        self.host.emit(event, payload)
    }

    fn move_workspace(
        &self,
        task_id: &str,
        path: &str,
        name: &str,
    ) -> Result<WorkspaceMove, String> {
        let answer = self.host.request(
            "workspace.move",
            json!({"task_id": task_id, "path": path, "name": name}),
        )?;
        Ok(match answer {
            Some(Value::String(status)) if status == "moved" => WorkspaceMove::Moved,
            Some(Value::String(status)) if status == "pending" => WorkspaceMove::Pending,
            Some(Value::String(reason)) => WorkspaceMove::NotMoved(reason),
            Some(value) if value.get("moved").and_then(Value::as_bool) == Some(true) => {
                WorkspaceMove::Moved
            }
            Some(value) if value.get("pending").and_then(Value::as_bool) == Some(true) => {
                WorkspaceMove::Pending
            }
            Some(value) => WorkspaceMove::NotMoved(
                value
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("workspace move was not applied")
                    .to_owned(),
            ),
            None => WorkspaceMove::NotMoved(
                "no live GUI session to move (CLI/messaging): only the active project changed"
                    .to_owned(),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn host_routes_read_preview_and_terminal_close_deterministically() {
        let host = DesktopHost::new();
        host.attach();
        let backend = host.backend();
        let responder = {
            let host = host.clone();
            thread::spawn(move || {
                let request = host
                    .wait_for_request(Duration::from_secs(2))
                    .expect("outbound terminal.read request");
                assert_eq!(request.method, "terminal.read");
                assert_eq!(request.payload, json!({"start": 0, "count": 5}));
                assert!(host.answer(
                    &request.id,
                    json!({"total_lines": 9, "start": 0, "end": 5, "text": "line one"})
                ));
            })
        };
        let value = backend
            .read_terminal(Some(0), Some(5))
            .expect("terminal read");
        assert_eq!(value["text"], "line one");
        responder.join().unwrap();
        assert!(
            backend
                .emit("pane.reveal", json!({"pane": "terminal"}))
                .unwrap()
        );
        assert_eq!(
            host.take_event(),
            Some(HostEvent {
                event: "pane.reveal".to_owned(),
                payload: json!({"pane": "terminal"})
            })
        );
        assert!(backend.close_terminal("proc-1").unwrap());
        assert_eq!(
            host.take_event(),
            Some(HostEvent {
                event: "terminal.close".to_owned(),
                payload: json!({"process_id": "proc-1"})
            })
        );
    }

    #[test]
    fn host_times_out_declines_and_reports_unattached() {
        let host = DesktopHost::with_timeout(Duration::ZERO);
        assert!(!host.is_attached());
        assert!(!host.emit("tip.show", json!({})).unwrap());
        assert_eq!(host.request("preview.read", json!({})).unwrap(), None);
        host.attach();
        assert_eq!(host.request("preview.read", json!({})).unwrap(), None);
        assert_eq!(host.pending_requests(), 0);
        let declined_host = DesktopHost::with_timeout(Duration::from_secs(2));
        declined_host.attach();
        let waiting_host = declined_host.clone();
        let waiter = thread::spawn(move || waiting_host.request("window.read", json!({})));
        let request = declined_host
            .wait_for_request(Duration::from_secs(2))
            .unwrap();
        assert!(declined_host.decline(&request.id));
        assert!(waiter.join().unwrap().is_err());
    }
}
