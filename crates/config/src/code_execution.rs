//! The `code_execution` section of `config.yaml` for the `execute_code` tool.
//!
//! Upstream reads defaults from `tools/code_execution_tool.py` (`DEFAULT_TIMEOUT = 300`,
//! `DEFAULT_MAX_TOOL_CALLS = 50`) and the optional `code_execution.*` keys from
//! `cli-config.yaml.example` / `DEFAULT_CONFIG` (`mode`, `timeout`, `max_tool_calls`,
//! `kernel_idle_timeout`, `max_session_kernels`). Invalid values fall back to the
//! defaults with the same semantics as upstream's permissive readers.

use std::io;

use saphyr::{Scalar, Yaml};

use crate::yaml::{document_for, field, scalar};

pub const DEFAULT_TIMEOUT: u64 = 300;
pub const DEFAULT_MAX_TOOL_CALLS: usize = 50;
pub const DEFAULT_KERNEL_IDLE_TIMEOUT: u64 = 1800;
pub const DEFAULT_MAX_SESSION_KERNELS: usize = 4;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExecutionMode {
    /// Session working directory and project interpreter; the default.
    #[default]
    Project,
    /// Isolated staging directory; state still persists across cells in the kernel.
    Strict,
}

impl ExecutionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Strict => "strict",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "project" => Some(Self::Project),
            "strict" => Some(Self::Strict),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeExecutionConfig {
    pub mode: ExecutionMode,
    pub timeout: u64,
    pub max_tool_calls: usize,
    pub kernel_idle_timeout: u64,
    pub max_session_kernels: usize,
}

impl Default for CodeExecutionConfig {
    fn default() -> Self {
        Self {
            mode: ExecutionMode::Project,
            timeout: DEFAULT_TIMEOUT,
            max_tool_calls: DEFAULT_MAX_TOOL_CALLS,
            kernel_idle_timeout: DEFAULT_KERNEL_IDLE_TIMEOUT,
            max_session_kernels: DEFAULT_MAX_SESSION_KERNELS,
        }
    }
}

impl CodeExecutionConfig {
    /// Read the effective `code_execution` section. A missing or malformed section keeps
    /// the defaults; an invalid `mode` falls back to `project` as upstream logs and does.
    pub fn parse(document: &str) -> io::Result<Self> {
        let mut config = Self::default();
        let root = document_for(document)?;
        let Some(section) = root.as_ref().and_then(|root| field(root, "code_execution")) else {
            return Ok(config);
        };
        if !section.is_mapping() {
            return Ok(config);
        }
        if let Some(value) = field(section, "mode").and_then(scalar_string)
            && let Some(mode) = ExecutionMode::parse(&value)
        {
            config.mode = mode;
        }
        if let Some(value) = positive_u64(field(section, "timeout")) {
            config.timeout = value;
        }
        if let Some(value) = positive_u64(field(section, "max_tool_calls")) {
            config.max_tool_calls = value.min(usize::MAX as u64) as usize;
        }
        if let Some(value) = positive_u64(field(section, "kernel_idle_timeout")) {
            config.kernel_idle_timeout = value;
        }
        if let Some(value) = positive_u64(field(section, "max_session_kernels")) {
            config.max_session_kernels = value.min(usize::MAX as u64) as usize;
        }
        Ok(config)
    }
}

fn scalar_string(node: &Yaml<'_>) -> Option<String> {
    match scalar(node)? {
        Scalar::String(value) => Some(value.to_string()),
        _ => None,
    }
}

fn positive_u64(node: Option<&Yaml<'_>>) -> Option<u64> {
    match scalar(node?)? {
        Scalar::Integer(value) if value > 0 => Some(value as u64),
        Scalar::String(value) => value.trim().parse::<u64>().ok().filter(|value| *value > 0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_upstream() {
        assert_eq!(
            CodeExecutionConfig::parse("").unwrap(),
            CodeExecutionConfig::default()
        );
        assert_eq!(CodeExecutionConfig::default().mode, ExecutionMode::Project);
        assert_eq!(CodeExecutionConfig::default().timeout, 300);
        assert_eq!(CodeExecutionConfig::default().max_tool_calls, 50);
        assert_eq!(CodeExecutionConfig::default().kernel_idle_timeout, 1800);
        assert_eq!(CodeExecutionConfig::default().max_session_kernels, 4);
    }

    #[test]
    fn reads_section_and_falls_back_on_invalid_values() {
        let config = CodeExecutionConfig::parse(
            "code_execution:\n  mode: strict\n  timeout: 7\n  max_tool_calls: 3\n  kernel_idle_timeout: 9\n  max_session_kernels: 2\n",
        )
        .unwrap();
        assert_eq!(config.mode, ExecutionMode::Strict);
        assert_eq!(config.timeout, 7);
        assert_eq!(config.max_tool_calls, 3);
        assert_eq!(config.kernel_idle_timeout, 9);
        assert_eq!(config.max_session_kernels, 2);

        let config = CodeExecutionConfig::parse(
            "code_execution:\n  mode: sandbox\n  timeout: 0\n  max_tool_calls: nope\n",
        )
        .unwrap();
        assert_eq!(config.mode, ExecutionMode::Project);
        assert_eq!(config.timeout, 300);
        assert_eq!(config.max_tool_calls, 50);
    }
}
