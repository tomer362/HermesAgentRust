//! Command execution behind an execution-backend trait.
//!
//! Mirrors the split of upstream `terminal_backends/`: [`backend`] is `backends.py` plus the
//! `environment.py` contract (spawn, run with a timeout, background start and signal, stdin,
//! env passthrough, cwd mapping, teardown), [`local`] is `local.py`, [`registry`] is
//! `process_registry*.py`, and [`capture`] holds output capture shared by every backend.
//! Only the `local` backend is implemented; the other upstream names resolve to an explicit
//! "not ported" error rather than falling back to local.

pub mod backend;
pub mod capture;
pub mod local;
#[cfg(unix)]
pub mod pty;
pub mod registry;

pub use backend::{
    BACKEND_NAMES, BackendRegistry, CommandSpec, ExecBackend, ExecError, PtyControl, RawOutcome,
    Signal, Spawned, resolve,
};
pub use capture::strip_ansi;
pub use local::LocalBackend;
#[cfg(unix)]
pub use pty::PtyQueryResponder;
pub use registry::{MAX_OUTPUT_CHARS, MAX_PROCESSES, Process, Redactor, Registry};
