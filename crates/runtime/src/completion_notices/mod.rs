//! Completion notices (`agent/completion_notices/`): rendering of background-process and
//! background-delegation notices plus the queue lifecycle/config hooks that decide whether a
//! notice still has a consumer and how it is surfaced. See
//! `docs/parity/AGENT_OBSERVABILITY_PARITY.md` for scope and gaps.

pub mod lifecycle;
pub mod rendering;

pub use lifecycle::{NoticeLifecycle, drain_notifications, retained_for_delivery};
pub use rendering::{
    HEARTBEAT_DISPLAY_KIND, HEARTBEAT_OUTPUT_CHARS, PROCESS_COMPLETE_DISPLAY_KIND,
    ProcessNotificationBatch, TimelineNotification, async_delegation_display_text,
    completion_resumes_parent, delegation_wakes_parent, diagnostic_process_event, format_age,
    format_process_notification, group_process_notifications, heartbeat_display_text,
    heartbeat_output_tail, heartbeat_output_text, is_child_process_notification,
    join_heartbeat_outputs, process_completion_display_text, should_surface_notification,
};
