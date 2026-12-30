//! In-process Python plugin runtime seam.
//!
//! The native port has no embedded Python interpreter (no `pyo3`/embedded CPython dependency), so
//! the default `plugins.isolation: in_process` mode is discovery-only: manifests are recorded and
//! no plugin Python executes. Plugins that need live Python objects are loaded by the external
//! worker under `plugins.isolation: host`.
//!
//! An operator can explicitly request real in-process Python with
//! `plugins.in_process.enabled: true`. That request is fail-closed: unless a Rust Python embedding
//! backend is compiled in (the `in-process-python` crate feature is only the seam for such a
//! backend), the host records an explicit refusal diagnostic and executes no plugin code. It never
//! silently downgrades the request to the external worker. The safe environment and protocol
//! constants below are the contract a future embedding backend must honor.

use std::collections::BTreeMap;
use std::path::Path;

use hermes_config::document as doc;
use serde::Serialize;
use serde_json::Value;

use super::manifest::PluginManifest;
use super::worker::{WorkerConfig, build_worker_env};

/// Protocol generation for the in-process runtime subunit. Mirrors the external worker protocol;
/// an embedding backend must expose the same bounded JSON request/response semantics.
pub const IN_PROCESS_PROTOCOL: i64 = 1;

/// Environment marker for plugin code executed by an in-process embedding backend.
pub const IN_PROCESS_ENV_MARKER: &str = "HERMES_PLUGIN_IN_PROCESS";

/// Whether the profile explicitly requested the in-process Python runtime.
pub fn requested(config: &Value) -> bool {
    doc::get_path(config, "plugins.in_process.enabled")
        .ok()
        .flatten()
        .and_then(Value::as_bool)
        == Some(true)
}

/// Runtime support status for an explicit in-process request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum InProcessRuntimeStatus {
    Disabled,
    Unsupported { reason: String },
}

/// Reason the in-process Python subunit cannot activate in this build.
pub fn embedding_unavailable_reason() -> String {
    #[cfg(feature = "in-process-python")]
    {
        "the `in-process-python` feature is enabled, but no Rust Python embedding backend is linked; refusing in-process Python plugins"
            .to_owned()
    }
    #[cfg(not(feature = "in-process-python"))]
    {
        "Rust Python embedding is not available in this build (no embedded interpreter / `in-process-python` feature backend); refusing in-process Python plugins"
            .to_owned()
    }
}

/// Resolve the request status from config. No config request means the existing discovery-only
/// behavior is preserved unchanged.
pub fn status(config: &Value) -> InProcessRuntimeStatus {
    if requested(config) {
        InProcessRuntimeStatus::Unsupported {
            reason: embedding_unavailable_reason(),
        }
    } else {
        InProcessRuntimeStatus::Disabled
    }
}

/// Explicit, user-facing refusal message recorded as a host diagnostic when an operator asked for
/// in-process Python that this build cannot provide.
pub fn refusal_message(plugin_count: usize) -> String {
    format!(
        "plugins.in_process.enabled requests the in-process Python runtime, but {}. Refused {plugin_count} plugin(s); set plugins.isolation: host to run them in the external Python worker or remove plugins.in_process.enabled.",
        embedding_unavailable_reason()
    )
}

/// Fail-closed environment contract for the in-process subunit: same safe OS variable filter,
/// profile home and declared-env scope as the external worker, plus the in-process marker and
/// without the external host-process marker. Public for tests and future embedding backends.
pub fn build_in_process_env(
    profile: &Path,
    manifests: &[PluginManifest],
) -> BTreeMap<String, String> {
    let mut config = WorkerConfig::for_profile(profile).with_declared_envs(manifests);
    config.allowed_env = manifests
        .iter()
        .flat_map(PluginManifest::scoped_env_names)
        .collect();
    let mut env = build_worker_env(&config);
    env.remove("HERMES_PLUGIN_HOST_PROCESS");
    env.insert(IN_PROCESS_ENV_MARKER.to_owned(), "1".to_owned());
    env
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn explicit_request_fails_closed_and_default_stays_disabled() {
        assert_eq!(status(&json!({})), InProcessRuntimeStatus::Disabled);
        assert_eq!(
            status(&json!({"plugins": {"isolation": "in_process"}})),
            InProcessRuntimeStatus::Disabled
        );
        let status = status(&json!({"plugins": {"in_process": {"enabled": true}}}));
        match status {
            InProcessRuntimeStatus::Unsupported { reason } => {
                assert!(reason.contains("embedding"), "{reason}");
                assert!(reason.contains("in-process-python"), "{reason}");
            }
            other => panic!("expected explicit refusal, got {other:?}"),
        }
        let message = refusal_message(2);
        assert!(message.contains("Refused 2 plugin(s)"), "{message}");
        assert!(message.contains("plugins.isolation: host"), "{message}");
    }

    #[test]
    fn safe_in_process_env_keeps_only_safe_and_declared_values() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("plugins/demo");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("plugin.yaml"),
            "name: demo\nversion: 1\nrequires_env: [DEMO_TOKEN]\n",
        )
        .unwrap();
        std::fs::write(temp.path().join(".env"), "DEMO_TOKEN=profile-secret\n").unwrap();
        let manifest = super::super::manifest::discover_plugins(temp.path())
            .0
            .remove(0);
        let env = build_in_process_env(temp.path(), &[manifest]);
        assert_eq!(
            env.get(IN_PROCESS_ENV_MARKER).map(String::as_str),
            Some("1")
        );
        assert!(!env.contains_key("HERMES_PLUGIN_HOST_PROCESS"));
        assert_eq!(
            env.get("DEMO_TOKEN").map(String::as_str),
            Some("profile-secret")
        );
        assert_eq!(
            env.get("HERMES_HOME").map(String::as_str),
            Some(temp.path().to_string_lossy().as_ref())
        );
        assert!(env.keys().any(|key| key.eq_ignore_ascii_case("PATH")));
    }
}
