//! Portable Agent Plugins v1 (`plugin.json`) content adaptation.
//!
//! Bounded port of `hermes_cli/agent_plugins.py` and the portable branch of
//! `plugins_loader.py::_load_portable_plugin`: validates the in-root package manifest, loads
//! `skills/<name>/SKILL.md` skills without importing code and translates `mcp.json` stdio /
//! streamable-http servers into native MCP config maps (including `${PLUGIN_ROOT}` /
//! `${PLUGIN_DATA}` path containment and extension trust/timeout fields).

use std::fs;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub const PLUGIN_SCHEMA_V1: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
pub const MCP_SCHEMA_V1: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";
const HERMES_EXTENSION: &str = "com.nousresearch.hermes";
const PLUGIN_FIELDS: [&str; 11] = [
    "$schema",
    "name",
    "version",
    "description",
    "author",
    "homepage",
    "repository",
    "license",
    "keywords",
    "extensions",
    "skills",
];
const AUTHOR_FIELDS: [&str; 3] = ["name", "email", "url"];
const STDIO_FIELDS: [&str; 5] = ["type", "command", "args", "env", "cwd"];
const REMOTE_FIELDS: [&str; 3] = ["type", "url", "headers"];
const SERVER_DECLARATION_KEYS: [&str; 8] = [
    "app",
    "requires",
    "liveness",
    "trust",
    "timeout",
    "costs",
    "spend_limit",
    "cost_unit",
];
const MAX_SKILL_BYTES: u64 = 1024 * 1024;
const MAX_MCP_JSON_BYTES: u64 = 256 * 1024;

/// One validated portable skill (`skills/<name>/SKILL.md`).
#[derive(Clone, Debug, PartialEq)]
pub struct PortableSkill {
    pub name: String,
    pub path: PathBuf,
    pub description: String,
    pub frontmatter: Map<String, Value>,
}

/// One translated portable MCP server config.
#[derive(Clone, Debug, PartialEq)]
pub struct PortableMcpServer {
    pub name: String,
    pub config: Value,
}

/// Validated content of one portable package. `diagnostics` are non-fatal warnings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PortablePackage {
    pub namespace: String,
    pub skills: Vec<PortableSkill>,
    pub mcp_servers: Vec<PortableMcpServer>,
    pub diagnostics: Vec<String>,
}

/// Upstream `_portable_slug`.
pub fn portable_slug(key: &str) -> String {
    let slug: String = key
        .to_lowercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches(|ch| ch == '-' || ch == '_');
    if trimmed.is_empty() {
        "plugin".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Upstream `_portable_data_namespace`: `agent-plugin-<slug>-<sha256(key)[..8]>`.
pub fn portable_data_namespace(key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    let short: String = digest
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("agent-plugin-{}-{short}", portable_slug(key))
}

fn inside(path: &Path, root: &Path) -> bool {
    let Ok(root) = fs::canonicalize(root) else {
        return false;
    };
    let Ok(path) = fs::canonicalize(path) else {
        return false;
    };
    path.starts_with(root)
}

fn valid_plugin_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.contains("--")
        && !name.contains("..")
        && name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        && name
            .chars()
            .last()
            .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '-'))
}

fn valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.contains("--")
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

fn valid_str_map(value: &Value) -> bool {
    value.as_object().is_some_and(|object| {
        object
            .iter()
            .all(|(key, value)| !key.is_empty() && value.is_string())
    })
}

fn validate_manifest(root: &Path, raw: &Value) -> Result<(String, Map<String, Value>), String> {
    let Some(object) = raw.as_object() else {
        return Err("plugin.json must contain a JSON object".to_owned());
    };
    if object.get("$schema").and_then(Value::as_str) != Some(PLUGIN_SCHEMA_V1) {
        return Err(
            "plugin.json declares an unsupported or missing Agent Plugins schema".to_owned(),
        );
    }
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !valid_plugin_name(name) {
        return Err("plugin.json name does not satisfy v1 constraints".to_owned());
    }
    for field in [
        "version",
        "description",
        "homepage",
        "repository",
        "license",
    ] {
        if let Some(value) = object.get(field)
            && !value.is_string()
        {
            return Err(format!("plugin.json {field} must be a string"));
        }
    }
    if let Some(keywords) = object.get("keywords") {
        let valid = keywords
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string));
        if !valid {
            return Err("plugin.json keywords must be an array of strings".to_owned());
        }
    }
    if let Some(author) = object.get("author") {
        let Some(author) = author.as_object() else {
            return Err("plugin.json author must be an object".to_owned());
        };
        if author
            .keys()
            .any(|key| !AUTHOR_FIELDS.contains(&key.as_str()))
            || !author.values().all(Value::is_string)
        {
            return Err(
                "plugin.json author may contain only string name, email, and url fields".to_owned(),
            );
        }
    }
    if let Some(extensions) = object.get("extensions") {
        let Some(extensions) = extensions.as_object() else {
            return Err("plugin.json extensions must be an object".to_owned());
        };
        if extensions.values().any(|value| !value.is_object()) {
            return Err("plugin.json extension namespace values must be objects".to_owned());
        }
    }
    let _ = root;
    Ok((name.to_owned(), object.clone()))
}

fn parse_skill_frontmatter(text: &str) -> Result<Map<String, Value>, String> {
    let content = text.trim_start_matches('\u{feff}');
    let Some(rest) = content.strip_prefix("---") else {
        return Err("missing YAML frontmatter".to_owned());
    };
    let Some(fence) = rest.find("\n---") else {
        return Err("unterminated YAML frontmatter".to_owned());
    };
    let yaml = &rest[..fence];
    match crate::skills_tool::yaml_to_json(yaml) {
        Some(Value::Object(map)) => Ok(map),
        _ => Err("invalid YAML frontmatter: expected an object".to_owned()),
    }
}

fn validate_skill_frontmatter(
    frontmatter: &Map<String, Value>,
    directory_name: &str,
) -> Result<String, String> {
    let name = frontmatter.get("name").and_then(Value::as_str);
    if name != Some(directory_name) || !valid_skill_name(directory_name) {
        return Err(
            "name must match the directory and satisfy Agent Skills constraints".to_owned(),
        );
    }
    let description = frontmatter
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if description.is_empty() || description.chars().count() > 1024 {
        return Err("description must be a non-empty string of at most 1024 characters".to_owned());
    }
    if let Some(license) = frontmatter.get("license")
        && !license.is_string()
    {
        return Err("license must be a string".to_owned());
    }
    if let Some(compatibility) = frontmatter.get("compatibility") {
        let text = compatibility.as_str().unwrap_or_default();
        if !compatibility.is_string() || text.is_empty() || text.chars().count() > 500 {
            return Err("compatibility must be a string of 1 to 500 characters".to_owned());
        }
    }
    if let Some(metadata) = frontmatter.get("metadata")
        && !valid_str_map(metadata)
    {
        return Err("metadata must map string keys to string values".to_owned());
    }
    if let Some(tools) = frontmatter.get("allowed-tools")
        && !tools.is_string()
    {
        return Err("allowed-tools must be a string".to_owned());
    }
    Ok(description.to_owned())
}

fn discover_skills(root: &Path, diagnostics: &mut Vec<String>) -> Vec<PortableSkill> {
    let skills_root = root.join("skills");
    if !skills_root.exists() && !skills_root.is_symlink() {
        return Vec::new();
    }
    if !inside(&skills_root, root) || !skills_root.is_dir() {
        diagnostics.push("skills: skills must be an in-root directory".to_owned());
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&skills_root) else {
        diagnostics.push("skills: cannot list skills".to_owned());
        return Vec::new();
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    children.sort();
    let mut skills = Vec::new();
    for child in children {
        let skill_md = child.join("SKILL.md");
        if !child.is_dir() || !skill_md.exists() {
            continue;
        }
        let name = child
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        if !inside(&skill_md, root) || !skill_md.is_file() {
            diagnostics.push(format!(
                "skill:{name}: SKILL.md must be a regular in-root file"
            ));
            continue;
        }
        let canonical = fs::canonicalize(&skill_md).unwrap_or_else(|_| skill_md.clone());
        if fs::metadata(&canonical).is_ok_and(|metadata| metadata.len() > MAX_SKILL_BYTES) {
            diagnostics.push(format!("skill:{name}: SKILL.md exceeds 1 MiB"));
            continue;
        }
        let Ok(text) = fs::read_to_string(&canonical) else {
            diagnostics.push(format!("skill:{name}: invalid SKILL.md encoding"));
            continue;
        };
        let frontmatter = match parse_skill_frontmatter(&text) {
            Ok(frontmatter) => frontmatter,
            Err(error) => {
                diagnostics.push(format!("skill:{name}: invalid SKILL.md: {error}"));
                continue;
            }
        };
        match validate_skill_frontmatter(&frontmatter, &name) {
            Ok(description) => skills.push(PortableSkill {
                name,
                path: canonical,
                description,
                frontmatter,
            }),
            Err(error) => diagnostics.push(format!("skill:{name}: {error}")),
        }
    }
    skills
}

fn normalize_join(base: &Path, relative: &str) -> Result<PathBuf, String> {
    let mut out = base.to_path_buf();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() || !out.starts_with(base) {
                    return Err("path escapes its resolved root".to_owned());
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("path escapes its resolved root".to_owned());
            }
        }
    }
    if !out.starts_with(base) {
        return Err("path escapes its resolved root".to_owned());
    }
    Ok(out)
}

fn expand(value: &str, root: &Path, data_root: &Path) -> String {
    let expand_one = |prefix: &str, base: &Path| -> Option<String> {
        let rest = value.strip_prefix(prefix)?;
        let rest = rest.strip_prefix('/').unwrap_or(rest);
        if rest.is_empty() {
            return Some(base.to_string_lossy().into_owned());
        }
        Some(
            normalize_join(base, rest)
                .unwrap_or_else(|_| base.join(rest))
                .to_string_lossy()
                .into_owned(),
        )
    };
    if let Some(expanded) = expand_one("${PLUGIN_ROOT}", root) {
        return expanded;
    }
    if let Some(expanded) = expand_one("${PLUGIN_DATA}", data_root) {
        return expanded;
    }
    value
        .replace("${PLUGIN_ROOT}", &root.to_string_lossy())
        .replace("${PLUGIN_DATA}", &data_root.to_string_lossy())
}

fn resolve_scoped_path(
    value: &str,
    root: &Path,
    data_root: &Path,
    expand_placeholders: bool,
) -> Result<PathBuf, String> {
    let expanded = if expand_placeholders {
        expand(value, root, data_root)
    } else {
        value.to_owned()
    };
    if let Some(rest) = value.strip_prefix("./") {
        normalize_join(root, rest)
    } else if value == "${PLUGIN_ROOT}" || value.starts_with("${PLUGIN_ROOT}/") {
        let rest = if expand_placeholders {
            expanded
                .strip_prefix(&root.to_string_lossy().into_owned())
                .unwrap_or_default()
                .trim_start_matches('/')
                .to_owned()
        } else {
            value
                .trim_start_matches("${PLUGIN_ROOT}")
                .trim_start_matches('/')
                .to_owned()
        };
        normalize_join(root, &rest)
    } else if value == "${PLUGIN_DATA}" || value.starts_with("${PLUGIN_DATA}/") {
        if expand_placeholders {
            let expanded_value = expand(value, root, data_root);
            let base = data_root.to_string_lossy().into_owned();
            let rest = expanded_value
                .strip_prefix(&base)
                .unwrap_or_default()
                .trim_start_matches('/')
                .to_owned();
            normalize_join(data_root, &rest)
        } else {
            let rest = value
                .trim_start_matches("${PLUGIN_DATA}")
                .trim_start_matches('/')
                .to_owned();
            normalize_join(data_root, &rest)
        }
    } else {
        Err("path must start with ./, ${PLUGIN_ROOT}, or ${PLUGIN_DATA}".to_owned())
    }
}

fn valid_headers(value: Option<&Value>) -> bool {
    let Some(value) = value else {
        return true;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    let mut seen = std::collections::BTreeSet::new();
    object.iter().all(|(name, value)| {
        !name.is_empty()
            && name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(ch))
            && seen.insert(name.to_ascii_lowercase())
            && value
                .as_str()
                .is_some_and(|text| !text.contains('\r') && !text.contains('\n'))
    })
}

fn validate_remote_url(value: Option<&Value>) -> Result<String, String> {
    let url = value
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| "url must be a non-empty string".to_owned())?;
    let parsed =
        reqwest::Url::parse(url).map_err(|error| format!("url is not parseable: {error}"))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return Err("url scheme must be http or https".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("url must not contain user information".to_owned());
    }
    if parsed.fragment().is_some() {
        return Err("url must not contain a fragment".to_owned());
    }
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| "url must have a host".to_owned())?;
    if scheme == "http" {
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        if !loopback {
            return Err("non-loopback url must use https".to_owned());
        }
    }
    Ok(url.to_owned())
}

fn translate_remote(server: &Map<String, Value>) -> Result<Value, String> {
    if server
        .keys()
        .any(|key| !REMOTE_FIELDS.contains(&key.as_str()))
    {
        return Err("unknown remote field".to_owned());
    }
    let url = validate_remote_url(server.get("url"))?;
    if !valid_headers(server.get("headers")) {
        return Err("invalid headers".to_owned());
    }
    let mut translated = Map::new();
    translated.insert("url".to_owned(), json!(url));
    translated.insert("strict_redirect_headers".to_owned(), json!(true));
    if let Some(headers) = server.get("headers").and_then(Value::as_object)
        && !headers.is_empty()
    {
        translated.insert("headers".to_owned(), Value::Object(headers.clone()));
    }
    Ok(Value::Object(translated))
}

fn translate_stdio(
    server: &Map<String, Value>,
    root: &Path,
    data_root: &Path,
) -> Result<Value, String> {
    if server
        .keys()
        .any(|key| !STDIO_FIELDS.contains(&key.as_str()))
    {
        return Err("unknown stdio field".to_owned());
    }
    let command = server
        .get("command")
        .and_then(Value::as_str)
        .filter(|command| !command.is_empty() && !command.contains('\0'))
        .ok_or_else(|| "command must be a non-empty executable token".to_owned())?;
    let command_path = if let Some(rest) = command.strip_prefix("./") {
        normalize_join(root, rest)?.to_string_lossy().into_owned()
    } else if command.chars().any(char::is_whitespace) {
        return Err("command must contain one executable token".to_owned());
    } else if command.contains('/') || command.contains('\\') || matches!(command, "." | "..") {
        return Err("command must be a bare executable or begin with ./".to_owned());
    } else {
        command.to_owned()
    };
    let args = match server.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            if !items.iter().all(Value::is_string) {
                return Err("args must be an array of strings".to_owned());
            }
            items
                .iter()
                .map(|item| {
                    Value::String(expand(item.as_str().unwrap_or_default(), root, data_root))
                })
                .collect()
        }
        Some(_) => return Err("args must be an array of strings".to_owned()),
    };
    if args.len() > 256 {
        return Err("args must contain at most 256 entries".to_owned());
    }
    let env = match server.get("env") {
        None | Some(Value::Null) => Map::new(),
        Some(value) if valid_str_map(value) => value.as_object().cloned().unwrap_or_default(),
        Some(_) => return Err("env must map string keys to string values".to_owned()),
    };
    if env.keys().any(|key| {
        key.eq_ignore_ascii_case("PLUGIN_ROOT") || key.eq_ignore_ascii_case("PLUGIN_DATA")
    }) {
        return Err("PLUGIN_ROOT and PLUGIN_DATA are reserved".to_owned());
    }
    let cwd = match server.get("cwd") {
        None | Some(Value::Null) => root.to_path_buf(),
        Some(Value::String(value)) => resolve_scoped_path(value, root, data_root, true)?,
        Some(_) => return Err("cwd must be a string".to_owned()),
    };
    let mut translated_env = Map::new();
    for (key, value) in env {
        translated_env.insert(
            key,
            Value::String(expand(value.as_str().unwrap_or_default(), root, data_root)),
        );
    }
    translated_env.insert(
        "PLUGIN_ROOT".to_owned(),
        Value::String(root.to_string_lossy().into_owned()),
    );
    translated_env.insert(
        "PLUGIN_DATA".to_owned(),
        Value::String(data_root.to_string_lossy().into_owned()),
    );
    Ok(json!({
        "command": command_path,
        "args": args,
        "env": Value::Object(translated_env),
        "cwd": cwd.to_string_lossy(),
    }))
}

fn discover_mcp(
    root: &Path,
    data_root: &Path,
    raw_manifest: &Map<String, Value>,
    diagnostics: &mut Vec<String>,
) -> Vec<PortableMcpServer> {
    let mcp_path = root.join("mcp.json");
    if !mcp_path.exists() && !mcp_path.is_symlink() {
        return Vec::new();
    }
    let parsed = (|| -> Result<Map<String, Value>, String> {
        if !inside(&mcp_path, root) || !mcp_path.is_file() {
            return Err("mcp.json must be a regular in-root file".to_owned());
        }
        if fs::metadata(&mcp_path).is_ok_and(|metadata| metadata.len() > MAX_MCP_JSON_BYTES) {
            return Err("mcp.json exceeds 256 KiB".to_owned());
        }
        let text = fs::read_to_string(&mcp_path)
            .map_err(|error| format!("mcp.json is not valid readable JSON: {error}"))?;
        let text = text.trim_start_matches('\u{feff}').trim();
        let value: Value = serde_json::from_str(text)
            .map_err(|error| format!("mcp.json is not valid readable JSON: {error}"))?;
        let Some(config) = value.as_object() else {
            return Err("mcp.json must contain a JSON object".to_owned());
        };
        if config.len() != 2
            || !config.contains_key("$schema")
            || !config.contains_key("mcpServers")
        {
            return Err("mcp.json has an invalid top-level shape".to_owned());
        }
        if config.get("$schema").and_then(Value::as_str) != Some(MCP_SCHEMA_V1) {
            return Err("mcp.json declares an unsupported schema".to_owned());
        }
        let Some(servers) = config.get("mcpServers").and_then(Value::as_object) else {
            return Err("mcpServers must be an object".to_owned());
        };
        Ok(servers.clone())
    })();
    let servers = match parsed {
        Ok(value) => value,
        Err(error) => {
            diagnostics.push(format!("mcp: {error}"));
            return Vec::new();
        }
    };
    let declarations = raw_manifest
        .get("extensions")
        .and_then(Value::as_object)
        .and_then(|extensions| extensions.get(HERMES_EXTENSION))
        .and_then(Value::as_object)
        .and_then(|hermes| hermes.get("servers"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for name in declarations.keys() {
        if !servers.contains_key(name) {
            diagnostics.push(format!(
                "mcp: server declaration '{name}' has no matching mcp.json server"
            ));
        }
    }
    let mut translated = Vec::new();
    let mut names: Vec<String> = servers.keys().cloned().collect();
    names.sort();
    for name in names {
        let Some(raw) = servers.get(&name) else {
            continue;
        };
        let Some(server) = raw.as_object() else {
            diagnostics.push(format!("mcp:{name}: invalid server entry"));
            continue;
        };
        if name.trim().is_empty() {
            diagnostics.push("mcp: invalid server entry".to_owned());
            continue;
        }
        let result = match server.get("type").and_then(Value::as_str) {
            Some("stdio") => translate_stdio(server, root, data_root),
            Some("streamable-http") => translate_remote(server),
            Some("sse") => Err("portable sse transport is not supported".to_owned()),
            _ => Err("unknown MCP server type".to_owned()),
        };
        let mut config = match result {
            Ok(config) => config,
            Err(error) => {
                diagnostics.push(format!("mcp:{name}: {error}"));
                continue;
            }
        };
        if let Some(declaration) = declarations.get(&name).and_then(Value::as_object) {
            if let Some(unknown) = declaration
                .keys()
                .find(|key| !SERVER_DECLARATION_KEYS.contains(&key.as_str()))
            {
                diagnostics.push(format!(
                    "server:{name}: ignored unknown key {unknown:?} (needs a newer Hermes)"
                ));
            }
            if let Some(trust) = declaration.get("trust") {
                match trust.as_str() {
                    Some("untrusted") => {
                        if let Some(object) = config.as_object_mut() {
                            object.insert("trust".to_owned(), json!("untrusted"));
                        }
                    }
                    Some("full") | None if trust.is_null() => {}
                    Some("full") => {}
                    _ => diagnostics.push(format!(
                        "server:{name}: trust must be 'untrusted' or 'full'"
                    )),
                }
            }
            if let Some(timeout) = declaration.get("timeout") {
                let valid = timeout.as_f64().filter(|seconds| {
                    seconds.is_finite() && *seconds > 0.0 && *seconds <= 86_400.0
                });
                match valid {
                    Some(seconds) => {
                        if let Some(object) = config.as_object_mut() {
                            object.insert("timeout".to_owned(), json!(seconds));
                        }
                    }
                    None => {
                        diagnostics.push(format!("server:{name}: timeout must be positive seconds"))
                    }
                }
            }
        }
        translated.push(PortableMcpServer {
            name: portable_slug(&name),
            config,
        });
    }
    translated
}

/// Load and validate one portable package rooted at `plugin_root`. Root/`plugin.json` or
/// `mcp.json` shape failures are fatal (`Err`); malformed individual skills/servers are skipped
/// with diagnostics (`Ok`), matching upstream `load_agent_plugin`.
pub fn load_portable_package(
    plugin_root: &Path,
    profile: &Path,
    plugin_key: &str,
    raw_manifest: &Value,
) -> Result<PortablePackage, String> {
    let root = fs::canonicalize(plugin_root)
        .map_err(|error| format!("plugin root is not a directory: {error}"))?;
    if !root.is_dir() {
        return Err("plugin root must be a directory".to_owned());
    }
    let (name, manifest) = validate_manifest(&root, raw_manifest)?;
    let data_root = profile
        .join("plugin-data")
        .join(portable_data_namespace(plugin_key));
    let mut diagnostics = Vec::new();
    for field in manifest.keys() {
        if !PLUGIN_FIELDS.contains(&field.as_str()) {
            diagnostics.push(format!(
                "manifest: ignored unknown top-level field: {field}"
            ));
        }
    }
    let skills = discover_skills(&root, &mut diagnostics);
    let mcp_servers = discover_mcp(&root, &data_root, &manifest, &mut diagnostics);
    Ok(PortablePackage {
        namespace: portable_slug(&name),
        skills,
        mcp_servers,
        diagnostics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn manifest() -> Value {
        json!({
            "$schema": PLUGIN_SCHEMA_V1,
            "name": "demo.plugin",
            "version": "1.0.0",
            "description": "Portable demo",
            "extensions": {
                "com.nousresearch.hermes": {
                    "servers": {
                        "local": {"trust": "untrusted", "timeout": 45}
                    }
                }
            }
        })
    }

    #[test]
    fn adapts_portable_skills_and_mcp_servers_with_containment() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("plugins/portable");
        let profile = temp.path().join("profile");
        write(
            &root.join("skills/digest/SKILL.md"),
            "---\nname: digest\ndescription: Build a digest\n---\n# Digest\n",
        );
        write(
            &root.join("skills/bad/SKILL.md"),
            "---\nname: other\ndescription: mismatch\n---\n",
        );
        write(
            &root.join("outside.md"),
            "---\nname: escape\ndescription: no\n---\n",
        );
        write(
            &root.join("mcp.json"),
            &serde_json::to_string(&json!({
                "$schema": MCP_SCHEMA_V1,
                "mcpServers": {
                    "local": {
                        "type": "stdio",
                        "command": "./bin/server",
                        "args": ["--data", "${PLUGIN_DATA}/db", "${PLUGIN_ROOT}/x"],
                        "env": {"ROOT": "${PLUGIN_ROOT}"},
                        "cwd": "${PLUGIN_DATA}/work"
                    },
                    "remote": {
                        "type": "streamable-http",
                        "url": "https://mcp.example.test/mcp",
                        "headers": {"Authorization": "Bearer token"}
                    },
                    "bad_url": {"type": "streamable-http", "url": "http://example.test/mcp"},
                    "bad_sse": {"type": "sse", "url": "https://example.test/sse"},
                    "escape": {"type": "stdio", "command": "./../outside"}
                }
            }))
            .unwrap(),
        );
        let package = load_portable_package(&root, &profile, "demo.plugin", &manifest()).unwrap();
        assert_eq!(package.namespace, "demo-plugin");
        assert_eq!(package.skills.len(), 1);
        assert_eq!(package.skills[0].name, "digest");
        assert_eq!(package.skills[0].description, "Build a digest");
        assert!(
            package
                .diagnostics
                .iter()
                .any(|message| message.contains("skill:bad")),
            "{:?}",
            package.diagnostics
        );
        let names: Vec<&str> = package
            .mcp_servers
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["local", "remote"]);
        let local = &package.mcp_servers[0].config;
        assert_eq!(local["trust"], "untrusted");
        assert_eq!(local["timeout"].as_f64(), Some(45.0));
        let data_root = profile
            .join("plugin-data")
            .join(portable_data_namespace("demo.plugin"));
        assert_eq!(
            local["cwd"],
            data_root.join("work").to_string_lossy().as_ref()
        );
        assert_eq!(
            local["args"][1],
            data_root.join("db").to_string_lossy().as_ref()
        );
        assert_eq!(
            local["args"][2],
            root.canonicalize()
                .unwrap()
                .join("x")
                .to_string_lossy()
                .as_ref()
        );
        let remote = &package.mcp_servers[1].config;
        assert_eq!(remote["strict_redirect_headers"], true);
        assert_eq!(remote["headers"]["Authorization"], "Bearer token");
        assert!(
            package
                .diagnostics
                .iter()
                .any(|message| message.contains("mcp:bad_url")),
            "{:?}",
            package.diagnostics
        );
        assert!(
            package
                .diagnostics
                .iter()
                .any(|message| message.contains("mcp:bad_sse")),
            "{:?}",
            package.diagnostics
        );
        assert!(
            package
                .diagnostics
                .iter()
                .any(|message| message.contains("mcp:escape")),
            "{:?}",
            package.diagnostics
        );
    }

    #[test]
    fn rejects_unsupported_manifest_and_bad_mcp_shapes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("plugins/portable");
        fs::create_dir_all(&root).unwrap();
        let bad = json!({"name": "demo"});
        assert!(
            load_portable_package(&root, temp.path(), "demo", &bad)
                .unwrap_err()
                .contains("schema")
        );
        write(&root.join("mcp.json"), "{not json");
        let package =
            load_portable_package(&root, temp.path(), "demo.plugin", &manifest()).unwrap();
        assert!(package.mcp_servers.is_empty());
        assert!(package.diagnostics.iter().any(|d| d.contains("mcp.json")));
        assert_eq!(portable_slug("Foo.Bar baz"), "foo-bar-baz");
        assert!(portable_data_namespace("demo.plugin").starts_with("agent-plugin-demo-plugin-"));
    }
}
