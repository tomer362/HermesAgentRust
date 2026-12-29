//! External memory-provider configuration and discovery.
//!
//! Mirrors the config-facing parts of upstream `agent/memory_provider.py`,
//! `plugins/memory/{__init__,config_schema}.py`, `hermes_cli/memory_setup.py` and
//! `hermes_cli/memory_provider_migration.py` without importing provider code:
//!
//! * `memory.provider` selection with the upstream core sentinels
//!   (`""`, `default`, `builtin`, `built-in`, `none`);
//! * per-provider configuration profiles (`memory.<provider>`, legacy
//!   `memory.provider_config`);
//! * declarative `config_schema.json` schemas beside a profile plugin
//!   (`<profile>/plugins/<name>/config_schema.json`);
//! * installed-provider discovery and readiness/status rows shared by the CLI
//!   (`hermes memory status|setup`) and the dashboard routes;
//! * migration notices for providers that shipped in core and now live in the
//!   plugin catalog.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::credentials::ProfileEnv;
use crate::document::parse_document;

/// Upstream `CORE_MEMORY_PROVIDER_SENTINELS`: values that select the built-in store.
pub const CORE_MEMORY_PROVIDER_SENTINELS: [&str; 5] =
    ["", "default", "builtin", "built-in", "none"];

/// Providers that shipped bundled in core before moving to the plugin catalog.
pub const LEFT_CORE_PROVIDERS: [&str; 8] = [
    "hindsight",
    "honcho",
    "mem0",
    "supermemory",
    "openviking",
    "retaindb",
    "byterover",
    "holographic",
];

/// Upstream `plugins.memory.ENTRY_POINTS_GROUP`.
pub const PROVIDER_ENTRY_POINTS_GROUP: &str = "hermes_agent.memory_providers";

pub const STORAGE_FLAT_JSON: &str = "flat_json";
pub const STORAGE_PROVIDER: &str = "provider";

pub const KIND_TEXT: &str = "text";
pub const KIND_SELECT: &str = "select";
pub const KIND_SECRET: &str = "secret";
pub const KIND_BOOL: &str = "bool";
pub const KIND_NUMBER: &str = "number";
pub const KIND_JSON: &str = "json";

const BUILTIN_MEMORY_KEYS: [&str; 9] = [
    "memory_enabled",
    "user_profile_enabled",
    "prefetch_spill_enabled",
    "write_approval",
    "memory_char_limit",
    "user_char_limit",
    "nudge_interval",
    "provider",
    "provider_config",
];

/// True when `name` selects the built-in MEMORY.md / USER.md store rather than a plugin.
pub fn is_core_memory_provider(name: Option<&str>) -> bool {
    let Some(name) = name else {
        return true;
    };
    let normalized = name.trim().to_lowercase();
    normalized.is_empty() || CORE_MEMORY_PROVIDER_SENTINELS.contains(&normalized.as_str())
}

/// A safe provider name: no path separators, traversal segments or whitespace.
pub fn is_valid_provider_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
}

/// The active external provider name, or `None` for the built-in store or an unsafe name.
pub fn normalize_provider_name(name: Option<&str>) -> Option<String> {
    let trimmed = name?.trim();
    if trimmed.is_empty() || is_core_memory_provider(Some(trimmed)) {
        return None;
    }
    is_valid_provider_name(trimmed).then(|| trimmed.to_owned())
}

/// The `memory` section configuration that selects and configures external providers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MemoryProviderConfig {
    /// The raw `memory.provider` string as written (trimmed).
    pub raw_provider: String,
    /// The normalized external provider, or `None` for built-in/blank/unsafe values.
    pub provider: Option<String>,
    /// Named per-provider config blocks (`memory.<provider>`).
    pub profiles: BTreeMap<String, Value>,
    /// Legacy shared block `memory.provider_config`.
    pub legacy_provider_config: Option<Value>,
    /// `memory.prefetch_spill_enabled` (default false).
    pub prefetch_spill_enabled: bool,
}

impl MemoryProviderConfig {
    /// Parse the `memory` section; a missing/malformed document falls back to defaults.
    pub fn parse(document: &str) -> Self {
        let Ok(value) = parse_document(document) else {
            return Self::default();
        };
        let Some(memory) = value.get("memory").and_then(Value::as_object) else {
            return Self::default();
        };
        let raw_provider = memory
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        let provider = normalize_provider_name(Some(&raw_provider));
        let mut profiles = BTreeMap::new();
        for (key, value) in memory {
            if BUILTIN_MEMORY_KEYS.contains(&key.as_str())
                || !is_valid_provider_name(key)
                || !value.is_object()
            {
                continue;
            }
            profiles.insert(key.clone(), value.clone());
        }
        let legacy_provider_config = memory
            .get("provider_config")
            .filter(|value| value.is_object())
            .cloned();
        let prefetch_spill_enabled =
            memory
                .get("prefetch_spill_enabled")
                .is_some_and(|value| match value {
                    Value::Bool(flag) => *flag,
                    Value::String(text) => {
                        matches!(
                            text.trim().to_lowercase().as_str(),
                            "1" | "true" | "yes" | "on"
                        )
                    }
                    _ => false,
                });
        Self {
            raw_provider,
            provider,
            profiles,
            legacy_provider_config,
            prefetch_spill_enabled,
        }
    }

    /// True when no external provider is selected (built-in store only).
    pub fn is_builtin(&self) -> bool {
        self.provider.is_none()
    }

    /// Configured values for `provider`: legacy `provider_config` merged under its named block.
    pub fn provider_values(&self, provider: &str) -> Map<String, Value> {
        let mut values = Map::new();
        if let Some(legacy) = self
            .legacy_provider_config
            .as_ref()
            .and_then(Value::as_object)
        {
            values.extend(legacy.clone());
        }
        if let Some(named) = self.profiles.get(provider).and_then(Value::as_object) {
            values.extend(named.clone());
        }
        values
    }
}

/// Migration state of a configured provider name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderMigration {
    /// The built-in store is selected (including core sentinels).
    Builtin,
    /// Installed under the profile's plugin directory.
    Installed,
    /// Shipped in core, no longer installed: point at the catalog plugin install.
    LeftCoreNotInstalled,
    /// Never shipped in core and not installed: ask the user to install it explicitly.
    NotInstalled,
}

pub fn is_left_core_provider(name: &str) -> bool {
    LEFT_CORE_PROVIDERS.contains(&name.trim().to_lowercase().as_str())
}

pub fn migration_state(name: &str, installed: bool) -> ProviderMigration {
    if is_core_memory_provider(Some(name)) {
        ProviderMigration::Builtin
    } else if installed {
        ProviderMigration::Installed
    } else if is_left_core_provider(name) {
        ProviderMigration::LeftCoreNotInstalled
    } else {
        ProviderMigration::NotInstalled
    }
}

fn install_command(name: &str) -> String {
    format!("hermes plugins install {name}")
}

/// The catalog install command for a provider that shipped in core and moved to the catalog.
/// Other names have no offline catalog entry in this port, so callers fall back to the
/// generic plugin-install guidance.
pub fn catalog_install_command(name: &str) -> Option<String> {
    let name = name.trim();
    (is_left_core_provider(name) && is_valid_provider_name(name)).then(|| install_command(name))
}

/// User-facing migration notice for an externally selected provider that is not installed.
pub fn migration_notice(name: &str, installed: bool) -> Option<String> {
    if is_core_memory_provider(Some(name)) || installed || !is_valid_provider_name(name) {
        return None;
    }
    let install = install_command(name);
    if is_left_core_provider(name) {
        Some(format!(
            "Memory provider '{name}' moved out of core and is not installed. \
             Install its plugin from the catalog: {install}"
        ))
    } else {
        Some(format!(
            "Memory provider '{name}' is configured but not installed. Install it with: {install}"
        ))
    }
}

fn default_kind() -> String {
    KIND_TEXT.to_owned()
}

fn default_storage() -> String {
    STORAGE_FLAT_JSON.to_owned()
}

fn default_scope() -> String {
    "host".to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderFieldOption {
    pub value: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: String,
}

/// One field of a provider's declarative config schema (`config_schema.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderField {
    pub key: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub default: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub placeholder: String,
    #[serde(default)]
    pub options: Vec<ProviderFieldOption>,
    #[serde(default)]
    pub env_key: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub env_fallbacks: Vec<String>,
    #[serde(default)]
    pub inline: bool,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub info: String,
    #[serde(default = "default_scope")]
    pub scope: String,
    /// Present on legacy `get_config_schema()` fields; required for readiness checks.
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub url: String,
}

impl ProviderField {
    pub fn is_secret(&self) -> bool {
        self.kind == KIND_SECRET
    }

    pub fn allowed_values(&self) -> BTreeSet<&str> {
        self.options
            .iter()
            .map(|option| option.value.as_str())
            .collect()
    }

    /// JSON shape returned by the dashboard config surface (secret values are never included).
    pub fn dashboard_json(&self) -> Value {
        serde_json::json!({
            "key": self.key,
            "label": if self.label.is_empty() { self.key.clone() } else { self.label.clone() },
            "kind": self.kind,
            "description": self.description,
            "info": self.info,
            "placeholder": self.placeholder,
            "inline": self.inline,
            "group": self.group,
            "options": self.options,
        })
    }
}

/// A provider plugin's declared config surface (`config_schema.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfigSchema {
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_storage")]
    pub storage: String,
    #[serde(default)]
    pub docs_url: String,
    #[serde(default)]
    pub fields: Vec<ProviderField>,
}

impl ProviderConfigSchema {
    pub fn from_json(value: &Value) -> Result<Self> {
        let mut schema: Self = serde_json::from_value(value.clone())
            .map_err(|error| anyhow::anyhow!("invalid config_schema.json: {error}"))?;
        if schema.name.trim().is_empty() {
            bail!("config_schema.json is missing a provider name");
        }
        schema.label = if schema.label.trim().is_empty() {
            schema.name.clone()
        } else {
            schema.label.trim().to_owned()
        };
        schema.name = schema.name.trim().to_owned();
        ensure!(
            is_valid_provider_name(&schema.name),
            "config_schema.json has an unsafe provider name {:?}",
            schema.name
        );
        ensure!(
            matches!(
                schema.storage.as_str(),
                STORAGE_FLAT_JSON | STORAGE_PROVIDER
            ),
            "config_schema.json declares unsupported storage {:?}",
            schema.storage
        );
        Ok(schema)
    }

    pub fn load_file(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .with_context(|| format!("parse {}", path.display()))?;
        Self::from_json(&value)
    }

    pub fn inline_fields(&self) -> Vec<&ProviderField> {
        self.fields.iter().filter(|field| field.inline).collect()
    }

    /// Config fields and defaults for the dashboard declaration panel.
    pub fn dashboard_json(&self) -> Value {
        serde_json::json!({
            "name": self.name,
            "label": self.label,
            "storage": self.storage,
            "docs_url": self.docs_url,
            "fields": self.fields.iter().map(ProviderField::dashboard_json).collect::<Vec<_>>(),
        })
    }
}

/// A memory-provider plugin directory discovered under a profile's `plugins/` tree.
#[derive(Clone, Debug)]
pub struct InstalledProvider {
    pub name: String,
    pub dir: PathBuf,
    pub description: String,
    pub manifest: Option<Value>,
    pub schema: Option<ProviderConfigSchema>,
    pub schema_error: Option<String>,
}

/// One external (non-pip) dependency declared in a provider manifest's `external_dependencies`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderExternalDependency {
    pub name: String,
    pub check: String,
    pub install: String,
}

impl ProviderExternalDependency {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "name": self.name,
            "check": self.check,
            "install": self.install,
        })
    }
}

impl InstalledProvider {
    fn manifest_object(&self) -> Option<&Map<String, Value>> {
        self.manifest.as_ref().and_then(Value::as_object)
    }

    fn manifest_string_list(&self, key: &str) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        let Some(items) = self
            .manifest_object()
            .and_then(|manifest| manifest.get(key))
            .and_then(Value::as_array)
        else {
            return out;
        };
        for item in items {
            let Some(text) = item.as_str().map(str::trim).filter(|text| !text.is_empty()) else {
                continue;
            };
            if seen.insert(text.to_owned()) {
                out.push(text.to_owned());
            }
        }
        out
    }

    /// Declared Python/pip requirements from the manifest (`pip_dependencies` then
    /// `python_dependencies`). Native dependency preparation is not executed here.
    pub fn pip_dependencies(&self) -> Vec<String> {
        let mut deps = self.manifest_string_list("pip_dependencies");
        for entry in self.manifest_string_list("python_dependencies") {
            if !deps.contains(&entry) {
                deps.push(entry);
            }
        }
        deps
    }

    /// Declared external sidecar dependencies (`name`, `check`, `install`), bounded and trimmed.
    pub fn external_dependencies(&self) -> Vec<ProviderExternalDependency> {
        let Some(items) = self
            .manifest_object()
            .and_then(|manifest| manifest.get("external_dependencies"))
            .and_then(Value::as_array)
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in items {
            let Some(object) = item.as_object() else {
                continue;
            };
            let field = |key: &str| {
                object
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_owned()
            };
            let dependency = ProviderExternalDependency {
                name: field("name"),
                check: field("check"),
                install: field("install"),
            };
            if !dependency.name.is_empty()
                || !dependency.check.is_empty()
                || !dependency.install.is_empty()
            {
                out.push(dependency);
            }
        }
        out
    }

    /// Passive setup/readiness declaration payload. Dependency checks are never executed while
    /// rendering a panel, so a declared dependency reports `dependencies_installed: false`.
    pub fn setup_info_payload(&self) -> Value {
        let pip_dependencies = self.pip_dependencies();
        let external_dependencies = self.external_dependencies();
        let declared = !pip_dependencies.is_empty() || !external_dependencies.is_empty();
        serde_json::json!({
            "name": self.name,
            "description": self.description,
            "schema_fields": self.schema.as_ref().map_or(0, |schema| schema.fields.len()),
            "schema": self.schema.as_ref().map(ProviderConfigSchema::dashboard_json),
            "pip_dependencies": pip_dependencies,
            "python_dependencies_declared": !self.pip_dependencies().is_empty(),
            "external_dependencies": external_dependencies
                .iter()
                .map(ProviderExternalDependency::to_json)
                .collect::<Vec<_>>(),
            "required_env": self.required_env(),
            "dependencies_installed": !declared,
        })
    }

    /// Environment variables the provider declares as needed (`requires_env` + schema env keys).
    pub fn required_env(&self) -> Vec<String> {
        let mut env_vars = BTreeSet::new();
        if let Some(manifest) = self.manifest.as_ref().and_then(Value::as_object)
            && let Some(items) = manifest.get("requires_env").and_then(Value::as_array)
        {
            for item in items {
                if let Some(name) = item.as_str().map(str::trim).filter(|name| !name.is_empty()) {
                    env_vars.insert(name.to_owned());
                }
            }
        }
        if let Some(schema) = &self.schema {
            for field in &schema.fields {
                if let Some(env_key) = field.env_key.as_deref().filter(|key| !key.is_empty())
                    && (field.required || field.is_secret())
                {
                    env_vars.insert(env_key.to_owned());
                }
            }
        }
        env_vars.into_iter().collect()
    }

    pub fn all_env_vars(&self) -> Vec<String> {
        let mut env_vars = BTreeSet::new();
        for key in self.required_env() {
            env_vars.insert(key);
        }
        if let Some(schema) = &self.schema {
            for field in &schema.fields {
                if let Some(env_key) = field.env_key.as_deref().filter(|key| !key.is_empty()) {
                    env_vars.insert(env_key.to_owned());
                }
                for fallback in &field.env_fallbacks {
                    if !fallback.trim().is_empty() {
                        env_vars.insert(fallback.trim().to_owned());
                    }
                }
            }
        }
        env_vars.into_iter().collect()
    }

    pub fn missing_env(&self, profile: &Path) -> Vec<String> {
        let env = ProfileEnv::load(profile);
        self.required_env()
            .into_iter()
            .filter(|key| !env_has(&env, key))
            .collect()
    }

    pub fn status_payload(&self) -> Value {
        serde_json::json!({
            "name": self.name,
            "description": self.description,
            "schema_fields": self.schema.as_ref().map_or(0, |schema| schema.fields.len()),
            "schema": self.schema.as_ref().map(ProviderConfigSchema::dashboard_json),
        })
    }
}

fn env_has(env: &ProfileEnv, key: &str) -> bool {
    env.resolve(key, |name| std::env::var(name).ok())
        .is_some_and(|value| !value.trim().is_empty())
}

fn is_memory_provider_dir(dir: &Path) -> bool {
    if dir.join("config_schema.json").is_file() || dir.join("config_schema.py").is_file() {
        return true;
    }
    if let Ok(text) = fs::read_to_string(dir.join("__init__.py")) {
        let head: String = text.chars().take(16 * 1024).collect();
        if head.contains("register_memory_provider") || head.contains("MemoryProvider") {
            return true;
        }
    }
    if let Ok(text) = fs::read_to_string(dir.join("plugin.yaml"))
        && let Ok(value) = parse_document(&text)
    {
        let kind = value
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind.to_ascii_lowercase().contains("memory") {
            return true;
        }
    }
    false
}

/// Plugin roots searched for memory providers in a profile (profile-root first).
pub fn provider_roots(profile: &Path) -> [PathBuf; 2] {
    [
        profile.join("plugins"),
        profile.join("plugins").join("memory"),
    ]
}

/// Resolve a provider name to its installed directory, without following unsafe paths.
pub fn find_provider_dir(profile: &Path, name: &str) -> Option<PathBuf> {
    if !is_valid_provider_name(name) {
        return None;
    }
    for root in provider_roots(profile) {
        let candidate = root.join(name.trim());
        let is_dir =
            fs::symlink_metadata(&candidate).is_ok_and(|metadata| metadata.file_type().is_dir());
        if is_dir && is_memory_provider_dir(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Discover installed memory-provider plugins under a profile's plugin directories.
pub fn installed_providers(profile: &Path) -> Vec<InstalledProvider> {
    let mut found: BTreeMap<String, InstalledProvider> = BTreeMap::new();
    for root in provider_roots(profile) {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        children.sort();
        for dir in children {
            let Some(name) = dir
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
            else {
                continue;
            };
            if name.starts_with('.') || name.starts_with('_') || !is_valid_provider_name(&name) {
                continue;
            }
            if found.contains_key(&name) {
                continue;
            }
            let is_dir =
                fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.file_type().is_dir());
            if !is_dir || !is_memory_provider_dir(&dir) {
                continue;
            }
            let manifest = ["plugin.yaml", "plugin.yml", "plugin.json"]
                .iter()
                .find_map(|file| {
                    let text = fs::read_to_string(dir.join(file)).ok()?;
                    parse_document(&text).ok()
                });
            let description = manifest
                .as_ref()
                .and_then(|manifest| manifest.get("description"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            let schema_path = dir.join("config_schema.json");
            let (schema, schema_error) = if schema_path.is_file() {
                match ProviderConfigSchema::load_file(&schema_path) {
                    Ok(schema) => (Some(schema), None),
                    Err(error) => (None, Some(format!("{error:#}"))),
                }
            } else {
                (None, None)
            };
            found.insert(
                name.clone(),
                InstalledProvider {
                    name,
                    dir,
                    description,
                    manifest,
                    schema,
                    schema_error,
                },
            );
        }
    }
    found.into_values().collect()
}

pub fn find_installed_provider(profile: &Path, name: &str) -> Option<InstalledProvider> {
    if !is_valid_provider_name(name) {
        return None;
    }
    installed_providers(profile)
        .into_iter()
        .find(|provider| provider.name == name.trim())
}

/// Whether a discovered provider directory is parked by `plugins.disabled`.
pub fn is_provider_parked(profile: &Path, name: &str) -> bool {
    find_installed_provider(profile, name)
        .is_some_and(|provider| provider_is_parked(profile, &provider))
}

/// Path to a provider's `oauth_flow.py` module when installed as a regular non-symlink file.
/// Discovery is metadata-only; the native port does not execute Python provider modules.
pub fn provider_oauth_flow_path(profile: &Path, name: &str) -> Option<PathBuf> {
    let directory = find_provider_dir(profile, name)?;
    let path = directory.join("oauth_flow.py");
    fs::symlink_metadata(&path)
        .ok()
        .filter(|metadata| metadata.file_type().is_file())
        .map(|_| path)
}

/// User-facing notice when a discovered provider is parked in `plugins.disabled`
/// (upstream `parked_provider_notice`), naming the active-provider effect.
pub fn parked_provider_notice(profile: &Path, name: &str) -> Option<String> {
    if is_core_memory_provider(Some(name)) || !is_valid_provider_name(name) {
        return None;
    }
    let provider = find_installed_provider(profile, name)?;
    if !provider_is_parked(profile, &provider) {
        return None;
    }
    let source = fs::read_to_string(profile.join("config.yaml")).unwrap_or_default();
    let active = MemoryProviderConfig::parse(&source);
    let effect = if active.provider.as_deref() == Some(name.trim()) {
        ", so external memory is off (built-in memory still works)"
    } else {
        ""
    };
    Some(format!(
        "⚠ Memory provider '{}' is turned off: plugins.disabled lists it{effect}. Turn it back on with `hermes plugins enable {}`.",
        name.trim(),
        name.trim()
    ))
}

/// Passive notice for a provider manifest that declares Python/pip dependencies this native
/// build does not prepare (upstream `missing_dependencies_notice` without executing provider code).
pub fn declared_dependency_notice(profile: &Path, name: &str) -> Option<String> {
    let provider = find_installed_provider(profile, name)?;
    let dependencies = provider.pip_dependencies();
    if dependencies.is_empty() {
        return None;
    }
    Some(format!(
        "Its declared Python dependencies ({}) are not prepared by this build: run `hermes pm repair` or install them in the runtime that loads the provider.",
        dependencies.join(", ")
    ))
}

fn provider_is_parked(profile: &Path, provider: &InstalledProvider) -> bool {
    let Ok(raw) = crate::profile_config::read_config(profile) else {
        return false;
    };
    let Ok(config) = parse_document(&raw) else {
        return false;
    };
    let Some(disabled) = config
        .get("plugins")
        .and_then(|plugins| plugins.get("disabled"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    let manifest_name = provider
        .manifest
        .as_ref()
        .and_then(|manifest| manifest.get("name"))
        .and_then(Value::as_str)
        .unwrap_or(&provider.name);
    disabled.iter().filter_map(Value::as_str).any(|entry| {
        entry == provider.name
            || entry == manifest_name
            || entry == format!("plugins/{}", provider.name)
    })
}

/// Readiness state for one discovered provider (mirrors upstream `_memory_provider_status`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderStatusRow {
    pub name: String,
    pub description: String,
    pub available: bool,
    pub configured: bool,
    pub status: String,
    pub missing: bool,
    pub parked: bool,
    pub notice: Option<String>,
    pub missing_env: Vec<String>,
    pub installed_dir: Option<PathBuf>,
    pub schema: Option<ProviderConfigSchema>,
    pub schema_error: Option<String>,
}

impl ProviderStatusRow {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "name": self.name,
            "description": self.description,
            "available": self.available,
            "configured": self.configured,
            "status": self.status,
            "missing": self.missing,
            "parked": self.parked,
            "notice": self.notice,
            "missing_env": self.missing_env,
            "schema": self.schema.as_ref().map(ProviderConfigSchema::dashboard_json),
        })
    }
}

fn field_value_present(profile: &Path, values: &Map<String, Value>, field: &ProviderField) -> bool {
    let stored = values
        .iter()
        .find(|(key, _)| *key == &field.key || field.aliases.contains(key))
        .map(|(_, value)| value)
        .is_some_and(|value| match value {
            Value::Null => false,
            Value::String(text) => !text.trim().is_empty(),
            _ => true,
        });
    if stored {
        return true;
    }
    let env = ProfileEnv::load(profile);
    field
        .env_key
        .iter()
        .chain(field.env_fallbacks.iter())
        .any(|key| env_has(&env, key))
}

fn read_provider_flat_json(profile: &Path, name: &str) -> Option<Map<String, Value>> {
    let path = profile.join(name).join("config.json");
    let metadata = fs::symlink_metadata(&path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    value.as_object().cloned()
}

fn provider_stored_values(
    profile: &Path,
    config: &MemoryProviderConfig,
    provider: &InstalledProvider,
) -> Map<String, Value> {
    let mut values = config.provider_values(&provider.name);
    if provider
        .schema
        .as_ref()
        .is_some_and(|schema| schema.storage == STORAGE_FLAT_JSON)
        && let Some(file) = read_provider_flat_json(profile, &provider.name)
    {
        values.extend(file);
    }
    values
}

fn provider_is_configured(
    profile: &Path,
    config: &MemoryProviderConfig,
    provider: &InstalledProvider,
) -> bool {
    let Some(schema) = &provider.schema else {
        return provider.missing_env(profile).is_empty();
    };
    let values = provider_stored_values(profile, config, provider);
    schema
        .fields
        .iter()
        .filter(|field| field.required)
        .all(|field| field_value_present(profile, &values, field))
}

/// Status rows for every installed provider plus the configured-but-missing provider.
pub fn provider_statuses(profile: &Path, config: &MemoryProviderConfig) -> Vec<ProviderStatusRow> {
    let mut rows = Vec::new();
    let installed = installed_providers(profile);
    let mut seen = BTreeSet::new();
    for provider in &installed {
        seen.insert(provider.name.clone());
        let missing_env = provider.missing_env(profile);
        let configured = provider_is_configured(profile, config, provider);
        let parked = provider_is_parked(profile, provider);
        let available = !parked && missing_env.is_empty();
        let status = if parked {
            "unavailable"
        } else if !configured || (!available && provider.schema.is_some()) {
            "needs_config"
        } else if available {
            "ready"
        } else {
            "unavailable"
        };
        let notice = if parked {
            parked_provider_notice(profile, &provider.name)
        } else if !available {
            declared_dependency_notice(profile, &provider.name)
        } else {
            None
        };
        rows.push(ProviderStatusRow {
            name: provider.name.clone(),
            description: provider.description.clone(),
            available,
            configured,
            status: status.to_owned(),
            missing: false,
            parked,
            notice,
            missing_env,
            installed_dir: Some(provider.dir.clone()),
            schema: provider.schema.clone(),
            schema_error: provider.schema_error.clone(),
        });
    }
    if let Some(active) = config.provider.as_deref()
        && !seen.contains(active)
    {
        rows.push(ProviderStatusRow {
            name: active.to_owned(),
            description: "Configured provider was not found.".to_owned(),
            available: false,
            configured: false,
            status: "missing".to_owned(),
            missing: true,
            parked: false,
            notice: None,
            missing_env: Vec::new(),
            installed_dir: None,
            schema: None,
            schema_error: None,
        });
    }
    rows
}

/// Whether a provider can be activated through the dashboard selection route.
pub fn provider_status(
    profile: &Path,
    config: &MemoryProviderConfig,
    name: &str,
) -> Option<ProviderStatusRow> {
    provider_statuses(profile, config)
        .into_iter()
        .find(|row| row.name == name.trim())
}

/// Validate an environment key for a profile `.env` write (identifier charset and denylist).
pub fn validate_env_key(key: &str) -> Result<()> {
    crate::env_file::validate_env_key(key)
}

/// Persist one secret/env assignment to the profile `.env` atomically, validating the key.
pub fn write_env_value(profile: &Path, key: &str, value: &str) -> Result<()> {
    crate::env_file::set_env_value(profile, key, value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_sentinels_and_provider_normalization() {
        for sentinel in [
            "", "default", "Default", "builtin", "built-in", "none", "  ",
        ] {
            assert!(is_core_memory_provider(Some(sentinel)), "{sentinel:?}");
            assert_eq!(normalize_provider_name(Some(sentinel)), None);
        }
        assert_eq!(
            normalize_provider_name(Some("  honcho ")),
            Some("honcho".to_owned())
        );
        assert_eq!(normalize_provider_name(Some("../escape")), None);
        assert_eq!(normalize_provider_name(Some(".")), None);
    }

    #[test]
    fn parses_selection_profiles_and_prefetch_spill() {
        let config = MemoryProviderConfig::parse(
            "memory:\n  provider: honcho\n  prefetch_spill_enabled: true\n  honcho:\n    workspace: keep-me\n  mem0:\n    mode: local\n  memory_enabled: false\n",
        );
        assert_eq!(config.provider.as_deref(), Some("honcho"));
        assert!(!config.is_builtin());
        assert!(config.prefetch_spill_enabled);
        assert_eq!(
            config
                .profiles
                .get("honcho")
                .and_then(|v| v.get("workspace")),
            Some(&Value::String("keep-me".into()))
        );
        assert!(config.profiles.contains_key("mem0"));
        let values = config.provider_values("honcho");
        assert_eq!(
            values.get("workspace"),
            Some(&Value::String("keep-me".into()))
        );
        let sentinel = MemoryProviderConfig::parse("memory:\n  provider: builtin\n");
        assert!(sentinel.is_builtin());
        assert_eq!(sentinel.raw_provider, "builtin");
    }

    #[test]
    fn legacy_provider_config_is_merged_under_named_profile() {
        let config = MemoryProviderConfig::parse(
            "memory:\n  provider: mem0\n  provider_config:\n    base_url: https://legacy\n    mode: old\n  mem0:\n    mode: new\n",
        );
        let values = config.provider_values("mem0");
        assert_eq!(
            values.get("base_url").and_then(Value::as_str),
            Some("https://legacy")
        );
        assert_eq!(values.get("mode").and_then(Value::as_str), Some("new"));
    }

    #[test]
    fn migration_notices_distinguish_left_core_from_never_bundled() {
        assert!(migration_notice("builtin", false).is_none());
        assert!(migration_notice("honcho", true).is_none());
        let left = migration_notice("honcho", false).unwrap();
        assert!(left.contains("moved out of core"), "{left}");
        assert!(left.contains("hermes plugins install honcho"), "{left}");
        let other = migration_notice("custommem", false).unwrap();
        assert!(other.contains("configured but not installed"), "{other}");
        assert_eq!(
            migration_state("mem0", false),
            ProviderMigration::LeftCoreNotInstalled
        );
        assert_eq!(
            migration_state("custommem", false),
            ProviderMigration::NotInstalled
        );
        assert_eq!(
            migration_state("builtin", false),
            ProviderMigration::Builtin
        );
    }

    #[test]
    fn discovers_plugin_dirs_reads_schema_and_computes_status() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        let plugin = profile.join("plugins/fake");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(
            plugin.join("plugin.yaml"),
            "name: fake-memory\ndescription: Fake memory plugin\nrequires_env: [FAKE_REQUIRED]\n",
        )
        .unwrap();
        fs::write(
            plugin.join("config_schema.json"),
            r#"{"name":"fake","label":"Fake","fields":[
                {"key":"workspace","label":"Workspace","kind":"text","required":true},
                {"key":"api_key","label":"API key","kind":"secret","env_key":"FAKE_API_KEY"}
            ]}"#,
        )
        .unwrap();
        let installed = installed_providers(profile);
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].name, "fake");
        assert_eq!(installed[0].description, "Fake memory plugin");
        assert_eq!(installed[0].schema.as_ref().unwrap().fields.len(), 2);
        assert_eq!(
            installed[0].required_env(),
            vec!["FAKE_API_KEY".to_owned(), "FAKE_REQUIRED".to_owned()]
        );

        let config = MemoryProviderConfig::parse("memory:\n  provider: fake\n");
        let row = provider_status(profile, &config, "fake").unwrap();
        assert_eq!(row.status, "needs_config");
        assert!(!row.available);
        assert!(row.missing_env.contains(&"FAKE_REQUIRED".to_owned()));

        // A configured provider with a missing plugin surfaces a missing row for status/migration.
        let missing = MemoryProviderConfig::parse("memory:\n  provider: honcho\n");
        let rows = provider_statuses(profile, &missing);
        let row = rows.iter().find(|row| row.name == "honcho").unwrap();
        assert!(row.missing);
        assert_eq!(row.status, "missing");
    }

    #[test]
    fn write_env_value_validates_and_quotes() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        write_env_value(profile, "FAKE_API_KEY", "secret").unwrap();
        write_env_value(profile, "FAKE_SPACE", "a b").unwrap();
        let text = fs::read_to_string(profile.join(".env")).unwrap();
        assert!(text.contains("FAKE_API_KEY=secret"), "{text}");
        assert!(text.contains("FAKE_SPACE=\"a b\""), "{text}");
        assert!(write_env_value(profile, "LD_PRELOAD", "x").is_err());
        assert!(write_env_value(profile, "HERMES_HOME", "x").is_err());
        assert!(write_env_value(profile, "bad-key", "x").is_err());
    }

    #[test]
    fn parked_and_dependency_notices_and_oauth_metadata() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        let plugin = profile.join("plugins/fake");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(plugin.join("__init__.py"), "# MemoryProvider\n").unwrap();
        fs::write(
            plugin.join("plugin.yaml"),
            "name: fake\npip_dependencies: [fake-dep]\n",
        )
        .unwrap();
        fs::write(
            profile.join("config.yaml"),
            "plugins:\n  disabled: [fake]\nmemory:\n  provider: fake\n",
        )
        .unwrap();
        let notice = parked_provider_notice(profile, "fake").unwrap();
        assert!(notice.contains("plugins.disabled"), "{notice}");
        assert!(notice.contains("external memory is off"), "{notice}");
        assert!(notice.contains("hermes plugins enable fake"), "{notice}");
        assert!(parked_provider_notice(profile, "other").is_none());
        let dependency = declared_dependency_notice(profile, "fake").unwrap();
        assert!(dependency.contains("fake-dep"), "{dependency}");
        assert!(dependency.contains("hermes pm repair"), "{dependency}");
        let config = MemoryProviderConfig::parse("memory:\n  provider: fake\n");
        let row = provider_status(profile, &config, "fake").unwrap();
        assert!(row.parked);
        assert_eq!(row.status, "unavailable");
        assert_eq!(row.notice.as_deref(), Some(notice.as_str()));
        assert_eq!(row.to_json()["parked"], serde_json::json!(true));
        assert!(
            provider_oauth_flow_path(profile, "fake").is_none(),
            "no oauth_flow.py yet"
        );
        fs::write(plugin.join("oauth_flow.py"), "raise RuntimeError()\n").unwrap();
        assert_eq!(
            provider_oauth_flow_path(profile, "fake"),
            Some(plugin.join("oauth_flow.py"))
        );
    }
}
