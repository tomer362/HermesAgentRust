//! Injectable runtime seams for dashboard memory-provider setup and OAuth routes.
//!
//! The native port does not execute Python provider plugins. Hosts and tests can supply a
//! [`MemorySetupRunner`] (declared external dependency check/install commands) and a
//! [`MemoryProviderOAuthFlow`] (provider OAuth status/start) instead of the fail-closed defaults.

use std::path::Path;

use hermes_config::memory_provider::{find_installed_provider, provider_oauth_flow_path};
use serde_json::{Value, json};

use hermes_config::memory_setup::trim_setup_output;
pub use hermes_config::memory_setup::{
    DefaultMemorySetupRunner, MemorySetupRunner, SetupCommandOutput, SetupCommandRequest,
};

pub(super) fn command_result(
    kind: &str,
    name: &str,
    status: &str,
    command: &str,
    output: Option<&SetupCommandOutput>,
    error: Option<&str>,
) -> Value {
    json!({
        "kind": kind,
        "name": name,
        "status": status,
        "command": command,
        "returncode": output.map(|output| output.returncode),
        "stdout": output.map(|output| trim_setup_output(&output.stdout)).unwrap_or_default(),
        "stderr": trim_setup_output(error.unwrap_or_else(|| output.map(|output| output.stderr.as_str()).unwrap_or_default())),
    })
}

/// Run one setup command through *runner*, append its result row, and return its return code
/// (`None` when the runner reported an error). Sets `*executed` whenever the runner was invoked.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_setup_step(
    results: &mut Vec<Value>,
    runner: &dyn MemorySetupRunner,
    executed: &mut bool,
    kind: &str,
    name: &str,
    command: &str,
    shell: bool,
    timeout_secs: u64,
    status_of: impl Fn(bool) -> &'static str,
) -> Option<i32> {
    *executed = true;
    let request = SetupCommandRequest {
        command: command.to_owned(),
        shell,
        timeout_secs,
    };
    match runner.run(&request) {
        Ok(output) => {
            let ok = output.returncode == 0;
            results.push(command_result(
                kind,
                name,
                status_of(ok),
                command,
                Some(&output),
                None,
            ));
            Some(output.returncode)
        }
        Err(error) => {
            results.push(command_result(
                kind,
                name,
                status_of(false),
                command,
                None,
                Some(&error),
            ));
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryOAuthFlowError {
    NotFound(String),
    Unsupported(String),
    Internal(String),
}

impl MemoryOAuthFlowError {
    pub fn detail(&self) -> &str {
        match self {
            Self::NotFound(detail) | Self::Unsupported(detail) | Self::Internal(detail) => detail,
        }
    }
}

/// Provider OAuth status/start seam. Provider code is not loaded natively; the default driver
/// reports every valid provider as not supporting OAuth connect (HTTP 404).
pub trait MemoryProviderOAuthFlow: Send + Sync {
    fn status(&self, profile: &Path, provider: &str) -> Result<Value, MemoryOAuthFlowError>;
    fn start(&self, profile: &Path, provider: &str) -> Result<Value, MemoryOAuthFlowError>;
}

fn default_oauth_result(profile: &Path, provider: &str) -> Result<Value, MemoryOAuthFlowError> {
    let name = provider.trim();
    if name.is_empty() {
        return Err(MemoryOAuthFlowError::Internal(
            "memory provider name is required".to_owned(),
        ));
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err(MemoryOAuthFlowError::NotFound(format!(
            "unknown memory provider '{provider}'"
        )));
    }
    if find_installed_provider(profile, name).is_none() {
        return Err(MemoryOAuthFlowError::NotFound(format!(
            "unknown memory provider '{provider}'"
        )));
    }
    if provider_oauth_flow_path(profile, name).is_none() {
        return Err(MemoryOAuthFlowError::Unsupported(format!(
            "{provider} does not support OAuth connect"
        )));
    }
    Err(MemoryOAuthFlowError::Internal(format!(
        "{provider} OAuth flow requires the Python provider runtime, which is not loaded in this build"
    )))
}

#[derive(Default, Clone, Copy)]
pub struct DefaultMemoryOAuthFlow;

impl MemoryProviderOAuthFlow for DefaultMemoryOAuthFlow {
    fn status(&self, profile: &Path, provider: &str) -> Result<Value, MemoryOAuthFlowError> {
        default_oauth_result(profile, provider)
    }

    fn start(&self, profile: &Path, provider: &str) -> Result<Value, MemoryOAuthFlowError> {
        default_oauth_result(profile, provider)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_oauth_driver_is_fail_closed_and_uses_installed_metadata() {
        let driver = DefaultMemoryOAuthFlow;
        let profile = tempfile::tempdir().unwrap();
        let unknown = driver.status(profile.path(), "fake").unwrap_err();
        assert!(matches!(unknown, MemoryOAuthFlowError::NotFound(_)));

        let plugin = profile.path().join("plugins/fake");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("__init__.py"), "# MemoryProvider\n").unwrap();
        let unsupported = driver.status(profile.path(), "fake").unwrap_err();
        assert!(matches!(unsupported, MemoryOAuthFlowError::Unsupported(_)));
        assert!(
            unsupported
                .detail()
                .contains("does not support OAuth connect")
        );

        std::fs::write(plugin.join("oauth_flow.py"), "raise RuntimeError()\n").unwrap();
        let runtime = driver.start(profile.path(), "fake").unwrap_err();
        assert!(matches!(runtime, MemoryOAuthFlowError::Internal(_)));
        assert!(runtime.detail().contains("Python provider runtime"));
        let malformed = driver.status(profile.path(), "bad.name").unwrap_err();
        assert!(matches!(malformed, MemoryOAuthFlowError::NotFound(_)));
    }
}
