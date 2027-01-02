//! Push registry for MCP supervisor snapshot changes.
//!
//! The supervisor keeps pull snapshots (`McpSupervisor::snapshots`), but dashboards/TUI clients
//! need change notifications without polling every server. [`SnapshotHub`] is a bounded,
//! injectable broadcast registry keyed by optional owner profile + server name: it retains the
//! latest event per server and invokes subscribed callbacks synchronously (outside the hub lock)
//! whenever a server connects, refreshes, changes state, or is removed. [`global_snapshot_hub`]
//! provides a process-wide instance callers can inject into supervisors.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use super::supervisor::SupervisedServerSnapshot;

/// What changed for a supervised server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotChange {
    Connected,
    Updated,
    StateChanged,
    Removed,
    Shutdown,
}

impl SnapshotChange {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Updated => "updated",
            Self::StateChanged => "state_changed",
            Self::Removed => "removed",
            Self::Shutdown => "shutdown",
        }
    }
}

/// One published snapshot event.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotEvent {
    pub profile: Option<PathBuf>,
    pub server_name: String,
    pub change: SnapshotChange,
    pub snapshot: SupervisedServerSnapshot,
}

impl SnapshotEvent {
    pub fn key(&self) -> (Option<PathBuf>, String) {
        (self.profile.clone(), self.server_name.clone())
    }

    pub fn to_json(&self) -> serde_json::Value {
        let snapshot = &self.snapshot;
        serde_json::json!({
            "profile": self.profile.as_ref().map(|path| path.to_string_lossy().into_owned()),
            "server": self.server_name,
            "change": self.change.as_str(),
            "state": match snapshot.state {
                super::supervisor::SupervisorState::Connected => "connected",
                super::supervisor::SupervisorState::Failed => "failed",
                super::supervisor::SupervisorState::Parked => "parked",
                super::supervisor::SupervisorState::Dormant => "dormant",
            },
            "generation": snapshot.generation,
            "tool_count": snapshot.tools.len(),
            "resource_count": snapshot.resources.len(),
            "prompt_count": snapshot.prompts.len(),
            "error": snapshot.error,
        })
    }
}

/// Callback invoked for each snapshot event outside the hub lock.
pub type SnapshotCallback = Arc<dyn Fn(&SnapshotEvent) + Send + Sync>;

type EventKey = (Option<PathBuf>, String);

#[derive(Default)]
struct HubInner {
    next_id: u64,
    subscribers: BTreeMap<u64, SnapshotCallback>,
    latest: BTreeMap<EventKey, SnapshotEvent>,
}

/// In-memory snapshot push registry.
#[derive(Default)]
pub struct SnapshotHub {
    inner: Mutex<HubInner>,
}

impl std::fmt::Debug for SnapshotHub {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SnapshotHub")
            .field("subscribers", &self.subscriber_count())
            .finish()
    }
}

impl SnapshotHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a callback; the returned subscription unregisters on drop.
    pub fn subscribe(self: &Arc<Self>, callback: SnapshotCallback) -> SnapshotSubscription {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.next_id += 1;
        let id = inner.next_id;
        inner.subscribers.insert(id, callback);
        SnapshotSubscription {
            hub: Arc::clone(self),
            id,
            active: AtomicU64::new(1),
        }
    }

    pub fn unsubscribe(&self, id: u64) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .subscribers
            .remove(&id);
    }

    pub fn subscriber_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .subscribers
            .len()
    }

    /// Publish one event: retain it as latest for `(profile, server)` and notify every current
    /// subscriber without holding the hub lock (callbacks may inspect/subscribe safely).
    pub fn publish(&self, mut event: SnapshotEvent) {
        event.profile = event.profile.as_deref().map(normalize_path);
        let callbacks: Vec<SnapshotCallback> = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.latest.insert(event.key(), event.clone());
            inner.subscribers.values().cloned().collect()
        };
        for callback in callbacks {
            callback(&event);
        }
    }

    pub fn latest(&self, profile: Option<&Path>, server_name: &str) -> Option<SnapshotEvent> {
        let profile = profile.map(normalize_path);
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .latest
            .get(&(profile, server_name.to_owned()))
            .cloned()
    }

    /// Latest snapshots for one profile (or all profiles when `profile` is `None`), keyed by
    /// server name. A profile-specific lookup prefers that profile's entry.
    pub fn snapshots(&self, profile: Option<&Path>) -> BTreeMap<String, SupervisedServerSnapshot> {
        self.latest_events(profile)
            .into_iter()
            .map(|event| (event.server_name.clone(), event.snapshot))
            .collect()
    }

    /// Retained latest events for one profile (exact match; `None` returns every profile).
    /// Deterministic order by profile path and server name; used by dashboard JSON/stream routes.
    pub fn latest_events(&self, profile: Option<&Path>) -> Vec<SnapshotEvent> {
        let wanted = profile.map(normalize_path);
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner
            .latest
            .iter()
            .filter(|((entry_profile, _), _)| match wanted.as_ref() {
                Some(wanted) => entry_profile.as_ref() == Some(wanted),
                None => true,
            })
            .map(|(_, event)| event.clone())
            .collect()
    }

    /// Remove the retained latest event for a server (for example after permanent removal).
    pub fn forget(&self, profile: Option<&Path>, server_name: &str) -> Option<SnapshotEvent> {
        let profile = profile.map(normalize_path);
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .latest
            .remove(&(profile, server_name.to_owned()))
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// RAII subscription guard; dropping unregisters the callback.
pub struct SnapshotSubscription {
    hub: Arc<SnapshotHub>,
    id: u64,
    active: AtomicU64,
}

impl SnapshotSubscription {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn unsubscribe(&self) {
        if self
            .active
            .compare_exchange(1, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.hub.unsubscribe(self.id);
        }
    }
}

impl Drop for SnapshotSubscription {
    fn drop(&mut self) {
        self.unsubscribe();
    }
}

static GLOBAL_SNAPSHOT_HUB: LazyLock<Arc<SnapshotHub>> =
    LazyLock::new(|| Arc::new(SnapshotHub::new()));

/// Process-wide snapshot hub callers can inject into supervisors (`with_timers_and_hub`).
pub fn global_snapshot_hub() -> Arc<SnapshotHub> {
    Arc::clone(&GLOBAL_SNAPSHOT_HUB)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::supervisor::SupervisorState;
    use std::sync::atomic::AtomicUsize;

    fn snapshot(name: &str, generation: u64) -> SupervisedServerSnapshot {
        SupervisedServerSnapshot {
            name: name.to_owned(),
            state: SupervisorState::Connected,
            generation,
            tools: Vec::new(),
            resources: Vec::new(),
            prompts: Vec::new(),
            error: None,
            reconnect_attempts: 0,
            consecutive_failures: 0,
            circuit_open_until: None,
            session_proven: false,
            park_reason: None,
            parked_probe_failures: 0,
        }
    }

    #[test]
    fn publish_retains_latest_notifies_subscribers_and_unsubscribes_on_drop() {
        let hub = Arc::new(SnapshotHub::new());
        let seen: Arc<Mutex<Vec<SnapshotEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let subscription = hub.subscribe(Arc::new(move |event| {
            seen_clone.lock().unwrap().push(event.clone());
        }));
        assert_eq!(hub.subscriber_count(), 1);
        let event = SnapshotEvent {
            profile: None,
            server_name: "srv".to_owned(),
            change: SnapshotChange::Connected,
            snapshot: snapshot("srv", 1),
        };
        hub.publish(event.clone());
        assert_eq!(
            hub.latest(None, "srv").map(|item| item.change),
            Some(SnapshotChange::Connected)
        );
        assert_eq!(seen.lock().unwrap().as_slice(), &[event]);
        // Snapshot JSON is bounded and uses upstream-shaped state names.
        let json = seen.lock().unwrap()[0].to_json();
        assert_eq!(json["state"], serde_json::json!("connected"));
        assert_eq!(json["generation"], serde_json::json!(1));

        // A callback may subscribe/unsubscribe reentrantly without deadlocking.
        let hub_for_callback = Arc::clone(&hub);
        let nested = Arc::new(AtomicUsize::new(0));
        let nested_clone = Arc::clone(&nested);
        let nested_sub = hub.subscribe(Arc::new(move |_| {
            nested_clone.fetch_add(1, Ordering::SeqCst);
            let _ = hub_for_callback.subscriber_count();
        }));
        hub.publish(SnapshotEvent {
            profile: None,
            server_name: "srv".to_owned(),
            change: SnapshotChange::Updated,
            snapshot: snapshot("srv", 2),
        });
        assert_eq!(nested.load(Ordering::SeqCst), 1);
        assert_eq!(hub.latest(None, "srv").unwrap().snapshot.generation, 2);

        drop(subscription);
        nested_sub.unsubscribe();
        assert_eq!(hub.subscriber_count(), 0);
        hub.publish(SnapshotEvent {
            profile: None,
            server_name: "srv".to_owned(),
            change: SnapshotChange::Removed,
            snapshot: snapshot("srv", 2),
        });
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(
            hub.forget(None, "srv").unwrap().change,
            SnapshotChange::Removed
        );
        assert!(hub.latest(None, "srv").is_none());
    }

    #[test]
    fn profile_scoped_lookup_and_snapshots_are_isolated() {
        let hub = Arc::new(SnapshotHub::new());
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        for (profile, generation) in [(first.path(), 1), (second.path(), 2)] {
            hub.publish(SnapshotEvent {
                profile: Some(profile.to_path_buf()),
                server_name: "shared".to_owned(),
                change: SnapshotChange::Connected,
                snapshot: snapshot("shared", generation),
            });
        }
        assert_eq!(
            hub.latest(Some(first.path()), "shared")
                .unwrap()
                .snapshot
                .generation,
            1
        );
        assert_eq!(hub.snapshots(Some(second.path()))["shared"].generation, 2);
        assert_eq!(hub.snapshots(None).len(), 1);
        assert!(hub.latest(None, "shared").is_none());
        assert!(Arc::ptr_eq(&global_snapshot_hub(), &global_snapshot_hub()));
    }
}
