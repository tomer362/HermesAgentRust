//! Per-profile terminal policy scope (upstream `terminal_backends.terminal_scope`).
//!
//! Multiplexed surfaces serve several profiles from one process. A bound scope carries the active
//! profile's COMPLETE `TERMINAL_*` policy: reads resolve only from it (omitted keys yield the
//! default, never the ambient process environment), and an unresolvable policy installs a refusal
//! so execution fails closed instead of inheriting the launch profile's backend.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::credentials::ProfileEnv;
use crate::document::parse_document;
use crate::terminal::{TerminalConfig, terminal_config_env_map, terminal_policy_env_value};

const DEFAULT_DOCKER_IMAGE: &str = "nousresearch/hermes-sandbox:desktop";
const DEFAULT_VERCEL_IMAGE: &str = "vercel/sandbox/universal:latest";

/// The routed profile's terminal policy could not be read or parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalPolicyUnavailable(pub String);

impl fmt::Display for TerminalPolicyUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "terminal policy unavailable: {}", self.0)
    }
}

impl std::error::Error for TerminalPolicyUnavailable {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalScope {
    /// Complete effective `TERMINAL_*` mapping.
    Policy(BTreeMap<String, String>),
    /// Marker scope installed when policy resolution failed (empty map + reason).
    Refusal(String),
}

impl TerminalScope {
    pub fn policy(mapping: BTreeMap<String, String>) -> Self {
        Self::Policy(mapping)
    }

    pub fn refusal(reason: impl Into<String>) -> Self {
        Self::Refusal(reason.into())
    }

    pub fn is_refusal(&self) -> bool {
        matches!(self, Self::Refusal(_))
    }

    pub fn get(&self, name: &str) -> Result<Option<String>, TerminalPolicyUnavailable> {
        match self {
            Self::Policy(mapping) => Ok(mapping.get(name).cloned()),
            Self::Refusal(reason) => Err(TerminalPolicyUnavailable(format!(
                "terminal policy unavailable for this profile: {reason}"
            ))),
        }
    }
}

thread_local! {
    static SCOPES: RefCell<Vec<TerminalScope>> = const { RefCell::new(Vec::new()) };
}

/// Token returned by [`set_terminal_scope`]; restore with [`reset_terminal_scope`].
pub struct TerminalScopeToken {
    depth: usize,
}

/// Install `scope` as the current thread's terminal policy (a `None` clears to ambient env
/// behavior). Returns a token for [`reset_terminal_scope`].
pub fn set_terminal_scope(scope: Option<TerminalScope>) -> TerminalScopeToken {
    SCOPES.with(|stack| {
        let mut stack = stack.borrow_mut();
        let depth = stack.len();
        if let Some(scope) = scope {
            stack.push(scope);
        }
        TerminalScopeToken { depth }
    })
}

pub fn reset_terminal_scope(token: TerminalScopeToken) {
    SCOPES.with(|stack| {
        let mut stack = stack.borrow_mut();
        if token.depth < stack.len() {
            stack.truncate(token.depth);
        }
    });
}

/// Active scope on this thread, or `None` when no scope is bound.
pub fn get_terminal_scope() -> Option<TerminalScope> {
    SCOPES.with(|stack| stack.borrow().last().cloned())
}

/// Fail closed when the active scope is a refusal.
pub fn enforce_no_refusal() -> Result<(), TerminalPolicyUnavailable> {
    match get_terminal_scope() {
        Some(TerminalScope::Refusal(reason)) => Err(TerminalPolicyUnavailable(format!(
            "terminal policy unavailable for this profile: {reason}"
        ))),
        _ => Ok(()),
    }
}

/// Authoritative read of a `TERMINAL_*` variable. No scope: the caller-supplied ambient lookup
/// (usually the process environment), then `default`. Policy scope: only the policy; a missing
/// key yields `default`. Refusal scope: fail closed.
pub fn terminal_env_with(
    name: &str,
    default: &str,
    ambient: impl Fn(&str) -> Option<String>,
) -> Result<String, TerminalPolicyUnavailable> {
    match get_terminal_scope() {
        None => Ok(ambient(name).unwrap_or_else(|| default.to_owned())),
        Some(scope) => Ok(scope
            .get(name)?
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| default.to_owned())),
    }
}

/// Scope-aware read against the process environment.
pub fn terminal_env(name: &str, default: &str) -> Result<String, TerminalPolicyUnavailable> {
    terminal_env_with(name, default, |key| std::env::var(key).ok())
}

fn default_policy() -> BTreeMap<String, String> {
    let defaults = TerminalConfig::default();
    let mut scope = BTreeMap::new();
    for (key, env_var) in terminal_config_env_map() {
        scope.insert(env_var.to_owned(), default_env_value(&defaults, key));
    }
    scope.insert("TERMINAL_ENV".to_owned(), "local".to_owned());
    scope.insert("TERMINAL_MODAL_MODE".to_owned(), "auto".to_owned());
    scope.insert("TERMINAL_SSH_PORT".to_owned(), "22".to_owned());
    scope.insert("TERMINAL_TIMEOUT".to_owned(), "180".to_owned());
    scope.insert(
        "TERMINAL_DOCKER_IMAGE".to_owned(),
        DEFAULT_DOCKER_IMAGE.to_owned(),
    );
    scope.insert("TERMINAL_DOCKER_FORWARD_ENV".to_owned(), "[]".to_owned());
    scope.insert("TERMINAL_DOCKER_ENV".to_owned(), "{}".to_owned());
    scope.insert("TERMINAL_DOCKER_VOLUMES".to_owned(), "[]".to_owned());
    scope.insert("TERMINAL_DOCKER_EXTRA_ARGS".to_owned(), "[]".to_owned());
    scope.insert("TERMINAL_ENV_PASSTHROUGH".to_owned(), "[]".to_owned());
    scope.insert("TERMINAL_SHELL_INIT_FILES".to_owned(), "[]".to_owned());
    scope.insert("TERMINAL_SSH_HOST".to_owned(), String::new());
    scope.insert("TERMINAL_SSH_USER".to_owned(), String::new());
    scope.insert("TERMINAL_SSH_KEY".to_owned(), String::new());
    scope.insert("TERMINAL_SSH_PERSISTENT".to_owned(), "True".to_owned());
    scope.insert(
        "TERMINAL_VERCEL_IMAGE".to_owned(),
        DEFAULT_VERCEL_IMAGE.to_owned(),
    );
    scope.insert("TERMINAL_DOCKER_IMAGE_PINNED".to_owned(), "0".to_owned());
    scope
}

fn default_env_value(config: &TerminalConfig, key: &str) -> String {
    match key {
        "backend" => config.backend.clone(),
        "modal_mode" => config.modal_mode.clone(),
        "degraded_mode" => config.degraded_mode.clone(),
        "cwd" => config.cwd.clone(),
        "temp_dir" => config.temp_dir.clone(),
        "timeout" => config.timeout.to_string(),
        "lifetime_seconds" => config.lifetime_seconds.to_string(),
        "process_wait_auto_notify" => bool_text(config.process_wait_auto_notify),
        "home_mode" => config.home_mode.clone(),
        "docker_image" => config.docker_image.clone(),
        "docker_forward_env" => json_text(&config.docker_forward_env),
        "docker_env" => serde_json::to_string(&config.docker_env).unwrap_or_else(|_| "{}".into()),
        "modal_image" => config.modal_image.clone(),
        "daytona_image" => config.daytona_image.clone(),
        "vercel_image" => config.vercel_image.clone(),
        "vercel_runtime" => config.vercel_runtime.clone(),
        "container_cpu" => config.container_cpu.to_string(),
        "container_memory" => config.container_memory.to_string(),
        "container_disk" => config.container_disk.to_string(),
        "container_persistent" => bool_text(config.container_persistent),
        "docker_volumes" => json_text(&config.docker_volumes),
        "docker_mount_cwd_to_workspace" => bool_text(config.docker_mount_cwd_to_workspace),
        "docker_network" => bool_text(config.docker_network),
        "docker_extra_args" => json_text(&config.docker_extra_args),
        "docker_shm_size" => config.docker_shm_size.clone(),
        "docker_run_as_host_user" => bool_text(config.docker_run_as_host_user),
        "docker_snap_compat" => bool_text(config.docker_snap_compat),
        "docker_persist_across_processes" => bool_text(config.docker_persist_across_processes),
        "docker_shared_container_key" => config.docker_shared_container_key.clone(),
        "docker_orphan_reaper" => bool_text(config.docker_orphan_reaper),
        "sandbox_dir" => String::new(),
        "persistent_shell" => bool_text(config.persistent_shell),
        "local_persistent" => bool_text(config.local_persistent),
        "home_mode_extra" => String::new(),
        "ssh_host" => config.ssh_host.clone(),
        "ssh_user" => config.ssh_user.clone(),
        "ssh_port" => config.ssh_port.to_string(),
        "ssh_key" => config.ssh_key.clone(),
        "ssh_persistent" => bool_text(config.ssh_persistent),
        "ssh_agent" => config.ssh_agent.clone(),
        "ssh_options" => json_text(&config.ssh_options),
        "credential_files" => json_text(&config.credential_files),
        "env_passthrough" => json_text(&config.env_passthrough),
        "shell_init_files" => json_text(&config.shell_init_files),
        "auto_source_bashrc" => bool_text(config.auto_source_bashrc),
        _ => String::new(),
    }
}

fn bool_text(value: bool) -> String {
    if value { "True" } else { "False" }.to_owned()
}

fn json_text<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "[]".into())
}

fn apply_mapping(scope: &mut BTreeMap<String, String>, mapping: &serde_json::Map<String, Value>) {
    let by_key: BTreeMap<&str, &str> = terminal_config_env_map().collect();
    for (key, value) in mapping {
        if value.is_null() {
            continue;
        }
        if key == "cwd"
            && matches!(
                value.as_str().unwrap_or_default().trim(),
                "." | "auto" | "cwd"
            )
        {
            continue;
        }
        let Some(env_var) = by_key.get(key.as_str()) else {
            continue;
        };
        scope.insert((*env_var).to_owned(), terminal_policy_env_value(value));
    }
}

/// Build the COMPLETE effective `TERMINAL_*` policy for a profile home:
/// code defaults <- profile `.env` `TERMINAL_*` <- `env_overlay` <- profile `config.yaml`
/// `terminal:`. Present-but-unparseable config fails closed with
/// [`TerminalPolicyUnavailable`]; an unreadable profile `.env` also fails closed.
pub fn build_profile_terminal_scope(
    profile_root: &Path,
    env_overlay: Option<&BTreeMap<String, String>>,
) -> Result<BTreeMap<String, String>, TerminalPolicyUnavailable> {
    let mut scope = default_policy();
    let mut image_pinned = false;
    let env_path = profile_root.join(".env");
    if env_path.exists() {
        let text = fs::read_to_string(&env_path).map_err(|error| {
            TerminalPolicyUnavailable(format!("cannot read {}: {error}", env_path.display()))
        })?;
        let env = ProfileEnv::parse(&text).resolved_assignments(|_| None);
        for (key, value) in env {
            if key.starts_with("TERMINAL_") {
                if key == "TERMINAL_DOCKER_IMAGE" {
                    image_pinned = true;
                }
                scope.insert(key, value);
            }
        }
    }
    if let Some(overlay) = env_overlay {
        let default_image = scope
            .get("TERMINAL_DOCKER_IMAGE")
            .cloned()
            .unwrap_or_else(|| DEFAULT_DOCKER_IMAGE.to_owned());
        for (key, value) in overlay {
            if key.starts_with("TERMINAL_") && key != "TERMINAL_DOCKER_IMAGE_PINNED" {
                if key == "TERMINAL_DOCKER_IMAGE" && value != &default_image {
                    image_pinned = true;
                }
                scope.insert(key.clone(), value.clone());
            }
        }
    }
    let config_path = profile_root.join("config.yaml");
    if config_path.exists() {
        let text = fs::read_to_string(&config_path).map_err(|error| {
            TerminalPolicyUnavailable(format!(
                "cannot resolve terminal config in {}: {error}",
                profile_root.display()
            ))
        })?;
        let document = parse_document(&text).map_err(|error| {
            TerminalPolicyUnavailable(format!("cannot parse {}: {error}", config_path.display()))
        })?;
        if let Some(terminal) = document.get("terminal").and_then(Value::as_object) {
            if terminal.contains_key("docker_image") {
                image_pinned = true;
            }
            apply_mapping(&mut scope, terminal);
        }
    }
    scope.insert(
        "TERMINAL_DOCKER_IMAGE_PINNED".to_owned(),
        if image_pinned { "1" } else { "0" }.to_owned(),
    );
    Ok(scope)
}

/// The profile's policy, or a refusal scope when it cannot be resolved. Never fails.
pub fn prepare_profile_terminal_scope(
    profile_root: &Path,
    env_overlay: Option<&BTreeMap<String, String>>,
) -> TerminalScope {
    match build_profile_terminal_scope(profile_root, env_overlay) {
        Ok(policy) => TerminalScope::Policy(policy),
        Err(error) => TerminalScope::Refusal(error.0),
    }
}

/// Build and install a profile's terminal policy, returning the reset token.
pub fn install_profile_terminal_scope(
    profile_root: &Path,
    env_overlay: Option<&BTreeMap<String, String>>,
) -> TerminalScopeToken {
    set_terminal_scope(Some(prepare_profile_terminal_scope(
        profile_root,
        env_overlay,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn profile(contents: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in contents {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        dir
    }

    #[test]
    fn no_scope_reads_ambient_and_bound_scope_never_leaks_it() {
        let ambient = |name: &str| (name == "TERMINAL_ENV").then(|| "docker".to_owned());
        assert_eq!(
            terminal_env_with("TERMINAL_ENV", "local", ambient).unwrap(),
            "docker"
        );
        let mut policy = BTreeMap::new();
        policy.insert("TERMINAL_ENV".to_owned(), "local".to_owned());
        let token = set_terminal_scope(Some(TerminalScope::policy(policy)));
        assert_eq!(
            terminal_env_with("TERMINAL_ENV", "local", ambient).unwrap(),
            "local"
        );
        // Omitted keys get the default, never the ambient value.
        assert_eq!(
            terminal_env_with("TERMINAL_SSH_HOST", "", ambient).unwrap(),
            ""
        );
        reset_terminal_scope(token);
        assert_eq!(
            terminal_env_with("TERMINAL_ENV", "local", ambient).unwrap(),
            "docker"
        );
    }

    #[test]
    fn refusal_scope_fails_closed() {
        let token = set_terminal_scope(Some(TerminalScope::refusal("broken config")));
        let error =
            terminal_env_with("TERMINAL_ENV", "local", |_| Some("local".into())).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("terminal policy unavailable for this profile")
        );
        assert!(error.to_string().contains("broken config"));
        assert!(enforce_no_refusal().is_err());
        reset_terminal_scope(token);
        assert!(enforce_no_refusal().is_ok());
    }

    #[test]
    fn profile_scope_is_total_and_profile_isolated() {
        let home = profile(&[
            (
                ".env",
                "TERMINAL_ENV=docker\nTERMINAL_DOCKER_VOLUMES=[\"/host/a:/data\"]\n",
            ),
            (
                "config.yaml",
                "terminal:\n  backend: ssh\n  ssh_host: box\n  ssh_user: dev\n  ssh_agent: /run/agent.sock\n  ssh_options: [ServerAliveInterval=15]\n  credential_files: [creds/oauth.json]\n  docker_forward_env: [TOKEN, HOME]\n  docker_env:\n    FOO: bar\n  docker_image: pinned/img:1\n",
            ),
        ]);
        let scope = build_profile_terminal_scope(home.path(), None).unwrap();
        assert_eq!(scope["TERMINAL_ENV"], "ssh");
        assert_eq!(scope["TERMINAL_SSH_HOST"], "box");
        assert_eq!(scope["TERMINAL_SSH_PORT"], "22");
        assert_eq!(scope["TERMINAL_SSH_USER"], "dev");
        assert_eq!(scope["TERMINAL_SSH_KEY"], "");
        assert_eq!(scope["TERMINAL_SSH_AGENT"], "/run/agent.sock");
        assert_eq!(
            scope["TERMINAL_SSH_OPTIONS"],
            "[\"ServerAliveInterval=15\"]"
        );
        assert_eq!(scope["TERMINAL_CREDENTIAL_FILES"], "[\"creds/oauth.json\"]");
        assert_eq!(scope["TERMINAL_DOCKER_IMAGE_PINNED"], "1");
        assert_eq!(scope["TERMINAL_DOCKER_IMAGE"], "pinned/img:1");
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&scope["TERMINAL_DOCKER_FORWARD_ENV"]).unwrap(),
            vec!["TOKEN", "HOME"]
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&scope["TERMINAL_DOCKER_ENV"]).unwrap(),
            serde_json::json!({"FOO": "bar"})
        );
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&scope["TERMINAL_DOCKER_VOLUMES"]).unwrap(),
            vec!["/host/a:/data"]
        );
        // Another profile omitting keys gets defaults, not this profile's values.
        let other = profile(&[("config.yaml", "terminal:\n  backend: local\n")]);
        let other_scope = build_profile_terminal_scope(other.path(), None).unwrap();
        assert_eq!(other_scope["TERMINAL_SSH_HOST"], "");
        assert_eq!(other_scope["TERMINAL_SSH_AGENT"], "");
        assert_eq!(other_scope["TERMINAL_SSH_OPTIONS"], "[]");
        assert_eq!(other_scope["TERMINAL_CREDENTIAL_FILES"], "[]");
        assert_eq!(other_scope["TERMINAL_DOCKER_VOLUMES"], "[]");
        assert_eq!(other_scope["TERMINAL_DOCKER_SHARED_CONTAINER_KEY"], "");
        assert_eq!(other_scope["TERMINAL_DOCKER_IMAGE_PINNED"], "0");
    }

    #[test]
    fn overlay_wins_over_dotenv_but_yaml_wins_over_overlay() {
        let home = profile(&[
            (
                ".env",
                "TERMINAL_TIMEOUT=20\nTERMINAL_SSH_HOST=dotenv-box\n",
            ),
            ("config.yaml", "terminal:\n  timeout: 90\n"),
        ]);
        let mut overlay = BTreeMap::new();
        overlay.insert("TERMINAL_TIMEOUT".to_owned(), "30".to_owned());
        overlay.insert("TERMINAL_SSH_HOST".to_owned(), "launch-box".to_owned());
        overlay.insert("TERMINAL_DOCKER_IMAGE_PINNED".to_owned(), "1".to_owned());
        let scope = build_profile_terminal_scope(home.path(), Some(&overlay)).unwrap();
        assert_eq!(scope["TERMINAL_TIMEOUT"], "90");
        assert_eq!(scope["TERMINAL_SSH_HOST"], "launch-box");
        assert_eq!(scope["TERMINAL_DOCKER_IMAGE_PINNED"], "0");
    }

    #[test]
    fn malformed_or_unreadable_profile_config_refuses() {
        let home = profile(&[("config.yaml", "terminal: [unclosed\n")]);
        let error = build_profile_terminal_scope(home.path(), None).unwrap_err();
        assert!(error.0.contains("cannot parse"));
        let scope = prepare_profile_terminal_scope(home.path(), None);
        assert!(scope.is_refusal());
        let token = set_terminal_scope(Some(scope));
        assert!(terminal_env("TERMINAL_ENV", "local").is_err());
        reset_terminal_scope(token);
    }

    #[test]
    fn install_and_reset_is_nested() {
        let a = profile(&[(
            "config.yaml",
            "terminal:\n  backend: local\n  timeout: 11\n",
        )]);
        let b = profile(&[("config.yaml", "terminal:\n  backend: ssh\n  ssh_host: h\n")]);
        let t1 = install_profile_terminal_scope(a.path(), None);
        assert_eq!(terminal_env("TERMINAL_TIMEOUT", "").unwrap(), "11");
        let t2 = install_profile_terminal_scope(b.path(), None);
        assert_eq!(terminal_env("TERMINAL_ENV", "").unwrap(), "ssh");
        reset_terminal_scope(t2);
        assert_eq!(terminal_env("TERMINAL_ENV", "").unwrap(), "local");
        reset_terminal_scope(t1);
        assert_eq!(get_terminal_scope(), None);
        let _ = Arc::new(());
    }
}
