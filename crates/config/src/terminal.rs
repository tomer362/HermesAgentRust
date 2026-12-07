use std::io;

use saphyr::Scalar;

use crate::yaml::{document_for, field, scalar};

/// The `terminal` section settings the port can read: the execution backend (upstream's
/// `TERMINAL_ENV`, default `local`), the default command timeout, the configured cwd, the
/// sandbox home mode, environment lifetime, auto-notify for waits, client env passthrough and
/// Docker cwd mounting. Backend-dependent values are parsed but only `backend` and `timeout`
/// drive behavior today.
#[derive(Clone, Debug, PartialEq)]
pub struct TerminalConfig {
    pub backend: String,
    pub timeout: u64,
    pub cwd: String,
    pub home_mode: String,
    pub lifetime_seconds: u64,
    pub process_wait_auto_notify: bool,
    pub client_env_passthrough: Vec<String>,
    pub docker_mount_cwd_to_workspace: bool,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            backend: "local".into(),
            timeout: 180,
            cwd: ".".into(),
            home_mode: "auto".into(),
            lifetime_seconds: 300,
            process_wait_auto_notify: true,
            client_env_passthrough: Vec::new(),
            docker_mount_cwd_to_workspace: false,
        }
    }
}

impl TerminalConfig {
    /// A missing or non-mapping `terminal` section keeps every default; malformed scalars keep
    /// their own default instead of failing the whole section.
    pub fn parse(document: &str) -> io::Result<Self> {
        let mut config = Self::default();
        let root = document_for(document)?;
        let Some(section) = root
            .as_ref()
            .and_then(|root| field(root, "terminal"))
            .filter(|section| section.is_mapping())
        else {
            return Ok(config);
        };
        if let Some(node) = field(section, "backend") {
            match scalar(node) {
                Some(Scalar::String(text)) if !text.trim().is_empty() => {
                    config.backend = text.trim().to_owned();
                }
                Some(Scalar::Boolean(flag)) => {
                    config.backend = if flag { "True" } else { "False" }.to_owned();
                }
                Some(Scalar::Integer(number)) => config.backend = number.to_string(),
                _ => {}
            }
        }
        if let Some(Scalar::Integer(number)) = field(section, "timeout").and_then(scalar)
            && number > 0
        {
            config.timeout = number as u64;
        }
        if let Some(Scalar::String(text)) = field(section, "cwd").and_then(scalar)
            && !text.trim().is_empty()
        {
            config.cwd = text.trim().to_owned();
        }
        if let Some(Scalar::String(text)) = field(section, "home_mode").and_then(scalar)
            && !text.trim().is_empty()
        {
            config.home_mode = text.trim().to_ascii_lowercase();
        }
        if let Some(Scalar::Integer(number)) = field(section, "lifetime_seconds").and_then(scalar)
            && number > 0
        {
            config.lifetime_seconds = number as u64;
        }
        if let Some(flag) = field(section, "process_wait_auto_notify").and_then(truthy) {
            config.process_wait_auto_notify = flag;
        }
        if let Some(flag) = field(section, "docker_mount_cwd_to_workspace").and_then(truthy) {
            config.docker_mount_cwd_to_workspace = flag;
        }
        if let Some(node) = field(section, "client_env_passthrough")
            && let Some(sequence) = node.as_sequence()
        {
            config.client_env_passthrough = sequence
                .iter()
                .filter_map(|item| match scalar(item) {
                    Some(Scalar::String(text)) if !text.trim().is_empty() => {
                        Some(text.trim().to_owned())
                    }
                    _ => None,
                })
                .collect();
        }
        Ok(config)
    }
}

/// A YAML 1.1-style flag; `None` (null, a list, an unknown word) keeps the field's default.
fn truthy(node: &saphyr::Yaml<'_>) -> Option<bool> {
    match scalar(node) {
        Some(Scalar::Boolean(value)) => Some(value),
        Some(Scalar::Integer(value)) => Some(value != 0),
        Some(Scalar::String(text)) => match text.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_local() {
        assert_eq!(TerminalConfig::parse("").unwrap().backend, "local");
        assert_eq!(
            TerminalConfig::parse("terminal:\n  cwd: .\n")
                .unwrap()
                .backend,
            "local"
        );
        assert_eq!(
            TerminalConfig::parse("terminal:\n  backend: ''\n")
                .unwrap()
                .backend,
            "local"
        );
    }

    #[test]
    fn reads_the_backend() {
        assert_eq!(
            TerminalConfig::parse("terminal:\n  backend: docker\n")
                .unwrap()
                .backend,
            "docker"
        );
    }
    #[test]
    fn reads_timeout_and_cwd() {
        let config = TerminalConfig::parse("terminal:\n  timeout: 42\n  cwd: /work\n").unwrap();
        assert_eq!(config.timeout, 42);
        assert_eq!(config.cwd, "/work");
        let invalid = TerminalConfig::parse("terminal:\n  timeout: 0\n").unwrap();
        assert_eq!(invalid.timeout, 180);
    }

    #[test]
    fn reads_flags_lifetime_and_passthrough() {
        let config = TerminalConfig::parse(
            "terminal:\n  home_mode: MANUAL\n  lifetime_seconds: 120\n  process_wait_auto_notify: false\n  client_env_passthrough: [A, B]\n  docker_mount_cwd_to_workspace: yes\n",
        )
        .unwrap();
        assert_eq!(config.home_mode, "manual");
        assert_eq!(config.lifetime_seconds, 120);
        assert!(!config.process_wait_auto_notify);
        assert_eq!(config.client_env_passthrough, vec!["A", "B"]);
        assert!(config.docker_mount_cwd_to_workspace);
    }

    #[test]
    fn null_or_unknown_flags_keep_their_defaults() {
        let config = TerminalConfig::parse(
            "terminal:\n  process_wait_auto_notify: maybe\n  docker_mount_cwd_to_workspace:\n",
        )
        .unwrap();
        assert!(config.process_wait_auto_notify);
        assert!(!config.docker_mount_cwd_to_workspace);
    }

    #[test]
    fn defaults_agree_with_the_typed_schema() {
        let schema = crate::schema::Config::default().terminal;
        let config = TerminalConfig::default();
        assert_eq!(config.backend, schema.backend);
        assert_eq!(config.timeout as i64, schema.timeout);
        assert_eq!(config.cwd, schema.cwd);
        assert_eq!(config.home_mode, schema.home_mode);
        assert_eq!(config.lifetime_seconds as i64, schema.lifetime_seconds);
        assert_eq!(
            config.process_wait_auto_notify,
            schema.process_wait_auto_notify
        );
        assert_eq!(config.client_env_passthrough, schema.client_env_passthrough);
        assert_eq!(
            config.docker_mount_cwd_to_workspace,
            schema.docker_mount_cwd_to_workspace
        );
    }
}
