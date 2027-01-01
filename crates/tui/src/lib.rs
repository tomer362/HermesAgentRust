//! Bounded Ratatui/Crossterm terminal client for the Hermes JSON-RPC gateway.
//!
//! The crate is split into a transport layer ([`transport`]), a JSON-RPC
//! client loop ([`client`]), wire payload parsing ([`protocol`]), a pure
//! application state machine ([`app`]) and the Ratatui renderer ([`ui`]).
//! `hermes-tui` (the binary) wires them to a real terminal; CI exercises the
//! same state machine and RPC loop over loopback stdio/WebSocket transports
//! and Ratatui's `TestBackend`.

#![forbid(unsafe_code)]

pub mod app;
pub mod catalog;
pub mod client;
pub mod clipboard;
pub mod dock;
pub mod editor;
pub mod emoji;
pub mod markdown;
pub mod marker;
pub mod math;
pub mod mcp_interactive;
pub mod paste;
pub mod program_status;
pub mod protocol;
pub mod runtime;
pub mod save;
pub mod sidecar;
pub mod skin;
pub mod state;
pub mod terminal;
pub mod terminal_setup;
pub mod theme;
pub mod transport;
pub mod ui;

pub use app::{
    App, AppOptions, ApprovalDecision, ConnectionState, Effect, LocalAction, ModelOptionRow,
    ModelPickerState, PaletteRow, PanelState, PendingPrompt, PickerEditor, PromptKind,
    RecoveryPlan, RequestTag, Role, SessionPickerState, SlashCommandDef, StatusBarMode,
    StatusBarPlacement, StreamingTurn, TranscriptEntry, TranscriptSearchState,
    plan_gateway_recovery,
};
pub use catalog::{CompletionItem, PaletteAliases, PaletteEntry, PaletteSource, SlashCatalog};
pub use client::{ClientIncoming, RpcClient, RpcConnection, spawn_client};
pub use marker::write_active_session_file;
pub use mcp_interactive::{McpInteractiveRequest, McpInteractiveUi, parse_pending_requests};
pub use program_status::{
    BlockedKind, ProgramState, ProgramStatusReport, ProgramStatusTracker, TurnOutcome,
    completion_outcome, derive_program_status, encode_program_status,
};
pub use runtime::{ClientRuntime, RuntimeIntervals, RuntimeTick};
pub use sidecar::SidecarPublisher;
pub use skin::{Skin, SkinBranding};
pub use state::TuiState;
pub use terminal::{TerminalDefaultSlot, TerminalDefaults};
pub use theme::{Theme, ThemeName};
pub use transport::{
    BoxedFrameIo, ChildStdioIo, FrameIo, StdioFrameIo, TransportError, WebSocketFrameIo,
    connect_websocket,
};
