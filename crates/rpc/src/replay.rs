//! Per-session event sequencing and bounded replay, mirroring upstream
//! `tui_gateway/event_replay.py`.
//!
//! Every outgoing `event` frame with a session ID gets a monotonic per-session
//! `seq` and a frozen copy in a ring. `session.events.since` replays frames after
//! a client watermark; evicted or oversized frames raise a truncation watermark
//! so a reconnecting client refetches instead of trusting a ring with holes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::{Value, json};
use uuid::Uuid;

pub const REPLAY_BUFFER_MAX_EVENTS: usize = 512;
pub const REPLAY_SESSIONS_MAX: usize = 64;
pub const REPLAY_BUFFER_BYTES_MAX: usize = 4 * 1024 * 1024;
pub const REPLAY_PROCESS_BYTES_MAX: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplayLimits {
    pub max_events: usize,
    pub max_sessions: usize,
    pub max_bytes_per_session: usize,
    pub max_bytes_process: usize,
}

impl Default for ReplayLimits {
    fn default() -> Self {
        Self {
            max_events: REPLAY_BUFFER_MAX_EVENTS,
            max_sessions: REPLAY_SESSIONS_MAX,
            max_bytes_per_session: REPLAY_BUFFER_BYTES_MAX,
            max_bytes_process: REPLAY_PROCESS_BYTES_MAX,
        }
    }
}

#[derive(Default)]
struct Ring {
    entries: VecDeque<(u64, Value, usize)>,
    bytes: usize,
}

#[derive(Default)]
struct ReplayState {
    rings: HashMap<String, Ring>,
    order: VecDeque<String>,
    next_seq: HashMap<String, u64>,
    evicted_through: HashMap<String, u64>,
    forgotten: HashSet<String>,
    total_bytes: usize,
}

pub struct ReplayBuffer {
    state: Mutex<ReplayState>,
    limits: ReplayLimits,
    epoch: String,
}

impl Default for ReplayBuffer {
    fn default() -> Self {
        Self::new(ReplayLimits::default())
    }
}

impl ReplayBuffer {
    pub fn new(limits: ReplayLimits) -> Self {
        Self {
            state: Mutex::new(ReplayState::default()),
            limits,
            epoch: Uuid::new_v4().simple().to_string(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ReplayState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    /// Stamp `seq` onto one outgoing event frame and record a frozen copy.
    /// Non-event frames and session-less global events pass through untouched.
    pub fn stamp_event(&self, frame: &mut Value) {
        if frame.get("method").and_then(Value::as_str) != Some("event") {
            return;
        }
        let Some(params) = frame.get_mut("params").and_then(Value::as_object_mut) else {
            return;
        };
        let Some(session_id) = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|session_id| !session_id.is_empty())
            .map(str::to_owned)
        else {
            return;
        };
        let size = serde_json::to_vec(&*params).map_or(0, |bytes| bytes.len());
        let limits = self.limits;
        let mut state = self.lock();
        let seq = state.next_seq.get(&session_id).copied().unwrap_or(0) + 1;
        state.next_seq.insert(session_id.clone(), seq);
        params.insert("seq".to_owned(), json!(seq));
        let frozen = Value::Object(params.clone());
        if state.forgotten.contains(&session_id)
            || size > limits.max_bytes_per_session
            || size > limits.max_bytes_process
        {
            let watermark = state.evicted_through.entry(session_id).or_insert(0);
            *watermark = (*watermark).max(seq);
            return;
        }
        if !state.rings.contains_key(&session_id) {
            while state.rings.len() >= limits.max_sessions {
                let Some(oldest) = state.order.pop_front() else {
                    break;
                };
                if let Some(removed) = state.rings.remove(&oldest) {
                    state.total_bytes = state.total_bytes.saturating_sub(removed.bytes);
                    let latest = state.next_seq.get(&oldest).copied().unwrap_or(0);
                    let watermark = state.evicted_through.entry(oldest).or_insert(0);
                    *watermark = (*watermark).max(latest);
                }
            }
            state.order.push_back(session_id.clone());
            state.rings.insert(session_id.clone(), Ring::default());
        }
        let mut evicted = Vec::new();
        {
            let ring = state
                .rings
                .get_mut(&session_id)
                .expect("ring was just inserted");
            ring.entries.push_back((seq, frozen, size));
            ring.bytes += size;
            while ring.entries.len() > limits.max_events
                || ring.bytes > limits.max_bytes_per_session
            {
                let Some((evicted_seq, _, evicted_size)) = ring.entries.pop_front() else {
                    break;
                };
                ring.bytes = ring.bytes.saturating_sub(evicted_size);
                evicted.push((evicted_seq, evicted_size));
            }
        }
        state.total_bytes += size;
        for (evicted_seq, evicted_size) in evicted {
            state.total_bytes = state.total_bytes.saturating_sub(evicted_size);
            let watermark = state.evicted_through.entry(session_id.clone()).or_insert(0);
            *watermark = (*watermark).max(evicted_seq);
        }
        while state.total_bytes > limits.max_bytes_process {
            let Some(evict_sid) = state
                .order
                .iter()
                .find(|sid| {
                    state
                        .rings
                        .get(*sid)
                        .is_some_and(|ring| !ring.entries.is_empty())
                })
                .cloned()
            else {
                break;
            };
            let Some(ring) = state.rings.get_mut(&evict_sid) else {
                break;
            };
            let Some((evicted_seq, _, evicted_size)) = ring.entries.pop_front() else {
                break;
            };
            ring.bytes = ring.bytes.saturating_sub(evicted_size);
            state.total_bytes = state.total_bytes.saturating_sub(evicted_size);
            let watermark = state.evicted_through.entry(evict_sid).or_insert(0);
            *watermark = (*watermark).max(evicted_seq);
        }
    }

    /// Recorded event `params` objects with `seq > last_seen`.
    pub fn events_since(&self, session_id: &str, last_seen: u64) -> Vec<Value> {
        let state = self.lock();
        state
            .rings
            .get(session_id)
            .map(|ring| {
                ring.entries
                    .iter()
                    .filter(|(seq, _, _)| *seq > last_seen)
                    .map(|(_, params, _)| params.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn is_truncated(&self, session_id: &str, last_seen: u64) -> bool {
        let state = self.lock();
        last_seen < state.evicted_through.get(session_id).copied().unwrap_or(0)
    }

    pub fn latest_seq(&self, session_id: &str) -> u64 {
        let state = self.lock();
        state.next_seq.get(session_id).copied().unwrap_or(0)
    }

    /// Release a torn-down session's ring. Its seq counters stay monotonic.
    pub fn forget_session(&self, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        let mut state = self.lock();
        state.forgotten.insert(session_id.to_owned());
        if let Some(ring) = state.rings.remove(session_id) {
            state.total_bytes = state.total_bytes.saturating_sub(ring.bytes);
            state.order.retain(|sid| sid != session_id);
        }
        let latest = state.next_seq.get(session_id).copied().unwrap_or(0);
        let watermark = state
            .evicted_through
            .entry(session_id.to_owned())
            .or_insert(0);
        *watermark = (*watermark).max(latest);
    }

    pub fn stats(&self) -> Value {
        let state = self.lock();
        json!({
            "sessions": state.rings.len(),
            "events": state.rings.values().map(|ring| ring.entries.len()).sum::<usize>(),
            "bytes": state.total_bytes,
            "max_per_session": self.limits.max_events,
            "max_bytes_per_session": self.limits.max_bytes_per_session,
            "max_bytes_process": self.limits.max_bytes_process,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::event_frame;

    fn event(session: &str, text: &str) -> Value {
        event_frame("message.delta", Some(session), Some(json!({"text": text})))
    }

    #[test]
    fn stamps_monotonic_sequences_and_replays_after_watermark() {
        let replay = ReplayBuffer::default();
        let mut first = event("s1", "a");
        let mut second = event("s1", "b");
        let mut global = event_frame("skin.changed", None, Some(json!({})));
        replay.stamp_event(&mut first);
        replay.stamp_event(&mut second);
        replay.stamp_event(&mut global);

        assert_eq!(first["params"]["seq"], 1);
        assert_eq!(second["params"]["seq"], 2);
        assert!(global["params"].get("seq").is_none());
        assert_eq!(replay.latest_seq("s1"), 2);

        let all = replay.events_since("s1", 0);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0]["type"], "message.delta");
        assert_eq!(all[1]["seq"], 2);
        assert!(!replay.is_truncated("s1", 0));

        let newer = replay.events_since("s1", 1);
        assert_eq!(newer.len(), 1);
        assert_eq!(newer[0]["seq"], 2);
    }

    #[test]
    fn evicts_fifo_and_marks_truncation() {
        let replay = ReplayBuffer::new(ReplayLimits {
            max_events: 2,
            max_sessions: 4,
            max_bytes_per_session: 1024 * 1024,
            max_bytes_process: 1024 * 1024,
        });
        for text in ["a", "b", "c"] {
            let mut frame = event("s1", text);
            replay.stamp_event(&mut frame);
        }
        assert_eq!(replay.latest_seq("s1"), 3);
        assert_eq!(replay.events_since("s1", 0).len(), 2);
        assert!(replay.is_truncated("s1", 0));
        assert!(!replay.is_truncated("s1", 1));
    }

    #[test]
    fn forget_keeps_sequence_monotonic_and_drops_ring() {
        let replay = ReplayBuffer::default();
        let mut before = event("s1", "a");
        replay.stamp_event(&mut before);
        replay.forget_session("s1");
        assert!(replay.events_since("s1", 0).is_empty());
        assert!(replay.is_truncated("s1", 0));

        let mut after = event("s1", "b");
        replay.stamp_event(&mut after);
        assert_eq!(after["params"]["seq"], 2);
        assert!(replay.events_since("s1", 0).is_empty());
    }

    #[test]
    fn stats_report_bounds() {
        let replay = ReplayBuffer::default();
        let stats = replay.stats();
        assert_eq!(stats["max_per_session"], REPLAY_BUFFER_MAX_EVENTS);
        assert_eq!(stats["max_bytes_per_session"], REPLAY_BUFFER_BYTES_MAX);
        assert_eq!(stats["max_bytes_process"], REPLAY_PROCESS_BYTES_MAX);
        assert!(replay.events_since("missing", 0).is_empty());
    }
}
