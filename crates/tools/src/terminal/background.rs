//! Background processes of `terminal(background=true)`.
//!
//! The registry itself lives in `hermes-exec`; this wrapper supplies the tool-side policy it
//! must not own: credential redaction of everything that leaves it.

use std::ops::Deref;
use std::path::Path;

pub use hermes_exec::{MAX_OUTPUT_CHARS, MAX_PROCESSES, Process};

/// Redact credentials line by line, as the foreground result does.
pub(super) fn redact(text: &str) -> String {
    text.split('\n')
        .map(|line| crate::redact::file_line(line).into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A `hermes-exec` process registry whose results are redacted.
pub struct Registry(hermes_exec::Registry);

impl Default for Registry {
    fn default() -> Self {
        Self(hermes_exec::Registry::with_redactor(redact))
    }
}

impl Registry {
    /// A redacting registry that mirrors running processes to `path` (`processes.json`).
    pub fn with_checkpoint(path: impl AsRef<Path>) -> Self {
        Self(
            hermes_exec::Registry::with_redactor(redact)
                .with_checkpoint(path.as_ref().to_path_buf()),
        )
    }

    /// A registry bound to a profile's `processes.json` with live host processes recovered
    /// from a previous host/gateway instance (`recover_from_checkpoint`).
    pub fn for_profile(profile: &Path) -> Self {
        let registry = Self::with_checkpoint(profile.join("processes.json"));
        let backend: std::sync::Arc<dyn hermes_exec::ExecBackend> =
            std::sync::Arc::new(hermes_exec::LocalBackend);
        let _ = registry.recover_from_checkpoint(&backend);
        registry
    }

    /// A view of the same processes acting for `owner` (a gateway session id).
    pub fn scoped(&self, owner: &str) -> Self {
        Self(self.0.scoped(owner))
    }
}

impl Deref for Registry {
    type Target = hermes_exec::Registry;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
