//! Known MCP presets and the manifest-backed optional-MCP catalog.
//!
//! Bounded port of upstream `hermes_cli/mcp_config.py::_MCP_PRESETS` and
//! `hermes_cli/mcp_catalog.py`: validated `manifest.yaml` entries under
//! `HERMES_OPTIONAL_MCPS` (or a source checkout's `optional-mcps/`) can be listed and
//! translated into `mcp_servers.<name>` config blocks. Git-clone bootstrap installs stay in the
//! CLI/catalog gaps; every manifest field that reaches `config.yaml` is shape-checked here.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

pub const CATALOG_ENV: &str = "HERMES_OPTIONAL_MCPS";
const MANIFEST_VERSION: u64 = 1;
const MANIFEST_OAUTH_KEYS: [&str; 6] = [
    "client_id",
    "client_secret",
    "redirect_host",
    "redirect_port",
    "scope",
    "flow",
];

/// A known CLI preset that fills in transport details when none were given explicitly.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Preset {
    pub name: String,
    pub description: String,
    pub url: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
}

/// Built-in presets mirroring upstream `_MCP_PRESETS` (`--preset codex`).
pub fn builtin_presets() -> Vec<Preset> {
    vec![Preset {
        name: "codex".to_owned(),
        description: "Codex CLI MCP server".to_owned(),
        url: None,
        command: Some("codex".to_owned()),
        args: vec!["mcp-server".to_owned()],
    }]
}

pub fn find_preset(name: &str) -> Option<Preset> {
    let trimmed = name.trim();
    builtin_presets()
        .into_iter()
        .find(|preset| preset.name == trimmed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    Stdio,
    Http,
}

impl TransportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportSpec {
    pub kind: TransportKind,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub url: Option<String>,
    pub version: Option<String>,
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvVarSpec {
    pub name: String,
    pub prompt: String,
    pub required: bool,
    pub secret: bool,
    pub default: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthSpec {
    /// `api_key`, `oauth` or `none`.
    pub kind: String,
    pub env: Vec<EnvVarSpec>,
    pub provider: Option<String>,
    pub scopes: Vec<String>,
    pub env_var: Option<String>,
    /// Pre-registered OAuth keys copied verbatim to `mcp_servers.<name>.oauth`.
    pub oauth: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolsSpec {
    pub default_enabled: Option<Vec<String>>,
    pub default_excluded: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallSpec {
    pub url: String,
    pub ref_name: String,
    pub bootstrap: Vec<String>,
}

/// Composer-suggestion metadata from a manifest `suggest:` block (desktop brand pills).
/// Every field is bounded data; matching keywords/hosts are normalized lowercase.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SuggestSpec {
    pub keywords: Vec<String>,
    pub hosts: Vec<String>,
    pub applications: Vec<String>,
    pub examples: Vec<String>,
    pub requires_app: bool,
}

impl SuggestSpec {
    pub fn to_json(&self) -> Value {
        json!({
            "keywords": self.keywords,
            "hosts": self.hosts,
            "applications": self.applications,
            "examples": self.examples,
            "requires_app": self.requires_app,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogEntry {
    pub name: String,
    pub description: String,
    pub source: String,
    pub transport: TransportSpec,
    pub auth: AuthSpec,
    pub connector_slug: Option<String>,
    pub tools: ToolsSpec,
    pub install: Option<InstallSpec>,
    pub post_install: String,
    pub suggest: Option<SuggestSpec>,
    pub manifest_path: PathBuf,
}

impl CatalogEntry {
    /// Environment variable names a caller must provide or find in the profile's env.
    pub fn required_env_keys(&self) -> Vec<String> {
        self.auth
            .env
            .iter()
            .filter(|spec| spec.required)
            .map(|spec| spec.name.clone())
            .collect()
    }

    pub fn all_env_keys(&self) -> Vec<String> {
        self.auth.env.iter().map(|spec| spec.name.clone()).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticKind {
    FutureManifest,
    Invalid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogDiagnostic {
    pub entry: String,
    pub kind: DiagnosticKind,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogError {
    pub message: String,
    pub future_manifest: bool,
    /// Closed failure-class name for install diagnostics (upstream
    /// `shared_metrics_contract.EXTENSION_MCP_FAILURE_CLASSES`).
    pub failure_class: String,
}

impl CatalogError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            future_manifest: false,
            failure_class: "config_invalid".to_owned(),
        }
    }

    fn future(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            future_manifest: true,
            failure_class: "config_invalid".to_owned(),
        }
    }

    /// Manifest/install error carrying a specific failure class and default message shape.
    pub fn with_failure_class(
        message: impl Into<String>,
        failure_class: impl Into<String>,
    ) -> Self {
        Self {
            message: message.into(),
            future_manifest: false,
            failure_class: failure_class.into(),
        }
    }
}

impl fmt::Display for CatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CatalogError {}

/// Root of the optional-MCP manifest directory: `HERMES_OPTIONAL_MCPS` when set, else a
/// source checkout's `optional-mcps/` directory next to this crate.
pub fn catalog_root() -> Option<PathBuf> {
    if let Ok(value) = std::env::var(CATALOG_ENV) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("optional-mcps");
    checkout.is_dir().then_some(checkout)
}

pub fn list_catalog() -> Vec<CatalogEntry> {
    let Some(root) = catalog_root() else {
        return Vec::new();
    };
    list_catalog_in(&root).0
}

pub fn catalog_diagnostics() -> Vec<CatalogDiagnostic> {
    let Some(root) = catalog_root() else {
        return Vec::new();
    };
    list_catalog_in(&root).1
}

pub fn get_entry(name: &str) -> Option<CatalogEntry> {
    let root = catalog_root()?;
    get_entry_in(&root, name)
}

pub fn get_entry_in(root: &Path, name: &str) -> Option<CatalogEntry> {
    let wanted = name.trim().strip_prefix("official/").unwrap_or(name.trim());
    list_catalog_in(root)
        .0
        .into_iter()
        .find(|entry| entry.name == wanted)
}

/// List valid catalog entries sorted by directory/name, plus diagnostics for skipped manifests.
pub fn list_catalog_in(root: &Path) -> (Vec<CatalogEntry>, Vec<CatalogDiagnostic>) {
    let mut entries = Vec::new();
    let mut diagnostics = Vec::new();
    let Ok(read) = std::fs::read_dir(root) else {
        return (entries, diagnostics);
    };
    let mut children: Vec<PathBuf> = read
        .filter_map(|item| item.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .collect();
    children.sort();
    for child in children {
        let manifest = child.join("manifest.yaml");
        if !manifest.is_file() {
            continue;
        }
        let label = child
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("entry")
            .to_owned();
        match parse_manifest(&manifest) {
            Ok(entry) => entries.push(entry),
            Err(error) => diagnostics.push(CatalogDiagnostic {
                entry: label,
                kind: if error.future_manifest {
                    DiagnosticKind::FutureManifest
                } else {
                    DiagnosticKind::Invalid
                },
                message: error.message,
            }),
        }
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    (entries, diagnostics)
}

pub fn parse_manifest(path: &Path) -> Result<CatalogEntry, CatalogError> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        CatalogError::new(format!("failed to read {}: {error}", path.display()))
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let value = crate::skills_tool::yaml_to_json(text).ok_or_else(|| {
        CatalogError::new(format!("{}: manifest is not valid YAML", path.display()))
    })?;
    parse_manifest_value(path, &value)
}

fn parse_manifest_value(path: &Path, value: &Value) -> Result<CatalogEntry, CatalogError> {
    let Some(root) = value.as_object() else {
        return Err(CatalogError::new(format!(
            "{}: manifest must be a mapping",
            path.display()
        )));
    };
    let version = root.get("manifest_version").and_then(Value::as_u64);
    if version != Some(MANIFEST_VERSION) {
        let shown = root
            .get("manifest_version")
            .map(Value::to_string)
            .unwrap_or_else(|| "missing".to_owned());
        return Err(CatalogError::future(format!(
            "{}: manifest_version {shown} unsupported (this Hermes understands version {MANIFEST_VERSION})",
            path.display()
        )));
    }
    let name = root
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(CatalogError::new(format!(
            "{}: invalid or missing 'name'",
            path.display()
        )));
    }
    let description = root
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if description.is_empty() {
        return Err(CatalogError::new(format!(
            "{}: 'description' required",
            path.display()
        )));
    }
    // Validation order mirrors upstream: transport, auth, tools, suggest/connector, install.
    let transport = parse_transport(path, root.get("transport"))?;
    let auth = parse_auth(path, root.get("auth"), &name, transport.kind)?;
    let tools = parse_tools(path, root.get("tools"))?;
    let suggest = parse_suggest(path, root.get("suggest"))?;
    let connector_slug = parse_connector_slug(path, root.get("connector_slug"))?;
    let install = parse_install(path, root.get("install"))?;
    Ok(CatalogEntry {
        name,
        description,
        source: root
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned(),
        transport,
        auth,
        connector_slug,
        tools,
        install,
        post_install: root
            .get("post_install")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        suggest,
        manifest_path: path.to_path_buf(),
    })
}

fn require_mapping<'a>(
    path: &Path,
    key: &str,
    raw: Option<&'a Value>,
) -> Result<&'a Map<String, Value>, CatalogError> {
    let Some(value) = raw else {
        return Err(CatalogError::new(format!(
            "{}: '{key}' must be a mapping",
            path.display()
        )));
    };
    value
        .as_object()
        .ok_or_else(|| CatalogError::new(format!("{}: '{key}' must be a mapping", path.display())))
}

fn optional_mapping(
    path: &Path,
    key: &str,
    raw: Option<&Value>,
) -> Result<Map<String, Value>, CatalogError> {
    match raw {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(value) => value.as_object().cloned().ok_or_else(|| {
            CatalogError::new(format!("{}: '{key}' must be a mapping", path.display()))
        }),
    }
}

fn string_list(
    path: &Path,
    key: &str,
    raw: Option<&Value>,
    non_empty: bool,
) -> Result<Vec<String>, CatalogError> {
    match raw {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(CatalogError::new(format!(
                        "{}: {key} must be a list of strings",
                        path.display()
                    )));
                };
                if non_empty && text.trim().is_empty() {
                    return Err(CatalogError::new(format!(
                        "{}: {key} must be a list of non-empty strings",
                        path.display()
                    )));
                }
                out.push(text.to_owned());
            }
            Ok(out)
        }
        Some(_) => Err(CatalogError::new(format!(
            "{}: {key} must be a list of strings",
            path.display()
        ))),
    }
}

fn parse_transport(path: &Path, raw: Option<&Value>) -> Result<TransportSpec, CatalogError> {
    let mapping = require_mapping(path, "transport", raw)?;
    let kind = match mapping.get("type").and_then(Value::as_str) {
        Some("stdio") => TransportKind::Stdio,
        Some("http") => TransportKind::Http,
        _ => {
            return Err(CatalogError::new(format!(
                "{}: transport.type must be 'stdio' or 'http'",
                path.display()
            )));
        }
    };
    let args = string_list(path, "transport.args", mapping.get("args"), false)?;
    let mut env = BTreeMap::new();
    if let Some(raw_env) = mapping.get("env").filter(|value| !value.is_null()) {
        let Some(map) = raw_env.as_object() else {
            return Err(CatalogError::new(format!(
                "{}: transport.env must be a mapping of string to string",
                path.display()
            )));
        };
        for (key, value) in map {
            let Some(value) = value.as_str() else {
                return Err(CatalogError::new(format!(
                    "{}: transport.env must be a mapping of string to string",
                    path.display()
                )));
            };
            env.insert(key.clone(), value.to_owned());
        }
    }
    let text = |key: &str| mapping.get(key).and_then(Value::as_str).map(str::to_owned);
    let transport = TransportSpec {
        kind,
        command: text("command"),
        args,
        url: text("url"),
        version: text("version"),
        env,
    };
    if kind == TransportKind::Stdio
        && transport
            .command
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
    {
        return Err(CatalogError::new(format!(
            "{}: stdio transport requires 'command'",
            path.display()
        )));
    }
    if kind == TransportKind::Http
        && transport
            .url
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
    {
        return Err(CatalogError::new(format!(
            "{}: http transport requires 'url'",
            path.display()
        )));
    }
    Ok(transport)
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn parse_env_spec(path: &Path, raw: &Value) -> Result<EnvVarSpec, CatalogError> {
    let Some(map) = raw.as_object() else {
        return Err(CatalogError::new(format!(
            "{}: env entry must be a mapping",
            path.display()
        )));
    };
    let name = map.get("name").and_then(Value::as_str).unwrap_or("");
    if !valid_env_name(name) {
        return Err(CatalogError::new(format!(
            "{}: invalid env var name: {name:?}",
            path.display()
        )));
    }
    Ok(EnvVarSpec {
        name: name.to_owned(),
        prompt: map
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or(name)
            .to_owned(),
        required: map.get("required").and_then(Value::as_bool).unwrap_or(true),
        secret: map.get("secret").and_then(Value::as_bool).unwrap_or(true),
        default: map
            .get("default")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    })
}

fn env_refs(text: &str) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            break;
        };
        let name = &after[..end];
        if valid_env_name(name) {
            refs.insert(name.to_owned());
        }
        rest = &after[end + 1..];
    }
    refs
}

fn parse_auth(
    path: &Path,
    raw: Option<&Value>,
    name: &str,
    transport: TransportKind,
) -> Result<AuthSpec, CatalogError> {
    let mapping = optional_mapping(path, "auth", raw)?;
    let kind = mapping
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("none")
        .to_owned();
    if !matches!(kind.as_str(), "api_key" | "oauth" | "none") {
        return Err(CatalogError::new(format!(
            "{}: auth.type must be 'api_key'|'oauth'|'none'",
            path.display()
        )));
    }
    let mut env = Vec::new();
    if let Some(raw_env) = mapping.get("env").filter(|value| !value.is_null()) {
        let Some(items) = raw_env.as_array() else {
            return Err(CatalogError::new(format!(
                "{}: auth.env must be a list",
                path.display()
            )));
        };
        for item in items {
            env.push(parse_env_spec(path, item)?);
        }
    }
    if transport == TransportKind::Http && kind == "api_key" {
        let required_key = env_key_for_server(name);
        if !env.iter().any(|spec| spec.name == required_key) {
            return Err(CatalogError::new(format!(
                "{}: http + api_key auth requires auth.env to declare '{required_key}' (the key the Authorization header references)",
                path.display()
            )));
        }
    }
    let oauth_raw = mapping.get("oauth").cloned().unwrap_or(Value::Null);
    let oauth_map = match &oauth_raw {
        Value::Null => Map::new(),
        Value::Object(map) => map.clone(),
        _ => {
            return Err(CatalogError::new(format!(
                "{}: auth.oauth must be a mapping",
                path.display()
            )));
        }
    };
    if !oauth_map.is_empty() && kind != "oauth" {
        return Err(CatalogError::new(format!(
            "{}: auth.oauth is only valid with auth.type 'oauth'",
            path.display()
        )));
    }
    let mut oauth = BTreeMap::new();
    for (key, value) in &oauth_map {
        if !MANIFEST_OAUTH_KEYS.contains(&key.as_str()) {
            return Err(CatalogError::new(format!(
                "{}: auth.oauth allows string/int values for {MANIFEST_OAUTH_KEYS:?} only (unknown: {key})",
                path.display()
            )));
        }
        let valid = value.is_string() || value.as_i64().is_some() || value.as_u64().is_some();
        if !valid {
            return Err(CatalogError::new(format!(
                "{}: auth.oauth allows string/int values for {MANIFEST_OAUTH_KEYS:?} only",
                path.display()
            )));
        }
        if key == "flow" && !matches!(value.as_str(), Some("browser" | "device")) {
            return Err(CatalogError::new(format!(
                "{}: auth.oauth.flow must be 'browser' or 'device'",
                path.display()
            )));
        }
        oauth.insert(key.clone(), value.clone());
    }
    let declared: BTreeSet<&str> = env.iter().map(|spec| spec.name.as_str()).collect();
    let mut undeclared = BTreeSet::new();
    for value in oauth.values() {
        if let Some(text) = value.as_str() {
            for reference in env_refs(text) {
                if !declared.contains(reference.as_str()) {
                    undeclared.insert(reference);
                }
            }
        }
    }
    if !undeclared.is_empty() {
        return Err(CatalogError::new(format!(
            "{}: auth.oauth references env vars not declared in auth.env: {:?}",
            path.display(),
            undeclared
        )));
    }
    Ok(AuthSpec {
        kind,
        env,
        provider: mapping
            .get("provider")
            .and_then(Value::as_str)
            .map(str::to_owned),
        scopes: string_list(path, "auth.scopes", mapping.get("scopes"), false)?,
        env_var: mapping
            .get("env_var")
            .and_then(Value::as_str)
            .map(str::to_owned),
        oauth,
    })
}

fn parse_tools(path: &Path, raw: Option<&Value>) -> Result<ToolsSpec, CatalogError> {
    let mapping = optional_mapping(path, "tools", raw)?;
    let default_enabled = if mapping.get("default_enabled").is_none_or(Value::is_null) {
        None
    } else {
        Some(string_list(
            path,
            "tools.default_enabled",
            mapping.get("default_enabled"),
            false,
        )?)
    };
    let default_excluded = if mapping.get("default_excluded").is_none_or(Value::is_null) {
        None
    } else {
        Some(string_list(
            path,
            "tools.default_excluded",
            mapping.get("default_excluded"),
            false,
        )?)
    };
    if default_enabled.is_some() && default_excluded.is_some() {
        return Err(CatalogError::new(format!(
            "{}: tools.default_enabled and tools.default_excluded are mutually exclusive",
            path.display()
        )));
    }
    Ok(ToolsSpec {
        default_enabled,
        default_excluded,
    })
}

fn parse_suggest(path: &Path, raw: Option<&Value>) -> Result<Option<SuggestSpec>, CatalogError> {
    let Some(raw) = raw.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let Some(map) = raw.as_object() else {
        return Err(CatalogError::new(format!(
            "{}: 'suggest' must be a mapping",
            path.display()
        )));
    };
    let keywords = string_list(path, "suggest.keywords", map.get("keywords"), true)?;
    let hosts = string_list(path, "suggest.hosts", map.get("hosts"), true)?;
    let applications = parse_suggest_applications(path, map.get("applications"))?;
    let examples = string_list(path, "suggest.examples", map.get("examples"), true)?;
    if examples.len() > 6
        || examples
            .iter()
            .any(|example| example.chars().count() > 240 || example.chars().any(char::is_control))
    {
        return Err(CatalogError::new(format!(
            "{}: suggest.examples allows at most 6 single-line examples of 240 characters",
            path.display()
        )));
    }
    let requires_app = match map.get("requires_app") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(CatalogError::new(format!(
                "{}: suggest.requires_app must be a boolean, with applications when true",
                path.display()
            )));
        }
    };
    if requires_app && applications.is_empty() {
        return Err(CatalogError::new(format!(
            "{}: suggest.requires_app must be a boolean, with applications when true",
            path.display()
        )));
    }
    if keywords.is_empty() && hosts.is_empty() && applications.is_empty() {
        return Err(CatalogError::new(format!(
            "{}: 'suggest' requires at least one keyword, host or application",
            path.display()
        )));
    }
    Ok(Some(SuggestSpec {
        keywords: keywords
            .into_iter()
            .map(|keyword| keyword.trim().to_lowercase())
            .collect(),
        hosts: hosts
            .into_iter()
            .map(|host| {
                host.trim()
                    .to_lowercase()
                    .trim_start_matches('.')
                    .to_owned()
            })
            .collect(),
        applications,
        examples,
        requires_app,
    }))
}

fn parse_suggest_applications(
    path: &Path,
    raw: Option<&Value>,
) -> Result<Vec<String>, CatalogError> {
    let Some(raw) = raw.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(items) = raw.as_array() else {
        return Err(CatalogError::new(format!(
            "{}: suggest.applications must be a list of at most 16 app labels",
            path.display()
        )));
    };
    if items.len() > 16 {
        return Err(CatalogError::new(format!(
            "{}: suggest.applications must be a list of at most 16 app labels",
            path.display()
        )));
    }
    let mut labels = Vec::with_capacity(items.len());
    for item in items {
        let Some(label) = item.as_str() else {
            return Err(CatalogError::new(format!(
                "{}: suggest.applications must contain safe app labels (1–80 characters)",
                path.display()
            )));
        };
        let valid_chars = label.len() <= 80
            && label == label.trim()
            && !label.contains("..")
            && !label.contains(" --")
            && label
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphanumeric())
            && label
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '.' | '_' | '+' | '-'));
        if !valid_chars {
            return Err(CatalogError::new(format!(
                "{}: suggest.applications must contain safe app labels (1–80 characters)",
                path.display()
            )));
        }
        labels.push(label.to_owned());
    }
    Ok(labels)
}

fn parse_connector_slug(path: &Path, raw: Option<&Value>) -> Result<Option<String>, CatalogError> {
    let Some(value) = raw.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let Some(text) = value.as_str() else {
        return Err(CatalogError::new(format!(
            "{}: connector_slug must be a hosted connector slug",
            path.display()
        )));
    };
    let mut chars = text.chars();
    let valid = chars
        .next()
        .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-');
    if !valid {
        return Err(CatalogError::new(format!(
            "{}: connector_slug must be a hosted connector slug",
            path.display()
        )));
    }
    Ok(Some(text.to_owned()))
}

fn parse_install(path: &Path, raw: Option<&Value>) -> Result<Option<InstallSpec>, CatalogError> {
    let Some(raw) = raw.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let Some(mapping) = raw.as_object() else {
        return Err(CatalogError::new(format!(
            "{}: 'install' must be a mapping",
            path.display()
        )));
    };
    if mapping.get("type").and_then(Value::as_str) != Some("git") {
        return Err(CatalogError::new(format!(
            "{}: install.type must be 'git' (got {:?})",
            path.display(),
            mapping.get("type")
        )));
    }
    let url = mapping
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let ref_name = mapping
        .get("ref")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if url.is_empty() || ref_name.is_empty() {
        return Err(CatalogError::new(format!(
            "{}: install.url and install.ref are required",
            path.display()
        )));
    }
    let bootstrap = string_list(path, "install.bootstrap", mapping.get("bootstrap"), false)?;
    Ok(Some(InstallSpec {
        url,
        ref_name,
        bootstrap,
    }))
}

/// The `MCP_<NAME>_API_KEY` env var an HTTP api_key catalog entry stores its token in.
pub fn env_key_for_server(name: &str) -> String {
    let suffix: String = name
        .to_uppercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    format!("MCP_{}_API_KEY", suffix.trim_matches('_'))
}

/// Tool selection block a manifest declares for install/reinstall fallback.
pub fn default_tools_filter(entry: &CatalogEntry) -> Option<Value> {
    if let Some(excluded) = &entry.tools.default_excluded {
        Some(json!({"exclude": excluded}))
    } else {
        entry
            .tools
            .default_enabled
            .as_ref()
            .map(|enabled| json!({"include": enabled}))
    }
}

/// Replace literal `${NAME}` references with a collected non-secret value.
pub fn inline_env_value(value: &mut Value, name: &str, replacement: &str) {
    match value {
        Value::String(text) => {
            *text = text.replace(&format!("${{{name}}}"), replacement);
        }
        Value::Array(items) => {
            for item in items {
                inline_env_value(item, name, replacement);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                inline_env_value(item, name, replacement);
            }
        }
        _ => {}
    }
}

fn expand_install_dir(value: &str, install_dir: Option<&Path>) -> Result<String, CatalogError> {
    const VAR: &str = "${INSTALL_DIR}";
    if !value.contains(VAR) {
        return Ok(value.to_owned());
    }
    let Some(install_dir) = install_dir else {
        return Err(CatalogError::new(format!(
            "manifest references {VAR} but no install block exists"
        )));
    };
    let base = install_dir.to_string_lossy();
    if let Some(rest) = value.strip_prefix(VAR) {
        if rest.is_empty() {
            return Ok(base.into_owned());
        }
        let separator = rest.chars().next().filter(|ch| *ch == '/' || *ch == '\\');
        let rest = separator.map_or(rest, |_| &rest[1..]);
        if separator.is_some() {
            if base.contains('\\') {
                return Ok(format!("{base}\\{}", rest.replace('/', "\\")));
            }
            return Ok(format!("{base}/{}", rest.replace('\\', "/")));
        }
        return Ok(format!("{base}{rest}"));
    }
    Ok(value.replace(VAR, &base))
}

/// Translate a catalog manifest into the `mcp_servers.<name>` config block.
pub fn build_server_config(
    entry: &CatalogEntry,
    install_dir: Option<&Path>,
) -> Result<Value, CatalogError> {
    let mut config = Map::new();
    match entry.transport.kind {
        TransportKind::Stdio => {
            let command = expand_install_dir(
                entry.transport.command.as_deref().unwrap_or(""),
                install_dir,
            )?;
            config.insert("command".to_owned(), json!(command));
            if !entry.transport.args.is_empty() {
                let mut args = Vec::with_capacity(entry.transport.args.len());
                for arg in &entry.transport.args {
                    args.push(json!(expand_install_dir(arg, install_dir)?));
                }
                config.insert("args".to_owned(), Value::Array(args));
            }
            if !entry.transport.env.is_empty() {
                config.insert(
                    "env".to_owned(),
                    serde_json::to_value(&entry.transport.env)
                        .map_err(|error| CatalogError::new(error.to_string()))?,
                );
            }
        }
        TransportKind::Http => {
            config.insert(
                "url".to_owned(),
                json!(entry.transport.url.clone().unwrap_or_default()),
            );
            if entry.auth.kind == "oauth" {
                config.insert("auth".to_owned(), json!("oauth"));
                if !entry.auth.oauth.is_empty() {
                    let mut oauth = Map::new();
                    for (key, value) in &entry.auth.oauth {
                        oauth.insert(key.clone(), value.clone());
                    }
                    config.insert("oauth".to_owned(), Value::Object(oauth));
                }
            } else if entry.auth.kind == "api_key" {
                let key = env_key_for_server(&entry.name);
                config.insert(
                    "headers".to_owned(),
                    json!({"Authorization": format!("Bearer ${{{key}}}")}),
                );
            }
        }
    }
    Ok(Value::Object(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_manifest(root: &Path, dir: &str, body: &str) -> PathBuf {
        let entry = root.join(dir);
        std::fs::create_dir_all(&entry).unwrap();
        let path = entry.join("manifest.yaml");
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn builtin_presets_include_codex() {
        let preset = find_preset("codex").expect("codex preset");
        assert_eq!(preset.command.as_deref(), Some("codex"));
        assert_eq!(preset.args, ["mcp-server"]);
        assert!(find_preset("missing").is_none());
        assert!(
            builtin_presets()
                .iter()
                .any(|preset| preset.name == "codex")
        );
    }

    #[test]
    fn parses_stdio_and_http_manifests_and_builds_config() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(
            root.path(),
            "demo",
            r#"
manifest_version: 1
name: demo
description: Demo MCP
source: https://example.test
transport:
  type: stdio
  command: npx
  args: ["-y", "demo-mcp"]
  env:
    DEMO_MODE: "1"
auth:
  type: none
tools:
  default_enabled: ["echo"]
"#,
        );
        write_manifest(
            root.path(),
            "secure",
            r#"
manifest_version: 1
name: secure
description: OAuth HTTP MCP
transport:
  type: http
  url: https://mcp.example.test/mcp
auth:
  type: oauth
  env:
    - name: SECURE_CLIENT_SECRET
      prompt: Client secret
      secret: true
  oauth:
    client_id: secure-client
    client_secret: "${SECURE_CLIENT_SECRET}"
    scope: read
"#,
        );
        let (entries, diagnostics) = list_catalog_in(root.path());
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["demo", "secure"]
        );
        let demo = get_entry_in(root.path(), "official/demo").unwrap();
        assert_eq!(demo.transport.kind, TransportKind::Stdio);
        assert_eq!(demo.transport.args, ["-y", "demo-mcp"]);
        assert_eq!(demo.required_env_keys(), Vec::<String>::new());
        let config = build_server_config(&demo, None).unwrap();
        assert_eq!(config["command"], json!("npx"));
        assert_eq!(config["args"], json!(["-y", "demo-mcp"]));
        assert_eq!(config["env"], json!({"DEMO_MODE": "1"}));
        assert_eq!(
            default_tools_filter(&demo),
            Some(json!({"include": ["echo"]}))
        );

        let secure = get_entry_in(root.path(), "secure").unwrap();
        assert_eq!(secure.transport.kind, TransportKind::Http);
        assert_eq!(secure.required_env_keys(), ["SECURE_CLIENT_SECRET"]);
        let config = build_server_config(&secure, None).unwrap();
        assert_eq!(config["url"], json!("https://mcp.example.test/mcp"));
        assert_eq!(config["auth"], json!("oauth"));
        assert_eq!(config["oauth"]["client_id"], json!("secure-client"));
        assert_eq!(
            config["oauth"]["client_secret"],
            json!("${SECURE_CLIENT_SECRET}")
        );
    }

    #[test]
    fn http_api_key_requires_declared_bearer_key_and_builds_reference() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(
            root.path(),
            "good",
            r#"
manifest_version: 1
name: my-srv
description: Keyed MCP
transport: {type: http, url: "https://mcp.example.test/mcp"}
auth:
  type: api_key
  env:
    - name: MCP_MY_SRV_API_KEY
      prompt: API key
"#,
        );
        write_manifest(
            root.path(),
            "bad",
            r#"
manifest_version: 1
name: bad-srv
description: Wrong key name
transport: {type: http, url: "https://mcp.example.test/mcp"}
auth:
  type: api_key
  env:
    - name: OTHER_KEY
"#,
        );
        let (entries, diagnostics) = list_catalog_in(root.path());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "my-srv");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].kind, DiagnosticKind::Invalid);
        assert!(
            diagnostics[0].message.contains("MCP_BAD_SRV_API_KEY"),
            "{}",
            diagnostics[0].message
        );
        let config = build_server_config(&entries[0], None).unwrap();
        assert_eq!(
            config["headers"],
            json!({"Authorization": "Bearer ${MCP_MY_SRV_API_KEY}"})
        );
        assert_eq!(env_key_for_server("my-srv"), "MCP_MY_SRV_API_KEY");
    }

    #[test]
    fn rejects_future_versions_bad_oauth_refs_and_conflicting_tools() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(
            root.path(),
            "future",
            "manifest_version: 2\nname: future\ndescription: Future\ntransport: {type: stdio, command: x}\n",
        );
        write_manifest(
            root.path(),
            "undeclared",
            r#"
manifest_version: 1
name: undeclared
description: Undeclared ref
transport: {type: http, url: "https://mcp.example.test/mcp"}
auth:
  type: oauth
  env:
    - name: CLIENT_ID
  oauth:
    client_secret: "${MISSING_SECRET}"
"#,
        );
        write_manifest(
            root.path(),
            "tools",
            r#"
manifest_version: 1
name: tools
description: Both filters
transport: {type: stdio, command: x}
tools:
  default_enabled: [a]
  default_excluded: [b]
"#,
        );
        let (entries, diagnostics) = list_catalog_in(root.path());
        assert!(entries.is_empty());
        assert_eq!(diagnostics.len(), 3);
        let future = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.entry == "future")
            .unwrap();
        assert_eq!(future.kind, DiagnosticKind::FutureManifest);
        let undeclared = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.entry == "undeclared")
            .unwrap();
        assert!(
            undeclared.message.contains("MISSING_SECRET"),
            "{}",
            undeclared.message
        );
        let tools = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.entry == "tools")
            .unwrap();
        assert!(tools.message.contains("mutually exclusive"));
    }

    #[test]
    fn install_dir_expansion_and_env_inlining() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(
            root.path(),
            "local",
            r#"
manifest_version: 1
name: local
description: Local clone
transport:
  type: stdio
  command: "${INSTALL_DIR}/bin/server"
  args: ["--root", "${INSTALL_DIR}"]
auth:
  type: none
install:
  type: git
  url: https://example.test/repo.git
  ref: main
"#,
        );
        let entry = get_entry_in(root.path(), "local").unwrap();
        assert!(build_server_config(&entry, None).is_err());
        let install_dir = Path::new("/tmp/mcp-install");
        let config = build_server_config(&entry, Some(install_dir)).unwrap();
        assert_eq!(config["command"], json!("/tmp/mcp-install/bin/server"));
        assert_eq!(config["args"], json!(["--root", "/tmp/mcp-install"]));

        let mut config = json!({"env": {"A": "${PUBLIC_VALUE}", "B": "keep"}});
        inline_env_value(&mut config, "PUBLIC_VALUE", "hello");
        assert_eq!(config["env"]["A"], json!("hello"));
        assert_eq!(config["env"]["B"], json!("keep"));
    }

    #[test]
    fn suggest_metadata_is_additive_bounded_and_normalized() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(
            root.path(),
            "demo",
            r#"
manifest_version: 1
name: demo
description: Demo
transport: {type: stdio, command: x}
suggest:
  keywords: ["Jira ", "confluence"]
  hosts: [".Atlassian.net", "Example.com"]
  applications: ["Blender", "Visual Studio Code"]
  examples: ["Create a scene from this sketch."]
  requires_app: true
  future_hint: ignored
"#,
        );
        let entry = get_entry_in(root.path(), "demo").unwrap();
        let suggest = entry.suggest.as_ref().unwrap();
        assert_eq!(suggest.keywords, ["jira", "confluence"]);
        assert_eq!(suggest.hosts, ["atlassian.net", "example.com"]);
        assert_eq!(suggest.applications, ["Blender", "Visual Studio Code"]);
        assert!(suggest.requires_app);
        assert_eq!(suggest.to_json()["requires_app"], json!(true));
        assert_eq!(suggest.to_json()["keywords"], json!(["jira", "confluence"]));

        for (name, body) in [
            (
                "empty",
                "manifest_version: 1\nname: empty\ndescription: E\ntransport: {type: stdio, command: x}\nsuggest: {}\n",
            ),
            (
                "bad_apps",
                "manifest_version: 1\nname: bad_apps\ndescription: E\ntransport: {type: stdio, command: x}\nsuggest: {keywords: [x], applications: [\"/Applications/Blender.app\"]}\n",
            ),
            (
                "bad_requires",
                "manifest_version: 1\nname: bad_requires\ndescription: E\ntransport: {type: stdio, command: x}\nsuggest: {keywords: [x], requires_app: true}\n",
            ),
            (
                "too_many_examples",
                "manifest_version: 1\nname: too_many_examples\ndescription: E\ntransport: {type: stdio, command: x}\nsuggest: {keywords: [x], examples: [a, b, c, d, e, f, g]}\n",
            ),
        ] {
            write_manifest(root.path(), name, body);
        }
        let (entries, diagnostics) = list_catalog_in(root.path());
        assert_eq!(entries.len(), 1);
        assert_eq!(diagnostics.len(), 4);
        for diagnostic in &diagnostics {
            assert!(diagnostic.message.contains("suggest"), "{diagnostic:?}");
        }
    }
}
