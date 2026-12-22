//! Hermes JSON-RPC gateway core (`tui_gateway` in the pinned upstream tree).
//!
//! One dispatcher speaks the upstream `tui_gateway` JSON-RPC wire over
//! newline-delimited stdio and WebSocket, so TUI, dashboard and desktop clients
//! share transports, method contracts, session state and event replay.
//!
//! Bounded core methods:
//! `ping`, `gateway.ping`, `gateway.capabilities`, `client.capabilities`,
//! `session.create`, `session.list`, `session.resume`, `session.status`,
//! `session.active_list`, `session.interrupt`, `session.steer`,
//! `session.redirect`, `session.close`, `session.delete`, `session.branch`,
//! `session.branch_whole`, `session.branch_stored`, `session.fork`,
//! `session.mutate` (model/reasoning/branch/rewind), `config.get`/`config.set`
//! (model/reasoning/busy), `session.events.since`, `session.events.stats`,
//! `prompt.submit` (streaming `message.start`/`message.delta`/`tool.*`/
//! `message.complete` events) and server→client request routing
//! (`approval`, `clarify`, `sudo`, `secret`, `vault.*` prompts, `clarify.lock`,
//! `request.answer`, `approval.pending`/`received`/`respond`).
//!
//! Unported upstream methods (slash commands, attachments, compression/undo
//! beyond the local rewind, config/profile/billing/voice/connectors/display/
//! pet/etc.) are intentionally absent and answer `-32601` exactly like an
//! undeclared method on the upstream backend.

#![forbid(unsafe_code)]

pub mod backend;
pub mod protocol;
pub mod replay;
pub mod server;
pub mod server_requests;
pub mod transport;

pub use backend::{
    ProfileBackend, PromptClient, RouteInfo, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner,
};
pub use protocol::{
    HANDLER_ERROR, INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR,
    RpcError, RpcRequest, error_frame, error_response, event_frame, normalize_request,
    parse_error_frame, success_response, unknown_method_message, validate_unknown_params,
};
pub use replay::ReplayBuffer;
pub use server::RpcServer;
pub use server_requests::{
    CancelNotice, LockOutcome, PromptResolution, SUPPORTED_SERVER_REQUESTS, ServerRequestRegistry,
};
pub use transport::{accept_websocket, run_stdio, serve_stdio, serve_websocket};
