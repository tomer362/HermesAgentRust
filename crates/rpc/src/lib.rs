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
//! Slice 2 adds bounded local/seam methods across `clipboard.*`/`image.*`/`file.attach`/
//! `pdf.attach`/`input.detect_drop`, `projects.*`, `i18n.*`, `onboarding.*`,
//! `shell.exec`, `process.*`, `runtime.describe`, `voice.*`/`wake.*`, `display.*`,
//! `connectors.*`/`connection.respond`, `billing.*`/`subscription.*`/`usage.bars`,
//! `cron.*`, `plugins.*`, `model.save_key`/`model.disconnect`, `browser.manage` and
//! `client.activity`. Unported upstream methods (pets, free tier, prompt
//! admission controls, session extras, profiles transfer, workers, etc.) remain
//! absent and answer `-32601`; see `crates/rpc/GAPS.md` and
//! `docs/parity/RPC_REMAINING_SLICE2_PARITY.md`.
//!
//! Slice 3 adds the canonical session extras (`session.info`/`transcript`/`context_breakdown`/
//! `account_usage`/`export`/`save`/`prune`/`detach`/`automation`, `terminal.resize`,
//! `rollback.session_diff`, `clarify.respond`, `command.observe`), reactions/insights,
//! profile create/describe/configure/assets, tools config/reload/CLI/one-shot/agents,
//! free-tier and shared-metrics consent/reporting, battery/diagnostics, delegation/handoff
//! rows and image generation/render seams; see `docs/parity/RPC_REMAINING_SLICE3_PARITY.md`.
//!
//! Slice 4 adds the remaining contract-listed methods: `learning.*` (journey graph frames/node
//! mutations), `inbox.list`/`inbox.read`, prompt admission controls (`prompt.receipt`/`cancel`/
//! `resolve_unknown`/`steer_queued`/`replace_queued`), `pet.*`, workers (`worker.register`/
//! `adopt`/`persist`), queue producers (`a2a.forward`, `kanban.run`) and `preview.restart`; see
//! `docs/parity/RPC_REMAINING_SLICE4_PARITY.md`.

#![forbid(unsafe_code)]

pub mod admissions;
pub mod attachments;
pub mod backend;
pub mod billing;
pub mod billing_portal;
pub mod browser;
pub mod cli_ops;
pub mod commands;
pub mod completion;
pub mod connectors;
pub mod connectors_portal;
pub mod cron;
pub mod delegation_handoff;
pub mod diagnostics;
pub mod display;
mod files;
pub mod foreign;
pub mod free_tier;
pub mod groups;
pub mod groups_approval;
pub mod groups_discussion;
pub mod groups_service;
pub mod host;
pub mod i18n;
pub mod image;
pub mod inbox;
pub mod insights;
pub mod learning;
mod mcp;
mod model_keys;
pub mod onboarding;
pub mod paste;
pub mod pets;
pub mod plugins;
pub mod producers;
pub mod profiles_admin;
pub mod projects;
pub mod protocol;
pub mod reactions;
pub mod replay;
pub mod roomlink;
pub mod server;
pub mod server_requests;
pub mod session_export;
pub mod session_ops;
mod settings;
pub mod shared_metrics;
pub mod shell;
pub mod side_agent;
pub mod skin;
pub mod spawn_tree;
pub mod tools_ops;
pub mod transport;
pub mod vault;
pub mod voice;
pub mod workers;
pub mod workspace;

pub use attachments::{ClipboardImageSource, ClipboardRead, PdfRenderer};
pub use backend::{
    ProfileBackend, PromptClient, RouteInfo, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner,
};
pub use billing::BillingBackend;
pub use browser::BrowserController;
pub use cli_ops::{CliExecError, CliExecutor, CliOutput};
pub use connectors::{ConnectorRegistry, UnavailableConnectorRegistry};
pub use connectors_portal::PortalConnectorRegistry;
pub use diagnostics::DiagnosticsBackend;
pub use display::DisplayBackend;
pub use free_tier::{FreeTierBackend, FreeTierFailure};
pub use host::{BatteryBackend, BatteryReading};
pub use image::{GeneratedImage, ImageBackend};
pub use pets::{
    PetBackend, PetDraft, PetGenerateRequest, PetHatchOutcome, PetHatchRequest, PetRuntimeState,
    UnavailablePetBackend,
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
pub use shared_metrics::SharedMetricsBackend;
pub use shell::{ShellExecutor, ShellOutput};
pub use transport::{accept_websocket, run_stdio, serve_stdio, serve_websocket};
pub use voice::{VoiceBackend, VoiceRequirements, WakeRequirements};
pub use workers::{LocalWorkerProcessProbe, WorkerProbeRefusal, WorkerProcessProbe};
