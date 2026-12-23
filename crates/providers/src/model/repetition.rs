//! Repetition-loop detection shared with the runtime (`hermes_runtime::reliability::repetition`).
//!
//! The implementation lives in the runtime so provider adapters and the native turn loop use
//! one conservative detector and stream watch.

pub(super) use hermes_runtime::reliability::repetition::{
    RunawayStreamWatch, STOP_PATH_MIN_CHARS, is_repetition_dominated, is_runaway_repetition,
};
