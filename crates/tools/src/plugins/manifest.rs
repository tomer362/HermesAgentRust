//! Plugin manifest discovery, parsing and validation for the bounded plugin host runtime.
//!
//! This mirrors the directory discovery already used by `hermes plugins list` / `show` in
//! `crates/cli/src/plugins_cmd.rs`: `plugins/<name>/plugin.yaml` at the root, one level of
//! category nesting (`plugins/<category>/<name>/plugin.yaml`), optional `plugin.yml`, and
//! portable `plugin.json` packages. The root directories owned by other plugin categories
//! (`memory`, `context_engine`, ...) are skipped at depth 0, exactly as in the CLI listing.
//!
//! Runtime parsing is deliberately lenient (unknown fields warn and are ignored, a newer
//! `manifest_version` warns and loads, mirrors upstream [`plugins_manifest.py`]); the separate
//! [`validate_plugin_dir`] check is the admission-shaped check used by `hermes plugins validate`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use hermes_config::document as doc;
use serde_json::Value;

/// Manifest file names in priority order.
pub const MANIFESTS: [&str; 2] = ["plugin.yaml", "plugin.yml"];

/// Directories at the root of `plugins/` that belong to dedicated category discovery.
pub const SKIP_AT_ROOT: [&str; 5] = [
    "memory",
    "context_engine",
    "computer_use",
    "model-providers",
    "config_backends",
];

/// Highest `manifest_version` this runtime understands.
pub const SUPPORTED_MANIFEST_VERSION: i64 = 2;

/// Known capability identifiers (mirrors upstream `plugin_capabilities.py`).
pub const VALID_CAPABILITIES: [&str; 10] = [
    "tools.override",
    "llm.provider_override",
    "llm.model_override",
    "llm.agent_id_override",
    "llm.profile_override",
    "llm.task_override",
    "llm.side_question",
    "llm.session_fork",
    "conversation.cards",
    "gateway.platform_actions",
];

/// Deprecated config path under `plugins.entries.<id>` that still grants a capability (empty
/// for capabilities born after the consent flow). Mirrors upstream `CAPABILITY_REGISTRY`.
pub fn capability_legacy_path(capability: &str) -> Option<&'static [&'static str]> {
    match capability {
        "tools.override" => Some(&["allow_tool_override"]),
        "llm.provider_override" => Some(&["llm", "allow_provider_override"]),
        "llm.model_override" => Some(&["llm", "allow_model_override"]),
        "llm.agent_id_override" => Some(&["llm", "allow_agent_id_override"]),
        "llm.profile_override" => Some(&["llm", "allow_profile_override"]),
        "llm.task_override" => Some(&["llm", "allow_task_override"]),
        "llm.side_question" | "llm.session_fork" | "conversation.cards" => Some(&[]),
        "gateway.platform_actions" => Some(&["allow_platform_actions"]),
        _ => None,
    }
}

const KNOWN_MANIFEST_FIELDS: &[&str] = &[
    "name",
    "version",
    "description",
    "author",
    "requires_env",
    "provides_tools",
    "provides_hooks",
    "kind",
    "hooks",
    "label",
    "optional_env",
    "platforms",
    "external_dependencies",
    "pip_dependencies",
    "provides_browser_providers",
    "provides_web_providers",
    "manifest_version",
    "api_version",
    "requires_plugins",
    "python_dependencies",
    "config_schema",
    "license",
    "homepage",
    "tags",
    "capabilities",
    "emits",
    "listens",
    "hermes",
    "depends",
    "requires_hermes",
    "python_runtime",
    "provides_locales",
    "requires_auth",
    "oauth",
    "config_keys",
    "provides_skills",
];

const CONFIG_SCHEMA_TYPES: [&str; 13] = [
    "str", "string", "int", "integer", "float", "number", "bool", "boolean", "list", "array",
    "dict", "object", "secret",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginDependency {
    pub id: String,
    pub version_range: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    pub description: String,
    pub source: String,
    pub dir: PathBuf,
    pub key: String,
    pub kind: String,
    pub manifest_version: i64,
    pub api_version: Option<i64>,
    pub requires_hermes: String,
    pub requires_plugins: Vec<PluginDependency>,
    /// Declared host operating-system families (`platforms:` in the manifest). Empty means
    /// every OS, matching the catalog platform gate.
    pub platforms: Vec<String>,
    pub python_dependencies: Vec<String>,
    pub python_runtime: String,
    pub provides_tools: Vec<String>,
    pub provides_hooks: Vec<String>,
    pub requires_env: Vec<String>,
    pub optional_env: Vec<String>,
    pub config_schema: BTreeMap<String, Value>,
    pub capabilities: Vec<String>,
    pub emits: Vec<String>,
    pub listens: Vec<String>,
    pub portable: bool,
    /// `module:attr` target when this manifest came from a Python entry point.
    pub entrypoint: Option<String>,
    /// Distribution metadata directory (site-packages root) for entry-point imports.
    pub distribution: Option<String>,
    pub raw: Value,
}

impl PluginManifest {
    pub fn is_entrypoint(&self) -> bool {
        self.entrypoint.is_some()
    }

    /// Whether this plugin declares support for `platform` (empty `platforms` means every OS).
    pub fn supports_platform(&self, platform: &str) -> bool {
        platform_matches(&self.platforms, platform)
    }

    /// Effective plugin id used for `plugins.enabled` / `plugins.entries` lookups.
    pub fn id(&self) -> &str {
        &self.key
    }

    /// Names that identify this plugin in config selection (`plugins.enabled` / `disabled`).
    pub fn identity_names(&self) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        names.insert(self.key.clone());
        names.insert(self.name.clone());
        if let Some(leaf) = self.key.rsplit('/').next()
            && !leaf.is_empty()
        {
            names.insert(leaf.to_owned());
        }
        names
    }

    /// Names of environment variables this plugin may receive in the worker environment.
    /// Only manifest-declared and config-schema-declared variables are ever passed; ambient
    /// variables are filtered by [`crate::plugins::worker::build_worker_env`].
    pub fn scoped_env_names(&self) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for name in self.requires_env.iter().chain(self.optional_env.iter()) {
            if is_env_name(name) {
                names.insert(name.clone());
            }
        }
        for (field, spec) in &self.config_schema {
            let Some(spec) = spec.as_object() else {
                continue;
            };
            let is_secret = spec
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("secret"))
                || spec.get("secret").and_then(Value::as_bool) == Some(true);
            if !is_secret {
                continue;
            }
            let env_name = spec
                .get("env")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| is_env_name(name))
                .map(str::to_owned)
                .unwrap_or_else(|| upper_env_name(&self.key, field));
            if is_env_name(&env_name) {
                names.insert(env_name);
            }
        }
        names
    }
}

/// Current host OS family in upstream `os_family()` vocabulary (`darwin`, `win32`, `linux`).
pub fn current_platform() -> String {
    match std::env::consts::OS {
        "macos" => "darwin".to_owned(),
        "windows" => "win32".to_owned(),
        other => other.to_owned(),
    }
}

/// Normalize a platform name for comparisons (mirrors upstream `_PLATFORM_ALIASES`).
pub fn normalize_platform(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "windows" | "win32" => "win32".to_owned(),
        "macos" | "osx" | "darwin" => "darwin".to_owned(),
        other => other.to_owned(),
    }
}

/// Whether `platforms` admits `current` (empty list means all platforms).
pub fn platform_matches(platforms: &[String], current: &str) -> bool {
    if platforms.is_empty() {
        return true;
    }
    let current = normalize_platform(current);
    platforms
        .iter()
        .map(|platform| normalize_platform(platform))
        .any(|platform| platform == current)
}

const FOREIGN_HARNESS_MANIFEST_DIRS: [&str; 5] = [
    ".claude-plugin",
    ".codex-plugin",
    ".cursor-plugin",
    ".devin-plugin",
    ".kimi-plugin",
];
const STAGING_DIR_PREFIXES: [&str; 2] = [".install-", ".update-"];

/// Directory names discovery never treats as plugins (mirrors upstream `is_skipped_plugin_dir`):
/// dunder cache dirs, foreign-harness manifest folders and installer staging copies.
pub fn is_skipped_plugin_dir(name: &str) -> bool {
    (name.starts_with("__") && name.ends_with("__"))
        || FOREIGN_HARNESS_MANIFEST_DIRS.contains(&name)
        || STAGING_DIR_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// Manifest file lookup, in upstream priority order.
pub fn manifest_file(dir: &Path) -> Option<PathBuf> {
    MANIFESTS
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
        .or_else(|| {
            let portable = dir.join("plugin.json");
            portable.is_file().then_some(portable)
        })
}

fn parse_manifest_value(path: &Path, text: &str) -> Result<Value, String> {
    let value = if path
        .extension()
        .is_some_and(|extension| extension == "json")
    {
        serde_json::from_str::<Value>(text).map_err(|error| format!("invalid JSON: {error}"))?
    } else {
        doc::parse_document(text).map_err(|error| format!("invalid YAML: {error}"))?
    };
    if value.is_object() {
        Ok(value)
    } else {
        Err("top level must be a mapping".to_owned())
    }
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn env_list(value: Option<&Value>) -> Vec<String> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for item in items {
        let name = match item {
            Value::String(name) => name.trim(),
            Value::Object(spec) => spec
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim(),
            _ => continue,
        };
        if !name.is_empty() {
            names.push(name.to_owned());
        }
    }
    names
}

fn parse_dependencies(value: Option<&Value>) -> Vec<PluginDependency> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut deps = Vec::new();
    for item in items {
        match item {
            Value::String(id) if !id.trim().is_empty() => deps.push(PluginDependency {
                id: id.trim().to_owned(),
                version_range: None,
            }),
            Value::Object(map) => {
                let Some(id) = map
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                else {
                    continue;
                };
                let version_range = map
                    .get("version_range")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|range| !range.is_empty())
                    .map(str::to_owned);
                deps.push(PluginDependency {
                    id: id.to_owned(),
                    version_range,
                });
            }
            _ => {}
        }
    }
    deps
}

fn parse_config_schema(value: Option<&Value>) -> BTreeMap<String, Value> {
    let mut schema = BTreeMap::new();
    let Some(map) = value.and_then(Value::as_object) else {
        return schema;
    };
    for (key, spec) in map {
        if spec.is_object() {
            schema.insert(key.clone(), spec.clone());
        }
    }
    schema
}

fn normalize_capabilities(raw: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let Some(items) = raw.and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        let Some(name) = item.as_str().map(str::trim) else {
            continue;
        };
        if VALID_CAPABILITIES.contains(&name) && !out.iter().any(|existing| existing == name) {
            out.push(name.to_owned());
        }
    }
    out
}

/// Parse one plugin directory manifest. `prefix` is `""` at the root of `plugins/` and the
/// category directory name for nested plugins.
pub fn parse_manifest(dir: &Path, source: &str, prefix: &str) -> Result<PluginManifest, String> {
    let file = manifest_file(dir).ok_or_else(|| "no plugin.yaml (or plugin.json)".to_owned())?;
    let text =
        fs::read_to_string(&file).map_err(|error| format!("read {}: {error}", file.display()))?;
    let raw = parse_manifest_value(&file, &text)?;
    let portable = file
        .extension()
        .is_some_and(|extension| extension == "json");
    let fallback = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let name = raw
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&fallback)
        .to_owned();
    if name.is_empty() {
        return Err("plugin manifest has no name".to_owned());
    }
    let key = if prefix.is_empty() {
        name.clone()
    } else {
        format!("{prefix}/{fallback}")
    };
    let kind = raw
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
        .unwrap_or("standalone")
        .to_owned();
    let manifest_version = raw
        .get("manifest_version")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let api_version = raw.get("api_version").and_then(Value::as_i64);
    let python_runtime = raw
        .get("python_runtime")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let provides_hooks = string_list(
        raw.get("provides_hooks")
            .or_else(|| raw.get("hooks"))
            .or_else(|| raw.get("listens")),
    );
    Ok(PluginManifest {
        name,
        version: raw
            .get("version")
            .map(|value| match value {
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            })
            .unwrap_or_default(),
        description: raw
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        source: if dir.join(".git").exists() {
            "git".to_owned()
        } else {
            source.to_owned()
        },
        dir: dir.to_path_buf(),
        key,
        kind,
        manifest_version,
        api_version,
        requires_hermes: raw
            .get("requires_hermes")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned(),
        requires_plugins: parse_dependencies(raw.get("requires_plugins")),
        platforms: string_list(raw.get("platforms")),
        python_dependencies: string_list(
            raw.get("python_dependencies")
                .or_else(|| raw.get("pip_dependencies")),
        ),
        python_runtime,
        provides_tools: string_list(raw.get("provides_tools")),
        provides_hooks,
        requires_env: env_list(raw.get("requires_env")),
        optional_env: env_list(raw.get("optional_env")),
        config_schema: parse_config_schema(raw.get("config_schema")),
        capabilities: normalize_capabilities(raw.get("capabilities")),
        emits: string_list(raw.get("emits")),
        listens: string_list(raw.get("listens")),
        portable,
        entrypoint: None,
        distribution: None,
        raw,
    })
}

fn scan_level(
    base: &Path,
    source: &str,
    skip: &[&str],
    prefix: &str,
    depth: usize,
    seen: &mut Vec<PluginManifest>,
    diagnostics: &mut Vec<String>,
) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    let mut children = entries
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    children.sort();
    for dir in children {
        if !dir.is_dir() {
            continue;
        }
        let dir_name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if is_skipped_plugin_dir(dir_name) {
            continue;
        }
        if depth == 0 && skip.contains(&dir_name) {
            continue;
        }
        if manifest_file(&dir).is_none() {
            if depth == 0 {
                scan_level(&dir, source, &[], dir_name, 1, seen, diagnostics);
            }
            continue;
        }
        match parse_manifest(&dir, source, prefix) {
            Ok(manifest) => seen.push(manifest),
            Err(error) => diagnostics.push(format!(
                "skipping {}: {error}",
                dir.strip_prefix(base).unwrap_or(&dir).display()
            )),
        }
    }
}

/// Opt-in project plugins (`HERMES_ENABLE_PROJECT_PLUGINS=1`) and Python entry-point metadata
/// (`hermes_agent.plugins` group) discovery seams. Entry-point scanning reads `*.dist-info` /
/// `*.egg-info` `entry_points.txt` metadata directly, so discovery is deterministic and never
/// imports plugin code in the host process.
#[derive(Clone, Debug, Default)]
pub struct PluginDiscoveryOptions {
    pub include_project: bool,
    pub project_dir: Option<PathBuf>,
    pub entry_point_paths: Vec<PathBuf>,
}

impl PluginDiscoveryOptions {
    /// Read the project-plugin opt-in and explicit entry-point search paths from the
    /// environment. `HERMES_PLUGIN_ENTRYPOINT_PATHS` is a platform path-list separator.
    pub fn from_env() -> Self {
        let enabled = std::env::var("HERMES_ENABLE_PROJECT_PLUGINS")
            .ok()
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);
        let project_dir = enabled.then(|| {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(".hermes")
                .join("plugins")
        });
        let mut entry_point_paths = Vec::new();
        if let Some(value) = std::env::var_os("HERMES_PLUGIN_ENTRYPOINT_PATHS") {
            entry_point_paths.extend(std::env::split_paths(&value));
        }
        if let Some(value) = std::env::var_os("HERMES_PLUGIN_ENTRYPOINT_DIR") {
            let path = PathBuf::from(value);
            if !path.as_os_str().is_empty() && !entry_point_paths.contains(&path) {
                entry_point_paths.push(path);
            }
        }
        Self {
            include_project: enabled,
            project_dir,
            entry_point_paths,
        }
    }
}

fn env_enabled(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Discover manifests under `<profile>/plugins`, plus opt-in project plugins and entry-point
/// metadata. One category level (`web/exa`), root categories skipped, later sources win on key
/// collision (project > user > entrypoint), and entry points never shadow a directory plugin.
pub fn discover_plugins_with_options(
    profile: &Path,
    options: &PluginDiscoveryOptions,
) -> (Vec<PluginManifest>, Vec<String>) {
    let mut seen = Vec::new();
    let mut diagnostics = Vec::new();
    scan_level(
        &profile.join("plugins"),
        "user",
        &SKIP_AT_ROOT,
        "",
        0,
        &mut seen,
        &mut diagnostics,
    );
    let mut user_keys: BTreeSet<String> =
        seen.iter().map(|manifest| manifest.key.clone()).collect();
    if options.include_project || options.project_dir.is_some() {
        let project_dir = options.project_dir.clone().unwrap_or_else(|| {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(".hermes")
                .join("plugins")
        });
        let mut project = Vec::new();
        scan_level(
            &project_dir,
            "project",
            &[],
            "",
            0,
            &mut project,
            &mut diagnostics,
        );
        let project_keys: BTreeSet<String> = project
            .iter()
            .map(|manifest| manifest.key.clone())
            .collect();
        seen.retain(|manifest| !project_keys.contains(&manifest.key));
        seen.extend(project);
        user_keys.extend(project_keys);
    }
    let (entrypoints, entry_diagnostics) =
        discover_entrypoint_manifests(&options.entry_point_paths);
    diagnostics.extend(entry_diagnostics);
    for manifest in entrypoints {
        if !user_keys.contains(&manifest.key) {
            seen.push(manifest);
        }
    }
    seen.sort_by(|left, right| left.key.cmp(&right.key).then(left.dir.cmp(&right.dir)));
    (dedupe_manifests(seen), diagnostics)
}

/// Discover Python entry-point manifests in `hermes_agent.plugins` from distribution metadata
/// under `search_paths` (site-packages directories, or explicit `*.dist-info`/`*.egg-info`
/// directories). Companion `hermes_agent.plugin_capabilities` entries `<name>.<capability>`
/// declare capabilities without importing plugin code.
pub fn discover_entrypoint_manifests(
    search_paths: &[PathBuf],
) -> (Vec<PluginManifest>, Vec<String>) {
    const GROUP: &str = "hermes_agent.plugins";
    const CAP_GROUP: &str = "hermes_agent.plugin_capabilities";
    let mut manifests = Vec::new();
    let mut diagnostics = Vec::new();
    let mut seen = BTreeSet::new();
    for search in search_paths {
        let mut dist_dirs = Vec::new();
        let name = search
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if name.ends_with(".dist-info") || name.ends_with(".egg-info") {
            dist_dirs.push(search.clone());
        } else if let Ok(entries) = fs::read_dir(search) {
            let mut children = entries
                .flatten()
                .map(|entry| entry.path())
                .collect::<Vec<_>>();
            children.sort();
            for child in children {
                let child_name = child
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default();
                if child.is_dir()
                    && (child_name.ends_with(".dist-info") || child_name.ends_with(".egg-info"))
                {
                    dist_dirs.push(child);
                }
            }
        }
        for dist in dist_dirs {
            let ep_file = dist.join("entry_points.txt");
            let Ok(text) = fs::read_to_string(&ep_file) else {
                continue;
            };
            let groups = parse_entry_points(&text);
            let capability_entries = groups.get(CAP_GROUP).cloned().unwrap_or_default();
            let Some(entries) = groups.get(GROUP) else {
                continue;
            };
            let (metadata_name, version, summary) = read_distribution_metadata(&dist);
            let dist_stem = dist
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| {
                    name.trim_end_matches(".dist-info")
                        .trim_end_matches(".egg-info")
                        .to_owned()
                })
                .unwrap_or_default();
            let dist_name = if metadata_name.is_empty() {
                if !version.is_empty()
                    && let Some((prefix, _)) = dist_stem.rsplit_once('-')
                    && !prefix.is_empty()
                {
                    prefix.to_owned()
                } else {
                    dist_stem.clone()
                }
            } else {
                metadata_name
            };
            for (ep_name, ep_value) in entries {
                let ep_name = ep_name.trim();
                let ep_value = ep_value.trim();
                if ep_name.is_empty()
                    || ep_name.len() > 128
                    || ep_name
                        .chars()
                        .any(|ch| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')))
                {
                    diagnostics.push(format!(
                        "skipping entry point with invalid name {ep_name:?} in {}",
                        ep_file.display()
                    ));
                    continue;
                }
                if ep_value.is_empty() || !ep_value.contains(':') && !ep_value.contains('.') {
                    diagnostics.push(format!(
                        "skipping entry point '{ep_name}' with invalid target {ep_value:?}"
                    ));
                    continue;
                }
                if !seen.insert(ep_name.to_owned()) {
                    continue;
                }
                let declared: Vec<String> = capability_entries
                    .iter()
                    .filter(|(cap_name, cap_value)| {
                        cap_value == ep_value
                            && cap_name
                                .strip_prefix(&format!("{ep_name}."))
                                .is_some_and(|capability| VALID_CAPABILITIES.contains(&capability))
                    })
                    .filter_map(|(cap_name, _)| {
                        cap_name
                            .strip_prefix(&format!("{ep_name}."))
                            .map(str::to_owned)
                    })
                    .collect();
                manifests.push(PluginManifest {
                    name: ep_name.to_owned(),
                    version: version.clone(),
                    description: summary.clone(),
                    source: "entrypoint".to_owned(),
                    dir: search.clone(),
                    key: ep_name.to_owned(),
                    kind: "standalone".to_owned(),
                    manifest_version: 1,
                    api_version: None,
                    requires_hermes: String::new(),
                    requires_plugins: Vec::new(),
                    platforms: Vec::new(),
                    python_dependencies: Vec::new(),
                    python_runtime: String::new(),
                    provides_tools: Vec::new(),
                    provides_hooks: Vec::new(),
                    requires_env: Vec::new(),
                    optional_env: Vec::new(),
                    config_schema: BTreeMap::new(),
                    capabilities: normalize_capabilities(Some(&Value::Array(
                        declared.into_iter().map(Value::String).collect(),
                    ))),
                    emits: Vec::new(),
                    listens: Vec::new(),
                    portable: false,
                    entrypoint: Some(ep_value.to_owned()),
                    distribution: (!dist_name.is_empty()).then_some(dist_name.clone()),
                    raw: serde_json::json!({"entrypoint": ep_value}),
                });
            }
        }
    }
    manifests.sort_by(|left, right| left.key.cmp(&right.key));
    (manifests, diagnostics)
}

fn parse_entry_points(text: &str) -> BTreeMap<String, Vec<(String, String)>> {
    fn flush(
        current: &Option<String>,
        last: &mut Option<(String, String)>,
        groups: &mut BTreeMap<String, Vec<(String, String)>>,
    ) {
        if let (Some(group), Some((name, value))) = (current.as_ref(), last.take())
            && !name.is_empty()
            && !value.is_empty()
        {
            groups.entry(group.clone()).or_default().push((name, value));
        }
    }
    let mut groups: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut current: Option<String> = None;
    let mut last: Option<(String, String)> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            flush(&current, &mut last, &mut groups);
            current = Some(line.trim_matches(['[', ']']).trim().to_owned());
            continue;
        }
        if let Some((name, value)) = line.split_once('=') {
            flush(&current, &mut last, &mut groups);
            last = Some((name.trim().to_owned(), value.trim().to_owned()));
        } else if let Some((_, value)) = last.as_mut() {
            value.push(' ');
            value.push_str(line);
        }
    }
    flush(&current, &mut last, &mut groups);
    groups
}

fn read_distribution_metadata(dist: &Path) -> (String, String, String) {
    let metadata_path = dist.join("METADATA");
    let text = fs::read_to_string(metadata_path).unwrap_or_default();
    let mut name = String::new();
    let mut version = String::new();
    let mut summary = String::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("Name:") {
            name = value.trim().to_owned();
        } else if let Some(value) = line.strip_prefix("Version:") {
            version = value.trim().to_owned();
        } else if let Some(value) = line.strip_prefix("Summary:") {
            summary = value.trim().to_owned();
        }
    }
    if version.is_empty() {
        let stem = dist
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .trim_end_matches(".dist-info")
            .trim_end_matches(".egg-info");
        if let Some((_, tail)) = stem.rsplit_once('-')
            && tail.chars().next().is_some_and(|ch| ch.is_ascii_digit())
        {
            version = tail.to_owned();
        }
    }
    (name, version, summary)
}

/// Discover plugin manifests under `<profile>/plugins`, matching the CLI listing scan:
/// sorted, root categories skipped, one nested category level, supporting both YAML and
/// portable JSON manifests. Malformed manifests are skipped with a diagnostic.
pub fn discover_plugins(profile: &Path) -> (Vec<PluginManifest>, Vec<String>) {
    discover_plugins_with_options(
        profile,
        &PluginDiscoveryOptions {
            include_project: env_enabled("HERMES_ENABLE_PROJECT_PLUGINS"),
            project_dir: None,
            entry_point_paths: Vec::new(),
        },
    )
}

/// Deduplicate manifests by key, keeping the first in scan order.
pub fn dedupe_manifests(manifests: Vec<PluginManifest>) -> Vec<PluginManifest> {
    let mut seen = BTreeSet::new();
    manifests
        .into_iter()
        .filter(|manifest| seen.insert(manifest.key.clone()))
        .collect()
}

/// Read the `plugins.enabled` and `plugins.disabled` selection sets from a config mapping.
pub fn enabled_selection(config: &Value) -> (BTreeSet<String>, BTreeSet<String>) {
    fn set(value: Option<&Value>) -> BTreeSet<String> {
        match value {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect(),
            Some(Value::String(text)) => text
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect(),
            _ => BTreeSet::new(),
        }
    }
    let enabled = set(doc::get_path(config, "plugins.enabled").ok().flatten());
    let disabled = set(doc::get_path(config, "plugins.disabled").ok().flatten());
    (enabled, disabled)
}

/// Whether a manifest is enabled under the profile selection: disabled wins, and enabled
/// matches the key, manifest name, or unique leaf name (same identity rule as the CLI).
pub fn is_enabled(
    manifest: &PluginManifest,
    enabled: &BTreeSet<String>,
    disabled: &BTreeSet<String>,
) -> bool {
    let names = manifest.identity_names();
    if names.iter().any(|name| disabled.contains(name)) {
        return false;
    }
    names.iter().any(|name| enabled.contains(name))
}

/// Order enabled manifests respecting advisory `requires_plugins` edges (dependency first,
/// alphabetical tie-break; missing dependencies warn, cycles warn and fall back alphabetical).
pub fn load_order(manifests: &[PluginManifest]) -> (Vec<String>, Vec<String>) {
    let mut diagnostics = Vec::new();
    let keys: BTreeSet<String> = manifests
        .iter()
        .map(|manifest| manifest.key.clone())
        .collect();
    let mut by_name: BTreeMap<String, String> = BTreeMap::new();
    for manifest in manifests {
        by_name
            .entry(manifest.name.clone())
            .or_insert_with(|| manifest.key.clone());
    }
    let mut edges: BTreeMap<String, BTreeSet<String>> = keys
        .iter()
        .map(|key| (key.clone(), BTreeSet::new()))
        .collect();
    for manifest in manifests {
        for dependency in &manifest.requires_plugins {
            let resolved = if keys.contains(&dependency.id) {
                Some(dependency.id.clone())
            } else {
                by_name.get(&dependency.id).cloned()
            };
            match resolved {
                None => diagnostics.push(format!(
                    "Plugin {} requires plugin '{}' which is not enabled/installed; loading anyway",
                    manifest.key, dependency.id
                )),
                Some(resolved) if resolved == manifest.key => diagnostics.push(format!(
                    "Plugin {} declares a dependency on itself; ignoring",
                    manifest.key
                )),
                Some(resolved) => {
                    if let Some(set) = edges.get_mut(&manifest.key) {
                        set.insert(resolved);
                    }
                }
            }
        }
    }
    let mut remaining: BTreeSet<String> = keys.clone();
    let mut ordered = Vec::new();
    while !remaining.is_empty() {
        let ready = remaining
            .iter()
            .find(|key| {
                edges
                    .get(*key)
                    .is_none_or(|deps| deps.iter().all(|dep| !remaining.contains(dep)))
            })
            .cloned();
        match ready {
            Some(key) => {
                remaining.remove(&key);
                ordered.push(key);
            }
            None => {
                diagnostics.push(
                    "Plugin dependency cycle detected; falling back to alphabetical load order for all plugins"
                        .to_owned(),
                );
                ordered = keys.iter().cloned().collect();
                break;
            }
        }
    }
    (ordered, diagnostics)
}

/// One `hermes plugins validate` style check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValidationReport {
    pub checks: Vec<ValidationCheck>,
    pub warnings: Vec<String>,
}

impl ValidationReport {
    pub fn ok(&self) -> bool {
        self.checks.iter().all(|check| check.ok)
    }

    fn add(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        self.checks.push(ValidationCheck {
            name: name.to_owned(),
            ok,
            detail: detail.into(),
        });
    }
}

fn upper_snake(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_uppercase())
        && chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
}

fn is_env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn upper_env_name(plugin_key: &str, setting: &str) -> String {
    let raw = format!("{plugin_key}_{setting}").to_uppercase();
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_owned()
}

/// Running Hermes version used by runtime manifest gates (`HERMES_VERSION` override, matching
/// the CLI's catalog/update checks; falls back to this crate's version).
pub fn running_hermes_version() -> String {
    std::env::var("HERMES_VERSION")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned())
}

/// Parse a dotted version into `(major, minor, patch)`.
pub fn version_tuple(version: &str) -> Option<(u64, u64, u64)> {
    let core = version
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()
        .unwrap_or_default();
    let mut parts = core.split('.').map(|segment| {
        let digits = segment
            .trim()
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect::<String>();
        if digits.is_empty() {
            None
        } else {
            digits.parse::<u64>().ok()
        }
    });
    let major = parts.next()??;
    let minor = match parts.next() {
        Some(value) => value?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(value) => value?,
        None => 0,
    };
    Some((major, minor, patch))
}

/// Evaluate a `requires_hermes` comparator spec (`>=0.19,<1.0`, bare version means `>=`).
pub fn version_satisfies(spec: &str, current: &str) -> bool {
    let Some(current) = version_tuple(current) else {
        return true;
    };
    for clause in spec
        .split(',')
        .map(str::trim)
        .filter(|clause| !clause.is_empty())
    {
        let (operator, target) = if let Some(rest) = clause.strip_prefix(">=") {
            (">=", rest)
        } else if let Some(rest) = clause.strip_prefix("<=") {
            ("<=", rest)
        } else if let Some(rest) = clause.strip_prefix("==") {
            ("==", rest)
        } else if let Some(rest) = clause.strip_prefix("!=") {
            ("!=", rest)
        } else if let Some(rest) = clause.strip_prefix('>') {
            (">", rest)
        } else if let Some(rest) = clause.strip_prefix('<') {
            ("<", rest)
        } else {
            (">=", clause)
        };
        let Some(target) = version_tuple(target) else {
            continue;
        };
        let matches = match operator {
            ">=" => current >= target,
            "<=" => current <= target,
            "==" => current == target,
            "!=" => current != target,
            ">" => current > target,
            "<" => current < target,
            _ => true,
        };
        if !matches {
            return false;
        }
    }
    true
}

/// Whether a `requires_hermes` comparator spec parses (mirrors the CLI validation check).
pub fn version_spec_valid(spec: &str) -> bool {
    for clause in spec.split(',') {
        let clause = clause.trim();
        if clause.is_empty() {
            continue;
        }
        let target = clause.trim_start_matches(['<', '>', '=', '!']);
        if target.is_empty()
            || !target
                .split('.')
                .all(|segment| !segment.is_empty() && segment.chars().all(|ch| ch.is_ascii_digit()))
        {
            return false;
        }
    }
    true
}

/// Validate a plugin directory manifest with the same static checks as the CLI's
/// `hermes plugins validate`, plus runtime worker checks. Warnings never fail admission.
pub fn validate_plugin_dir(dir: &Path) -> ValidationReport {
    let mut report = ValidationReport::default();
    if !dir.is_dir() {
        report.add("plugin directory", false, "not a directory");
        return report;
    }
    let Some(file) = manifest_file(dir) else {
        report.add(
            "manifest",
            false,
            "no plugin.yaml (or portable plugin.json) in the plugin directory",
        );
        return report;
    };
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) => {
            report.add("manifest", false, format!("cannot read manifest: {error}"));
            return report;
        }
    };
    let manifest = match parse_manifest_value(&file, &text) {
        Ok(manifest) => manifest,
        Err(error) => {
            report.add(
                "manifest",
                false,
                format!("manifest failed to parse: {error}"),
            );
            return report;
        }
    };
    let file_name = file
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("manifest");
    report.add("manifest", true, format!("{file_name} parses"));

    let missing: Vec<&str> = ["name", "version", "description"]
        .iter()
        .copied()
        .filter(|field| match manifest.get(*field) {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => text.trim().is_empty(),
            Some(_) => false,
        })
        .collect();
    if missing.is_empty() {
        report.add(
            "manifest fields",
            true,
            "name, version, description present",
        );
    } else {
        report.add(
            "manifest fields",
            false,
            format!("missing required field(s): {}", missing.join(", ")),
        );
    }

    let requires = manifest
        .get("requires_hermes")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if requires.is_empty() {
        report.add("requires_hermes", true, "not declared");
    } else if version_spec_valid(requires) {
        report.add("requires_hermes", true, format!("spec '{requires}' parses"));
    } else {
        report.add(
            "requires_hermes",
            false,
            format!("requires_hermes spec '{requires}' does not parse"),
        );
    }

    match manifest.get("manifest_version") {
        None | Some(Value::Null) => report.add("manifest_version", true, "defaults to 1"),
        Some(value) if value.as_i64().is_some() => {
            let version = value.as_i64().unwrap_or(1);
            if version >= 1 {
                if version > SUPPORTED_MANIFEST_VERSION {
                    report.warnings.push(format!(
                        "manifest_version {version} is newer than supported ({SUPPORTED_MANIFEST_VERSION}); unknown fields are ignored"
                    ));
                }
                report.add(
                    "manifest_version",
                    true,
                    format!("version {version} recognized"),
                );
            } else {
                report.add(
                    "manifest_version",
                    false,
                    "manifest_version must be a positive integer",
                );
            }
        }
        Some(_) => report.add(
            "manifest_version",
            false,
            "manifest_version must be an integer",
        ),
    }

    let python_runtime = manifest
        .get("python_runtime")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if python_runtime.is_empty() || python_runtime.eq_ignore_ascii_case("external") {
        report.add(
            "python_runtime",
            true,
            if python_runtime.is_empty() {
                "default runtime"
            } else {
                "external sidecar"
            },
        );
    } else {
        report.add(
            "python_runtime",
            false,
            format!("unknown python_runtime '{python_runtime}' (expected 'external' or absent)"),
        );
    }

    match manifest.get("config_schema") {
        None | Some(Value::Null) => report.add("config schema", true, "not declared"),
        Some(Value::Object(schema)) if schema.is_empty() => {
            report.add("config schema", true, "not declared")
        }
        Some(Value::Object(schema)) => {
            let mut problems = Vec::new();
            for (key, spec) in schema {
                let Some(spec) = spec.as_object() else {
                    problems.push(format!("config_schema.{key}: must be a mapping"));
                    continue;
                };
                if let Some(kind) = spec.get("type").and_then(Value::as_str)
                    && !CONFIG_SCHEMA_TYPES.contains(&kind.to_lowercase().as_str())
                {
                    problems.push(format!("config_schema.{key}: unknown type '{kind}'"));
                }
                if spec
                    .get("required")
                    .is_some_and(|value| !value.is_boolean())
                {
                    problems.push(format!("config_schema.{key}: required must be a boolean"));
                }
            }
            if problems.is_empty() {
                report.add("config schema", true, "shape valid");
            } else {
                report.add("config schema", false, problems.join("; "));
            }
        }
        Some(_) => report.add(
            "config schema",
            false,
            "config_schema: must be a mapping of key -> spec",
        ),
    }

    let mut env_problems = Vec::new();
    match manifest.get("requires_env") {
        None | Some(Value::Null) => {}
        Some(Value::Array(entries)) => {
            for (index, entry) in entries.iter().enumerate() {
                let name = match entry {
                    Value::String(name) => name.trim(),
                    Value::Object(spec) => spec
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim(),
                    _ => {
                        env_problems.push(format!(
                            "requires_env[{index}]: must be a string or mapping"
                        ));
                        continue;
                    }
                };
                if !upper_snake(name) {
                    env_problems.push(format!(
                        "requires_env[{index}]: '{name}' is not UPPER_SNAKE_CASE"
                    ));
                }
            }
        }
        Some(_) => env_problems.push("requires_env: must be a list".to_owned()),
    }
    if env_problems.is_empty() {
        report.add("requires_env", true, "all entries UPPER_SNAKE");
    } else {
        report.add("requires_env", false, env_problems.join("; "));
    }

    let mut capability_problems = Vec::new();
    match manifest.get("capabilities") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let Some(capability) = item.as_str().map(str::trim) else {
                    capability_problems.push("capabilities: entries must be strings".to_owned());
                    continue;
                };
                if !VALID_CAPABILITIES.contains(&capability) {
                    capability_problems
                        .push(format!("capabilities: unknown capability '{capability}'"));
                }
            }
        }
        Some(_) => capability_problems.push("capabilities: must be a list".to_owned()),
    }
    if capability_problems.is_empty() {
        report.add("capabilities", true, "declarations valid");
    } else {
        report.add("capabilities", false, capability_problems.join("; "));
    }

    let mut loadable = Vec::new();
    for entry in ["__init__.py", "desktop/plugin.js", "plugin.json"] {
        if dir.join(entry).is_file() {
            loadable.push(entry);
        }
    }
    if manifest.get("provides_locales").and_then(Value::as_bool) == Some(true)
        && dir.join("locales").is_dir()
    {
        loadable.push("locales/ (language pack)");
    }
    if loadable.is_empty() {
        report.add(
            "loadable",
            false,
            "nothing to load: no __init__.py, desktop/plugin.js, plugin.json or provides_locales + locales/ beside plugin.yaml",
        );
    } else {
        report.add("loadable", true, format!("entry: {}", loadable.join(", ")));
    }
    if !dir.join("__init__.py").is_file() {
        report
            .warnings
            .push("no __init__.py — capability probe skipped (manifest-only plugin)".to_owned());
    }

    let unknown: Vec<&String> = manifest
        .as_object()
        .map(|map| {
            map.keys()
                .filter(|key| !KNOWN_MANIFEST_FIELDS.contains(&key.as_str()))
                .collect()
        })
        .unwrap_or_default();
    if !unknown.is_empty() {
        let mut names: Vec<&str> = unknown.iter().map(|key| key.as_str()).collect();
        names.sort_unstable();
        let version = manifest
            .get("manifest_version")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let message = format!("unknown manifest field(s) ignored: {}", names.join(", "));
        if version >= 2 {
            report.warnings.push(message);
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_platforms_parse_with_aliases_and_gate_support() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("platform-plugin");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("plugin.yaml"),
            "name: platform-plugin\nversion: 1.0\nplatforms: [macos, Windows]\n",
        )
        .unwrap();
        let manifest = parse_manifest(&dir, "user", "").unwrap();
        assert_eq!(manifest.platforms, ["macos", "Windows"]);
        assert!(manifest.supports_platform("darwin"));
        assert!(manifest.supports_platform("win32"));
        assert!(!manifest.supports_platform("linux"));

        let all = PluginManifest {
            platforms: Vec::new(),
            ..manifest
        };
        assert!(all.supports_platform("plan9"));
        assert_eq!(normalize_platform("Windows"), "win32");
        assert_eq!(normalize_platform("MacOS"), "darwin");
        assert!(platform_matches(&["linux".to_owned()], " Linux "));
        assert!(!platform_matches(&["linux".to_owned()], "darwin"));
        assert!(!current_platform().is_empty());
    }

    #[test]
    fn version_spec_checks_clauses() {
        assert!(version_spec_valid(">=0.19, <1.0"));
        assert!(!version_spec_valid(">=soon"));
        assert!(version_spec_valid(""));
    }

    #[test]
    fn env_name_normalization_and_scoping() {
        assert_eq!(upper_env_name("web/exa", "api_key"), "WEB_EXA_API_KEY");
        assert!(is_env_name("EXA_KEY"));
        assert!(!is_env_name("BAD-NAME"));
        let manifest = PluginManifest {
            name: "p".to_owned(),
            version: String::new(),
            description: String::new(),
            source: "user".to_owned(),
            dir: PathBuf::from("."),
            key: "p".to_owned(),
            kind: "standalone".to_owned(),
            manifest_version: 1,
            api_version: None,
            requires_hermes: String::new(),
            requires_plugins: Vec::new(),
            platforms: Vec::new(),
            python_dependencies: Vec::new(),
            python_runtime: String::new(),
            provides_tools: Vec::new(),
            provides_hooks: Vec::new(),
            requires_env: vec!["API_KEY".to_owned(), "bad-name".to_owned()],
            optional_env: vec!["OPTIONAL".to_owned()],
            config_schema: BTreeMap::from([(
                "token".to_owned(),
                serde_json::json!({"type": "secret", "env": "CUSTOM_TOKEN"}),
            )]),
            capabilities: Vec::new(),
            emits: Vec::new(),
            listens: Vec::new(),
            portable: false,
            entrypoint: None,
            distribution: None,
            raw: serde_json::json!({}),
        };
        let names = manifest.scoped_env_names();
        assert!(names.contains("API_KEY"));
        assert!(names.contains("OPTIONAL"));
        assert!(names.contains("CUSTOM_TOKEN"));
        assert!(!names.contains("bad-name"));
    }
}
