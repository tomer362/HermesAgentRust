//! Gateway library: the OpenAI-compatible API server (the `api_server` platform), the
//! platform abstraction (`platform`, `registry`, `delivery`), and the agent-side helpers the
//! gateway shares with the CLI (`background_review`, `session_prompt`, `compaction`).
#![forbid(unsafe_code)]

pub mod a2a;
pub mod api_server;
pub mod approval;
pub mod authz;
pub mod background_review;
pub mod bluebubbles;
pub mod bot_loop_guard;
pub mod buzz;
pub mod channel_config;
pub mod channel_directory;
pub mod chunking;
pub mod clarify;
pub mod code_skew;
pub mod codec;
pub mod compaction;
pub mod continuity;
pub mod cron_ticker;
pub mod dead_targets;
pub mod delivery;
pub mod discord;
pub mod email;
pub mod google_chat;
pub mod hosted_room;
pub mod inbound_context;
pub mod inbound_transcription;
pub mod irc;
pub mod kanban_dispatch;
pub mod kanban_notify;
pub mod kanban_supervision;
pub mod line;
pub mod live_config;
pub mod logging;
pub mod matrix;
pub mod mattermost;
pub mod media;
pub mod messaging;
pub mod monitoring;
pub mod msgraph_webhook;
pub mod ntfy;
pub mod pairing;
pub mod photon;
pub mod platform;
pub mod platform_lock;
pub mod platform_support;
pub mod profile_routing;
pub mod proxy;
pub mod raft;
pub mod registry;
pub mod review_idle_queue;
pub mod router;
pub mod routes;
pub mod serve;
pub mod session_key;
pub mod session_prompt;
pub mod settings;
pub mod signal;
pub mod simplex;
pub mod slack;
pub mod slash_confirm;
pub mod sms;
pub mod target_syntax;
pub mod teams;
pub mod telegram;
pub mod unauthorized;
pub mod warning_notifications;
pub mod webhook;
pub mod whatsapp_bridge;
pub mod whatsapp_cloud;

/// Pinned upstream base version reported by gateway compatibility payloads. `HERMES_VERSION`
/// overrides it for packaged builds, matching upstream's install stamp.
pub const VERSION: &str = match option_env!("HERMES_VERSION") {
    Some(version) => version,
    None => "0.23.6",
};
