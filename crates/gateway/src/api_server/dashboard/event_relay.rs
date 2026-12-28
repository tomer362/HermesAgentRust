//! Cross-gateway `/api/pub` -> `/api/events` relay seam.
//!
//! `DashboardState::broadcast_event` delivers a published frame to local channel subscribers and
//! then hands it to the configured [`EventRelay`]. A relay implementation can forward the frame
//! to other gateway listeners; the receiving dashboard calls `deliver_relayed_event`, which fans
//! out locally without re-forwarding (so a mesh relay cannot loop). The default listener has no
//! relay configured and keeps the process-local subscription behavior.

/// Injectable cross-gateway event transport. `publish` must not block on network I/O; a real
/// implementation owns its queue/dialer and drops when backpressured.
pub(crate) trait EventRelay: Send + Sync {
    fn publish(&self, channel: &str, payload: &str);
}
