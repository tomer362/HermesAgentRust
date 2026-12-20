//! MCP server configuration parsing for the bounded stdio client core.
//!
//! Mirrors upstream `tools/mcp/config.py` + `tools/mcp/common.py`: reads `mcp_servers:` from
//! the profile config, resolves `${VAR}` / `${env:VAR}` and Cursor context placeholders,
//! honours `enabled` / legacy `disabled`, per-server and global tool timeouts and the
//! `tools.include` / `tools.exclude` filters (exact names and fnmatch-style globs).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_config::credentials::ProfileEnv;
use hermes_config::profile_config;
use hermes_config::schema::{Config, Value as SchemaValue};

pub const DEFAULT_CONNECT_TIMEOUT_SECS: f64 = 60.0;
pub const DEFAULT_TOOL_TIMEOUT_SECS: f64 = 300.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustTier {
    Full,
    Untrusted,
}

impl TrustTier {
    fn parse(value: Option<&SchemaValue>) -> Self {
        match value {
            None | Some(SchemaValue::Null) => Self::Full,
            Some(SchemaValue::Str(text)) => match text.trim().to_ascii_lowercase().as_str() {
                "full" => Self::Full,
                "untrusted" => Self::Untrusted,
                _ => Self::Untrusted,
            },
            Some(_) => Self::Untrusted,
        }
    }
}

/// `tools.include` / `tools.exclude` filter. `include` wins when present; an explicit empty
/// include list registers nothing (upstream issue #12865).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolFilter {
    pub include: Option<Vec<String>>,
    pub exclude: Vec<String>,
}

impl ToolFilter {
    pub fn matches(&self, tool_name: &str) -> bool {
        if let Some(include) = &self.include {
            matches_filter(tool_name, include)
        } else {
            !matches_filter(tool_name, &self.exclude)
        }
    }
}

/// Exact names match literally; entries containing `*`, `?` or `[` are case-sensitive globs.
pub fn matches_filter(tool_name: &str, patterns: &[String]) -> bool {
    if patterns.iter().any(|pattern| pattern == tool_name) {
        return true;
    }
    patterns.iter().any(|pattern| {
        if !pattern.contains(['*', '?', '[']) {
            return false;
        }
        globset::GlobBuilder::new(pattern)
            .literal_separator(false)
            .build()
            .map(|glob| glob.compile_matcher().is_match(tool_name))
            .unwrap_or(false)
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct ServerConfig {
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub enabled: bool,
    pub tool_timeout: Duration,
    pub connect_timeout: Duration,
    pub tool_filter: ToolFilter,
    pub trust: TrustTier,
}

impl ServerConfig {
    /// Defaults for a stdio server whose `command` is already resolved.
    pub fn for_command(command: impl Into<String>) -> Self {
        Self {
            command: Some(command.into()),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            enabled: true,
            tool_timeout: Duration::from_secs_f64(DEFAULT_TOOL_TIMEOUT_SECS),
            connect_timeout: Duration::from_secs_f64(DEFAULT_CONNECT_TIMEOUT_SECS),
            tool_filter: ToolFilter::default(),
            trust: TrustTier::Full,
        }
    }

    pub fn is_stdio(&self) -> bool {
        self.url.is_none() && self.command.is_some()
    }
}

/// Parse `mcp_servers` from config YAML using the process environment for interpolation.
pub fn parse_servers(source: &str) -> BTreeMap<String, ServerConfig> {
    parse_servers_with(source, &|name| std::env::var(name).ok(), None)
}

/// Load `mcp_servers` from a profile's `config.yaml`, resolving references through the
/// profile `.env` (with process-environment fallback) without mutating the environment.
pub fn load_servers(profile: &Path) -> BTreeMap<String, ServerConfig> {
    let source = profile_config::read_config(profile).unwrap_or_default();
    let profile_env = ProfileEnv::load(profile);
    parse_servers_with(
        &source,
        &|name| profile_env.resolve(name, |var| std::env::var(var).ok()),
        None,
    )
}

/// Parse `mcp_servers` with an explicit environment resolver and optional workspace folder.
pub fn parse_servers_with(
    source: &str,
    env: &dyn Fn(&str) -> Option<String>,
    workspace_folder: Option<&Path>,
) -> BTreeMap<String, ServerConfig> {
    let Ok(config) = Config::parse(source) else {
        return BTreeMap::new();
    };
    let workspace = workspace_folder
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let global_tool_timeout = config
        .timeouts
        .get("mcp")
        .and_then(|mcp| mcp.get("tool_call"))
        .and_then(numeric_positive);
    let Some(entries) = config.mcp_servers.as_map() else {
        return BTreeMap::new();
    };
    let mut servers = BTreeMap::new();
    for (name, value) in entries {
        if let Some(server) = parse_server(value, env, &workspace, global_tool_timeout) {
            servers.insert(name.clone(), server);
        }
    }
    servers
}

fn parse_server(
    entry: &SchemaValue,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
    global_tool_timeout: Option<f64>,
) -> Option<ServerConfig> {
    let map = entry.as_map()?;
    let text = |key: &str| -> Option<String> {
        let value = map.get(key)?;
        let raw = string_like(value)?;
        Some(render_text(&raw, env, workspace).text)
    };
    let command = text("command").map(|value| value.trim().to_owned());
    let url = text("url").map(|value| value.trim().to_owned());
    let args = string_list(map.get("args"), env, workspace);
    let cwd = text("cwd")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let mut parsed_env = BTreeMap::new();
    if let Some(SchemaValue::Map(values)) = map.get("env") {
        for (key, value) in values {
            let Some(raw) = string_like(value) else {
                continue;
            };
            let rendered = render_text(&raw, env, workspace);
            // A whole-value unset reference counts as absent so the baseline env stays in place.
            if !rendered.whole_unset {
                parsed_env.insert(key.clone(), rendered.text);
            }
        }
    }
    let mut headers = BTreeMap::new();
    if let Some(SchemaValue::Map(values)) = map.get("headers") {
        for (key, value) in values {
            let Some(raw) = string_like(value) else {
                continue;
            };
            let rendered = render_text(&raw, env, workspace);
            headers.insert(key.clone(), rendered.text);
        }
    }
    let enabled = boolish(map.get("enabled"), true) && !boolish(map.get("disabled"), false);
    let tool_timeout = map
        .get("timeout")
        .and_then(numeric_positive)
        .or(global_tool_timeout)
        .unwrap_or(DEFAULT_TOOL_TIMEOUT_SECS);
    let connect_timeout = map
        .get("connect_timeout")
        .and_then(numeric_positive)
        .unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS);
    let tool_filter = parse_tool_filter(map.get("tools"));
    let trust = TrustTier::parse(map.get("trust"));
    Some(ServerConfig {
        command,
        args,
        env: parsed_env,
        cwd,
        url,
        headers,
        enabled,
        tool_timeout: Duration::from_secs_f64(tool_timeout),
        connect_timeout: Duration::from_secs_f64(connect_timeout),
        tool_filter,
        trust,
    })
}

fn parse_tool_filter(tools: Option<&SchemaValue>) -> ToolFilter {
    let Some(SchemaValue::Map(filter)) = tools else {
        return ToolFilter::default();
    };
    let include = match filter.get("include") {
        Some(SchemaValue::Str(value)) => Some(vec![value.clone()]),
        Some(SchemaValue::Seq(items)) => Some(
            items
                .iter()
                .filter_map(|item| match item {
                    SchemaValue::Str(text) => Some(text.clone()),
                    SchemaValue::Int(number) => Some(number.to_string()),
                    SchemaValue::Float(number) => Some(number.to_string()),
                    SchemaValue::Bool(flag) => Some(flag.to_string()),
                    _ => None,
                })
                .collect(),
        ),
        Some(SchemaValue::Null) | None => None,
        Some(_) => None,
    };
    let exclude = match filter.get("exclude") {
        Some(SchemaValue::Str(value)) => vec![value.clone()],
        Some(SchemaValue::Seq(items)) => items
            .iter()
            .filter_map(|item| match item {
                SchemaValue::Str(text) => Some(text.clone()),
                SchemaValue::Int(number) => Some(number.to_string()),
                SchemaValue::Float(number) => Some(number.to_string()),
                SchemaValue::Bool(flag) => Some(flag.to_string()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    ToolFilter { include, exclude }
}

fn string_list(
    value: Option<&SchemaValue>,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
) -> Vec<String> {
    let Some(SchemaValue::Seq(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let raw = string_like(item)?;
            Some(render_text(&raw, env, workspace).text)
        })
        .collect()
}

fn string_like(value: &SchemaValue) -> Option<String> {
    match value {
        SchemaValue::Str(text) => Some(text.clone()),
        SchemaValue::Int(number) => Some(number.to_string()),
        SchemaValue::Float(number) => Some(number.to_string()),
        SchemaValue::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// Upstream `_parse_boolish`: absent / null / unparseable uses the default.
pub fn boolish(value: Option<&SchemaValue>, default: bool) -> bool {
    match value {
        None | Some(SchemaValue::Null) => default,
        Some(SchemaValue::Bool(flag)) => *flag,
        Some(SchemaValue::Int(number)) => *number != 0,
        Some(SchemaValue::Float(number)) => *number != 0.0,
        Some(SchemaValue::Str(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        Some(_) => default,
    }
}

/// Whether `mcp_servers.<name>` is on: absent/null/unparseable `enabled` is on, and a legacy
/// `disabled: true` wins over `enabled`.
pub fn server_enabled(entry: &SchemaValue) -> bool {
    let Some(map) = entry.as_map() else {
        return true;
    };
    boolish(map.get("enabled"), true) && !boolish(map.get("disabled"), false)
}

fn numeric_positive(value: &SchemaValue) -> Option<f64> {
    let number = match value {
        SchemaValue::Int(number) => *number as f64,
        SchemaValue::Float(number) => *number,
        SchemaValue::Str(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    (number.is_finite() && number > 0.0).then_some(number)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedText {
    pub text: String,
    pub missed: Vec<String>,
    pub whole_unset: bool,
}

/// Resolve `${VAR}`, `${env:VAR}`, `${userHome}`, `${workspaceFolder}`,
/// `${workspaceFolderBasename}` and `${pathSeparator}` placeholders (upstream
/// `_interpolate_env_vars`). Unset references keep their literal placeholder.
pub fn render_text(
    template: &str,
    env: &dyn Fn(&str) -> Option<String>,
    workspace: &Path,
) -> RenderedText {
    let mut out = String::with_capacity(template.len());
    let mut missed = Vec::new();
    let mut rest = template;
    let mut replaced_any = false;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let placeholder = &rest[start..start + 2 + end + 1];
        let inner = after[..end].trim();
        let ref_name = inner.strip_prefix("env:").map(str::trim).unwrap_or(inner);
        let resolved = if let Some(value) = context_var(inner, workspace) {
            Some(value)
        } else if ref_name.is_empty() {
            None
        } else {
            env(ref_name).filter(|value| !value.is_empty())
        };
        match resolved {
            Some(value) => {
                out.push_str(&value);
                replaced_any = true;
            }
            None => {
                missed.push(placeholder.to_owned());
                out.push_str(placeholder);
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    let whole_unset = !replaced_any && missed.len() == 1 && missed[0] == template;
    RenderedText {
        text: out,
        missed,
        whole_unset,
    }
}

fn context_var(name: &str, workspace: &Path) -> Option<String> {
    match name {
        "userHome" => std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .ok()
            .filter(|value| !value.is_empty()),
        "workspaceFolder" => Some(workspace.to_string_lossy().into_owned()),
        "workspaceFolderBasename" => workspace
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .or_else(|| Some(workspace.to_string_lossy().into_owned())),
        "pathSeparator" | "/" => Some(std::path::MAIN_SEPARATOR.to_string()),
        _ => None,
    }
}

/// Dotted paths of string config values carrying leading/trailing whitespace (advisory, never
/// logged with their values).
pub fn hidden_whitespace_paths(entry: &SchemaValue) -> Vec<String> {
    fn walk(value: &SchemaValue, path: &str, out: &mut Vec<String>) {
        match value {
            SchemaValue::Str(text) if text != text.trim() => out.push(path.to_owned()),
            SchemaValue::Map(map) => {
                for (key, value) in map {
                    let next = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    walk(value, &next, out);
                }
            }
            SchemaValue::Seq(items) => {
                for (index, value) in items.iter().enumerate() {
                    walk(value, &format!("{path}[{index}]"), out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(entry, "", &mut out);
    out
}

/// Parse a profile's `mcp_servers` and return `(name, issues)` for entries with hidden
/// whitespace. Kept separate from `load_servers` so warnings never print secrets.
pub fn load_whitespace_warnings(profile: &Path) -> Vec<(String, Vec<String>)> {
    let source = profile_config::read_config(profile).unwrap_or_default();
    let Ok(config) = Config::parse(&source) else {
        return Vec::new();
    };
    let Some(entries) = config.mcp_servers.as_map() else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|(name, value)| {
            let paths = hidden_whitespace_paths(value);
            (!paths.is_empty()).then(|| (name.clone(), paths))
        })
        .collect()
}
