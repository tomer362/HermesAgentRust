//! Hermes JSON-RPC gateway core (`tui_gateway` in the pinned upstream tree).
//!
//! One dispatcher speaks the upstream `tui_gateway` JSON-RPC wire over
//! newline-delimited stdio and WebSocket, so TUI, dashboard and desktop clients
//! share transports, method contracts, session state and event replay.
//!
//! Bounded core methods:
//! `ping`, `gateway.ping`, `gateway.capabilities`, `client.capabilities`,
//! `session.create`, `session.list`, `session.resume`, `session.activate`,
//! `session.status`, `session.active_list`, `session.title`,
//! `session.set_hidden`, `session.archive`, `session.most_recent`,
//! `session.history`, `session.usage`, `session.stats`, `session.undo`,
//! `session.cwd.set`, `session.workspace.move`, `session.interrupt`,
//! `session.steer`, `session.redirect`, `session.close`, `session.delete`,
//! `session.branch`, `session.branch_whole`, `session.branch_stored`,
//! `session.fork`, `session.mutate` (model/reasoning/branch/rewind/rename/
//! archive/workspace), `session.control.read`/`session.control` (goal/subgoal
//! subset), `config.get`/`config.set` (model/reasoning/busy),
//! `config.show`, `profiles.list`, `model.options`, `tools.list`,
//! `toolsets.list`, `skills.manage` (list/inspect), `skills.reload`,
//! `commands.catalog`, `command.resolve`, `command.dispatch` (built-ins and
//! skill expansion), `complete.slash`, `complete.path`, `slash.exec`
//! (including `/compress`), `session.events.since`, `session.events.stats`,
//! `session.compress`, `session.foreign.list`/`preview`/`import`,
//! `spawn_tree.save`/`list`/`load`, `project.facts`, `verification.status`,
//! `machine.facts`, `setup.status`, `setup.runtime_check`, `paste.collapse`,
//! `vault.*` (list/add/remove/sources/source.set/unlock/lock/preview.fill),
//! `prompt.submit` (streaming `message.start`/`message.delta`/`tool.*`/
//! `message.complete` events), `prompt.btw`/`prompt.background` side agents
//! (`btw.complete`/`background.complete`) and server→client request routing
//! (`approval`, `clarify`, `sudo`, `secret`, `vault.*` prompts,
//! `clarify.lock`, `request.answer`, `approval.pending`/`received`/`respond`).
//!
//! Unported upstream methods (attachments/images, clipboard images, billing/
//! voice/connectors/display/pet/catalog lookup/etc.) are intentionally absent
//! and answer `-32601` exactly like an undeclared method on the upstream
//! backend; see `crates/rpc/GAPS.md` and
//! `docs/parity/RPC_EXTENDED_METHODS_PARITY.md`.

#![forbid(unsafe_code)]

pub mod backend;
pub mod commands;
pub mod completion;
pub mod foreign;
pub mod groups;
pub mod groups_approval;
pub mod groups_discussion;
pub mod groups_service;
pub mod host;
mod mcp;
pub mod paste;
pub mod protocol;
pub mod replay;
pub mod roomlink;
pub mod server;
pub mod server_requests;
pub mod side_agent;
pub mod skin;
pub mod spawn_tree;
pub mod transport;
pub mod vault;
pub mod workspace;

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
